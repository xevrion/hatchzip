//! What the app's `Engine` interface asks of the core, without JNI: the JNI
//! functions in `jni_api.rs` only turn strings and numbers into these calls
//! and the answers into JSON, so everything here runs in host tests.
//!
//! An archive arrives as a descriptor of a picked document, which has no
//! path. Its progress files live in the app's state folder, one folder per
//! document URI, next to a record of the URI, its name and the output
//! folder, so a run can be listed and reopened after the app is killed.

mod pack;

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use hatchzip_core::archive::storage::{EmptiedVolumes, Reads};
use hatchzip_core::archive::{self, Kind};
use hatchzip_core::engine::{self, Job, Outcome, Progress as EngineProgress, Run};
use hatchzip_core::journal::{Journal, Paths};
use hatchzip_core::session::{self, Output, State};
use serde::{Deserialize, Serialize};

/// Whether a run on primary storage extracts in place. The bridge vouches
/// for such a document's file numbers (`Storage::vouch_file_numbers`); the
/// core's held identity check samples the bytes above the cut, so a file
/// that reuses the number after a re-download is still told apart.
const IN_PLACE: bool = true;

/// The folder under the state folder that holds one folder per run.
const RUNS: &str = "runs";
const RECORD: &str = "record.json";
/// What a run had extracted, in output bytes, when it paused: the Start
/// screen's card shows the same "out" as the Progress screen did, which the
/// journal alone can't give. Read only while it is newer than the journal;
/// after a kill the journal's own numbers are shown.
const OUT: &str = "out.json";

/// What the app can act on without reading the message. The names match
/// the Kotlin `ErrorKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ErrorKind {
    NotInPlace,
    Refused,
    NotEnoughSpace,
    Mismatch,
    Io,
    Internal,
    /// The archive is encrypted and no password was given.
    PasswordNeeded,
    /// The password given doesn't open the archive.
    WrongPassword,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BridgeError {
    pub kind: ErrorKind,
    pub message: String,
    /// Set when the core's error is one of its typed ones, so the app can
    /// say it in its own language; `message` stays the core's English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Detail>,
}

/// The typed errors the app has its own text for. Sent as
/// `{"code": "noSpace", "more": 123}` and so on, read by `NativeEngine`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "camelCase")]
pub enum Detail {
    /// `more`: the bytes missing, when the stop knows.
    NoSpace {
        more: Option<u64>,
    },
    PasswordNeeded,
    WrongPassword,
    /// `name`: the file name of the part that is not there.
    MissingPart {
        name: String,
    },
    /// `name`: the volume a single picked file's headers say the set goes
    /// on in. That file is the first volume of a set, which the app opens
    /// through its folder when a later volume is picked.
    NextVolume {
        name: String,
    },
    /// Damaged, or not an archive at all: a file of another kind is read
    /// as a ZIP and fails as a damaged one.
    Damaged,
    RefusedName,
    /// Two names differ only in case and the output can't keep both.
    CaseClash,
    Unsupported,
    /// Restore was refused because every entry is already out: only
    /// finishing the run, which Continue does, is left.
    AllExtracted,
    /// Restore was refused because a split archive extracted in place can't
    /// be rebuilt here: Continue finishes the run instead.
    SplitCannotRestore,
}

/// `T` as a context layer or anywhere in the error's source chain.
fn find<T: std::error::Error + Send + Sync + 'static>(e: &anyhow::Error) -> Option<&T> {
    e.downcast_ref::<T>()
        .or_else(|| e.chain().find_map(|c| c.downcast_ref::<T>()))
}

impl Detail {
    fn of(e: &anyhow::Error) -> Option<Self> {
        use hatchzip_core::archive;
        if let Some(n) = find::<hatchzip_core::engine::NoRoom>(e) {
            return Some(Self::NoSpace { more: n.more });
        }
        if find::<archive::PasswordNeeded>(e).is_some() {
            return Some(Self::PasswordNeeded);
        }
        if find::<archive::WrongPassword>(e).is_some() {
            return Some(Self::WrongPassword);
        }
        if let Some(m) = find::<archive::MissingVolume>(e) {
            let name = m.expected.file_name().unwrap_or(m.expected.as_os_str());
            let name = name.to_string_lossy().into_owned();
            return Some(if m.goes_on {
                Self::NextVolume { name }
            } else {
                Self::MissingPart { name }
            });
        }
        if find::<archive::NameRefused>(e).is_some() {
            return Some(Self::RefusedName);
        }
        if find::<hatchzip_core::engine::CaseClash>(e).is_some() {
            return Some(Self::CaseClash);
        }
        if find::<archive::Unsupported>(e).is_some() {
            return Some(Self::Unsupported);
        }
        if find::<archive::Damaged>(e).is_some() {
            return Some(Self::Damaged);
        }
        if find::<hatchzip_core::restore::AllExtracted>(e).is_some() {
            return Some(Self::AllExtracted);
        }
        if find::<hatchzip_core::restore::SplitCannotRestore>(e).is_some() {
            return Some(Self::SplitCannotRestore);
        }
        None
    }
}

impl BridgeError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            detail: None,
        }
    }

    /// The core refuses with an error that says what to do and that nothing
    /// was modified; anything the system failed at carries an I/O error.
    fn from_core(e: &anyhow::Error) -> Self {
        let io = e
            .chain()
            .any(|c| c.downcast_ref::<std::io::Error>().is_some());
        // Every kind carries its detail code, the password ones included.
        let kind = if e.is::<hatchzip_core::pack::NoSpace>() {
            ErrorKind::NotEnoughSpace
        } else if e.chain().any(|c| c.is::<archive::PasswordNeeded>()) {
            ErrorKind::PasswordNeeded
        } else if e.chain().any(|c| c.is::<archive::WrongPassword>()) {
            ErrorKind::WrongPassword
        } else if io {
            ErrorKind::Io
        } else {
            ErrorKind::Refused
        };
        Self {
            detail: Detail::of(e),
            ..Self::new(kind, format!("{e:#}"))
        }
    }
}

pub type BridgeResult<T> = std::result::Result<T, BridgeError>;

fn core<T>(r: Result<T>) -> BridgeResult<T> {
    r.map_err(|e| BridgeError::from_core(&e))
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Opened {
    pub handle: i64,
    pub size: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub output_dir: PathBuf,
    pub needed: u64,
    /// What an extraction that keeps the archive would need free, as any
    /// other extractor does: every file. The Check screen sets `needed`
    /// against it.
    pub normal_needs: u64,
    pub free: u64,
    pub solid_block_bound: bool,
    pub archive_kept_whole: bool,
    /// The size of the one file that gives none of its archive space back
    /// until all of it is out, when it is why the run does not fit; 0
    /// otherwise. With the parts of the archive it runs across.
    pub file_bound_size: u64,
    pub file_bound_parts: usize,
    pub refused_names: Vec<String>,
    /// The archive could be extracted in place, but the output folder is on
    /// another volume, where cutting the archive frees nothing: it is kept,
    /// and `needed` is room for every file.
    pub kept_for_other_volume: bool,
    /// The archive would be extracted in place, but the core refuses that
    /// for it, as for a `.tar.xz` in one xz block: it is kept, and `needed`
    /// is room for every file.
    pub kept_not_in_place: bool,
    /// How many names shared storage refuses and the run changes.
    pub renamed_count: usize,
    /// The first [`RENAMED_SHOWN`] of them.
    pub renamed_names: Vec<RenamedName>,
}

/// How many changed names the Check screen lists.
pub const RENAMED_SHOWN: usize = 5;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RenamedName {
    /// The path as the archive names it.
    pub from: String,
    /// The path it is extracted at, inside the output folder.
    pub to: String,
}

/// What [`Plan::renamed_count`] and [`Plan::renamed_names`] say of `job`.
fn renamed_of(job: &hatchzip_core::engine::Job) -> (usize, Vec<RenamedName>) {
    let shown = job
        .renamed_changes()
        .take(RENAMED_SHOWN)
        .map(|(from, to)| RenamedName {
            from: from.to_string_lossy().into_owned(),
            to: to.to_string_lossy().into_owned(),
        })
        .collect();
    (job.renamed_changes().count(), shown)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RunState {
    Running,
    Paused,
    Finished,
    Failed,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub state: RunState,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_freed: u64,
    /// The run finished in place and the file the app handed over is empty.
    /// The app deletes the document before it calls [`Bridge::finish`], once
    /// the document's file is this one: `archive_inode`, and empty.
    pub archive_emptied: bool,
    /// The file number of the emptied archive, 0 when there is none.
    pub archive_inode: u64,
    /// The run finished in place, past its last commit, and the file handed
    /// over still holds bytes the run did not cut. It is not an archive any
    /// more, but nothing tells it from another file closely enough to delete
    /// it, so it stays for the person to delete.
    pub archive_left: bool,
    /// For a split set extracted in place, each volume after the first that
    /// the run has emptied. The app deletes each document while its file is
    /// this one, as it does the first volume at the end.
    pub parts_emptied: Vec<EmptiedPart>,
    pub error: Option<BridgeError>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmptiedPart {
    pub uri: String,
    pub inode: u64,
}

/// A volume of a split set the app handed over: its document, and its
/// descriptor, `None` for one the app found gone (deleted once emptied).
pub struct Part {
    pub file: Option<File>,
    pub uri: String,
    pub name: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unfinished {
    pub run: String,
    pub display_name: String,
    pub document_uri: String,
    pub output_dir: PathBuf,
    /// Output bytes extracted of the archive's whole content, as the
    /// Progress screen counts them ([`OUT`]). A run recorded by an app that
    /// wrote no [`OUT`] gives archive bytes instead: how far the journal
    /// says it got, of the archive's original length.
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Archive bytes the run has given back so far; 0 for a kept archive.
    pub bytes_freed: u64,
    /// The run finished, or never began, and the app stopped before it
    /// forgot it: its record is there and its journal is not. All that is
    /// left is [`Bridge::finish`].
    pub finished: bool,
    /// False for a finished run that never began: the app was killed
    /// between writing its record and its journal, so nothing was changed.
    pub started: bool,
    /// The run was to cut its archive, so a finished one may have left the
    /// emptied document behind. After a restart nothing ties a document to
    /// the run closely enough to delete it, so the app tells the person.
    pub in_place: bool,
    /// For a split set, the folder grant its volumes are found through
    /// again, and every volume's name, the first's included.
    pub tree_uri: Option<String>,
    pub part_names: Vec<String>,
    /// The folder grant the person chose the output folder through, held
    /// until the run ends; `None` for the default folder in Download.
    pub output_tree_uri: Option<String>,
}

/// How [`Bridge::restore`] ended, and the files it left as they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub how: Restored,
    /// How many files restore left because they changed after the run.
    pub changed: usize,
    /// How many it left because it could not compare them with the
    /// archive: an encrypted entry's without the password, or a damaged one.
    pub unchecked: usize,
    /// The first few of each, relative to the output folder.
    pub changed_names: Vec<String>,
    pub unchecked_names: Vec<String>,
}

impl RestoreReport {
    /// How many names of each list the app is given to show.
    const NAMES: usize = 5;

    fn only(how: Restored) -> Self {
        Self {
            how,
            changed: 0,
            unchecked: 0,
            changed_names: Vec::new(),
            unchecked_names: Vec::new(),
        }
    }

    fn rebuilt(r: &hatchzip_core::restore::Restored) -> Self {
        let names = |l: &[PathBuf]| {
            l.iter()
                .take(Self::NAMES)
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        };
        Self {
            how: Restored::Rebuilt,
            changed: r.changed.len(),
            unchecked: r.unchecked.len(),
            changed_names: names(&r.changed),
            unchecked_names: names(&r.unchecked),
        }
    }
}

/// How [`Bridge::restore`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Restored {
    /// The archive is a normal one again, with what is left in it.
    Rebuilt,
    /// Only the progress was dropped: the archive could not be handed over
    /// (gone, or no longer the file the run began on). The files already
    /// extracted stay; a run that cut its archive gave those bytes up.
    Forgotten,
}

/// How a finished run left the archive it held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ended {
    /// The run cut its archive, and the file handed over was empty at the
    /// end: its file number.
    emptied_inode: Option<u64>,
    /// The run cut its archive, and the file handed over still held bytes.
    left: bool,
}

/// What a run's folder says about it, written before the journal so a run
/// with a journal always has one. A record without a journal is a run that
/// finished (the core drops the journal as it finishes, before the app can
/// forget the run) or never began; either way only [`Bridge::finish`] is
/// left. Nothing else marks it, so there is no gap where a kill loses it.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    uri: String,
    name: String,
    output: PathBuf,
    keep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parts: Vec<String>,
    /// The grant on a folder the person chose for the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_tree: Option<String>,
    /// The archive is kept only because the output is on another volume.
    #[serde(default)]
    kept_for_other_volume: bool,
    /// Set once the journal is written, before the engine runs, and only
    /// read when the journal is gone: false then means the run never began.
    /// Records written before this field were all of runs that began.
    #[serde(default = "began")]
    started: bool,
    /// The archive's file number when the run began, so the run is found
    /// when the same file is opened through another URI. Absent from records
    /// written before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inode: Option<u64>,
    /// Every file in the archive, counted when the run began, so a run that
    /// goes on counts the files already out too. 0 in records written
    /// before it was kept.
    #[serde(default)]
    files_total: u64,
}

fn began() -> bool {
    true
}

struct Archive {
    file: File,
    uri: String,
    name: String,
    /// For a split set: the folder grant, and the volumes after the first.
    set: Option<(String, Vec<Part>)>,
    /// The app says the document is on the phone's own shared storage
    /// (`StorageVolume.isPrimary`), which keeps a file's number for as long
    /// as the file lives. Only there is an archive extracted in place: an
    /// SD card behind the same FUSE can be FAT, which renumbers files.
    primary: bool,
    /// Opened read and write. A document another app shared read only is
    /// opened read only, and only ever extracted with the archive kept.
    writable: bool,
}

impl Archive {
    /// Every volume's name, the first's included.
    fn names(&self) -> Vec<String> {
        let later = self.set.iter().flat_map(|(_, parts)| parts);
        std::iter::once(self.name.clone())
            .chain(later.map(|p| p.name.clone()))
            .collect()
    }

    /// Opens the archive for the core, as one file or as a split set.
    fn open(
        &self,
        paths: &Paths,
        output: Output,
        writable: bool,
        password: Option<&str>,
    ) -> Result<State> {
        let reads = Arc::new(Reads::default());
        let Some((_, parts)) = &self.set else {
            return session::open_held(
                &self.file,
                Path::new(&self.name),
                paths,
                output,
                None,
                writable,
                password,
                &reads,
            );
        };
        let later = parts
            .iter()
            .map(|p| p.file.as_ref().map(File::try_clone).transpose())
            .collect::<std::io::Result<Vec<_>>>()
            .context("opening the parts of the archive")?;
        let names: Vec<PathBuf> = self.names().into_iter().map(PathBuf::from).collect();
        session::open_held_set(
            &self.file, later, &names, paths, output, None, writable, password, &reads,
        )
    }

    /// The documents of the volumes the engine emptied, from its own list:
    /// only volumes its identity check accepted are on it, so an empty file
    /// that took a volume's name is never offered for deletion.
    fn emptied_parts(&self, emptied: &EmptiedVolumes) -> Vec<EmptiedPart> {
        let Some((_, parts)) = &self.set else {
            return Vec::new();
        };
        emptied
            .list()
            .into_iter()
            .filter_map(|(i, inode)| {
                let part = parts.get(i.checked_sub(1)?)?;
                Some(EmptiedPart {
                    uri: part.uri.clone(),
                    inode,
                })
            })
            .collect()
    }

    /// Whether a new run of this archive extracts in place, when the bridge
    /// allows it at all ([`Bridge::in_place`]), and if not, whether only an
    /// output on another volume keeps it. `other_volume` is the app's
    /// answer, from `StorageVolume`, for a folder the person chose; the
    /// default folder in Download never is. Not from `st_dev`: the provider
    /// opens a document on the lower file system, while an output path goes
    /// through FUSE, so the two differ on the same storage.
    fn in_place(&self, allowed: bool, job: &Job, other_volume: bool) -> (bool, bool) {
        let could = allowed && self.primary && self.writable && job.in_place_refusal().is_none();
        (could && !other_volume, could && other_volume)
    }

    /// Whether the core is what keeps the archive: the bridge and this
    /// document would allow a run in place, but the core refuses one
    /// ([`Job::in_place_refusal`]), as for a `.tar.xz` in one xz block or a
    /// `.tar.zst` in one frame, of which nothing can be freed as it is
    /// extracted, or an archive with another hard link.
    fn kept_not_in_place(&self, allowed: bool, job: &Job) -> bool {
        allowed && self.primary && self.writable && job.in_place_refusal().is_some()
    }

    /// Refuses to go on with a run that cuts its archive through a
    /// descriptor that can't write.
    fn may_go_on(&self, keep: bool) -> BridgeResult<()> {
        if keep || self.writable {
            return Ok(());
        }
        Err(BridgeError::new(
            ErrorKind::NotInPlace,
            "this run extracts in place, and HatchZip may only read the archive as it was handed \
             over. Pick the archive in HatchZip to continue",
        ))
    }

    /// Tells the core what only the app knows about where the document is.
    fn vouch(&self, job: &Job) {
        if self.primary {
            job.storage.vouch_file_numbers();
        }
    }

    /// How a run that ended left this file. Read while the descriptor is
    /// open, so the file number is still this file's.
    fn ended(&self, keep: bool) -> Ended {
        if keep {
            return Ended::default();
        }
        match self.file.metadata() {
            Ok(m) if m.len() == 0 => Ended {
                emptied_inode: Some(m.ino()),
                left: false,
            },
            _ => Ended {
                emptied_inode: None,
                left: true,
            },
        }
    }
}

/// How far `journal` says a run got through its archive of `total` bytes:
/// every unit past `committed_len`, and of the unit being streamed, its
/// bytes up to the last resume point. A compressed tar is one unit that
/// commits only at its end, so the resume point is all there is to say how
/// much of it is out.
fn journal_done(journal: &Journal, total: u64) -> u64 {
    let streamed = journal
        .resume
        .as_ref()
        .map_or(0, |r| (r.bit / 8).saturating_sub(r.unit));
    total
        .saturating_sub(journal.committed_len)
        .saturating_add(streamed)
        .min(total)
}

/// How many files `units` hold, links and folders aside.
fn files_of<'a>(units: impl IntoIterator<Item = &'a hatchzip_core::archive::Unit>) -> u64 {
    units
        .into_iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind == Kind::File)
        .count() as u64
}

/// A run's numbers, shared with its thread.
struct Slot {
    stop: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
    archive_len: AtomicU64,
    original_len: u64,
    keep: bool,
    /// What `done` passes as the run goes, in the order it is written: the
    /// units earlier runs extracted as one entry with their file count,
    /// then each file left, one by one. Links and folders count no bytes
    /// as they are written, so they are left out.
    written: Vec<(u64, u64)>,
    files_total: u64,
    /// How far [`Slot::snapshot`] has walked `written`, since `done` only
    /// grows: the next entry, the bytes and the files before it.
    counted: Mutex<(usize, u64, u64)>,
    /// The archive the run was started with. Held until the run is
    /// forgotten, so the file number the app compares the document with
    /// can't be given to another file meanwhile.
    held: Arc<Archive>,
    /// What the engine has emptied of a split set; see [`Archive::emptied_parts`].
    emptied: Arc<EmptiedVolumes>,
    end: Mutex<(RunState, Option<BridgeError>, Ended)>,
    /// Where [`Slot::save_out`] writes; `None` for a run that is already over.
    out: Option<PathBuf>,
}

/// [`OUT`]'s contents.
#[derive(Serialize, Deserialize)]
struct Out {
    done: u64,
    total: u64,
}

impl Slot {
    /// `files_total`: every file in the archive, from the run's record; 0
    /// when the record predates it, and then only the files left count.
    fn new(
        job: &Job,
        journal: &Journal,
        held: Arc<Archive>,
        files_total: u64,
        run_dir: &Path,
    ) -> Self {
        let done_before = journal.total_size.saturating_sub(job.remaining_size());
        // A run that goes on: what earlier runs extracted counts as one entry
        // already out, so the files are counted from the archive's start. A
        // half-written file is not in it: its unit is still to do, and the
        // bytes of it already out are counted against it as they were.
        let files_left = files_of(&job.units);
        let units_left = job
            .units
            .iter()
            .fold(0u64, |sum, u| sum.saturating_add(u.size()));
        let before = (
            journal.total_size.saturating_sub(units_left),
            files_total.saturating_sub(files_left),
        );
        // `job.units` is already in the order they are extracted, highest
        // offset first, and a unit's files are written in its own order. A
        // compressed tar is one unit, so counting whole units would say 0
        // files until its very end.
        let written = std::iter::once(before)
            .chain(
                job.units
                    .iter()
                    .flat_map(|u| &u.items)
                    .filter(|i| i.kind == Kind::File)
                    .map(|i| (i.size, 1)),
            )
            .collect();
        Slot {
            stop: AtomicBool::new(false),
            done: AtomicU64::new(done_before),
            total: AtomicU64::new(journal.total_size),
            archive_len: AtomicU64::new(journal.committed_len),
            original_len: job.storage.original_len(),
            keep: journal.keep,
            written,
            files_total: files_total.max(files_left),
            counted: Mutex::new((0, 0, 0)),
            held,
            emptied: job.storage.emptied_volumes(),
            end: Mutex::new((RunState::Running, None, Ended::default())),
            out: Some(run_dir.join(OUT)),
        }
    }

    /// Writes what is out to [`OUT`]. Not flushed: it only feeds the Start
    /// screen's card, and one lost to a power cut leaves the journal's numbers.
    fn save_out(&self) {
        let Some(path) = &self.out else {
            return;
        };
        let total = self.total.load(Ordering::Relaxed);
        let out = Out {
            done: self.done.load(Ordering::Relaxed).min(total),
            total,
        };
        let tmp = path.with_extension("json.new");
        if serde_json::to_vec(&out).is_ok_and(|b| fs::write(&tmp, b).is_ok()) {
            let _ = fs::rename(&tmp, path);
        }
    }

    /// A run that is already over: one finished after its last commit.
    fn finished(
        journal: &Journal,
        held: Arc<Archive>,
        ended: Ended,
        emptied: Arc<EmptiedVolumes>,
    ) -> Self {
        Slot {
            stop: AtomicBool::new(false),
            done: AtomicU64::new(journal.total_size),
            total: AtomicU64::new(journal.total_size),
            archive_len: AtomicU64::new(0),
            original_len: journal_original_len(journal),
            keep: journal.keep,
            written: Vec::new(),
            files_total: 0,
            counted: Mutex::new((0, 0, 0)),
            held,
            emptied,
            end: Mutex::new((RunState::Finished, None, ended)),
            out: None,
        }
    }

    fn state(&self) -> RunState {
        lock(&self.end).0
    }

    /// The files `done` bytes have passed in [`Slot::written`]. A batch of
    /// several units is written on several threads at once, so this can be
    /// a few files ahead of or behind the disk until the batch ends.
    fn files_passed(&self, done: u64) -> u64 {
        let mut counted = lock(&self.counted);
        let (next, bytes, files) = &mut *counted;
        while let Some(&(size, n)) = self.written.get(*next) {
            let end = bytes.saturating_add(size);
            if end > done {
                break;
            }
            *bytes = end;
            *files += n;
            *next += 1;
        }
        *files
    }

    fn snapshot(&self) -> Snapshot {
        let (state, error, ended) = lock(&self.end).clone();
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        let files_total = self.files_total;
        let files_done = self.files_passed(done);
        let freed = if self.keep {
            0
        } else {
            self.original_len
                .saturating_sub(self.archive_len.load(Ordering::Relaxed))
        };
        let finished = state == RunState::Finished;
        Snapshot {
            state,
            bytes_done: done.min(total),
            bytes_total: total,
            files_done: if finished { files_total } else { files_done },
            files_total,
            bytes_freed: freed,
            archive_emptied: finished && ended.emptied_inode.is_some(),
            archive_inode: if finished {
                ended.emptied_inode.unwrap_or(0)
            } else {
                0
            },
            archive_left: finished && ended.left,
            parts_emptied: if self.keep {
                Vec::new()
            } else {
                self.held.emptied_parts(&self.emptied)
            },
            error,
        }
    }
}

/// Shared by every JNI call. The maps are locked only to look up or change
/// an entry, never across a file operation, so [`Bridge::progress`] and
/// [`Bridge::cancel`] never wait for an open, a plan or a journal flush.
pub struct Bridge {
    packing: Mutex<Option<pack::Active>>,
    pause_pack: AtomicBool,
    state_dir: PathBuf,
    archives: Mutex<HashMap<i64, Arc<Archive>>>,
    runs: Mutex<HashMap<String, Arc<Slot>>>,
    next: AtomicI64,
    /// [`IN_PLACE`]; the host tests turn it on.
    in_place: bool,
    /// Held by whatever begins or forgets a run (start, finish, restore),
    /// so two of them never act on the same run's folder at once.
    changing: Mutex<()>,
}

impl Bridge {
    /// `state_dir` is the app's own folder for records, which the core is
    /// told about too.
    pub fn new(state_dir: PathBuf) -> Self {
        session::set_state_dir(state_dir.clone());
        Self {
            packing: Mutex::new(None),
            pause_pack: AtomicBool::new(false),
            state_dir,
            archives: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            next: AtomicI64::new(1),
            in_place: IN_PLACE,
            changing: Mutex::new(()),
        }
    }

    /// Takes `file`, opened read and write on a picked document, or read
    /// only on one another app shared, which is then only extracted with the
    /// archive kept. Anything but a regular file (a pipe from a provider that
    /// streams) is refused, and dropped, here, as is a descriptor opened
    /// write only or for appending. `primary`: the document is on the
    /// phone's own shared storage (see [`Archive::primary`]).
    pub fn open(&self, file: File, uri: &str, name: &str, primary: bool) -> BridgeResult<Opened> {
        let (size, writable) = check_descriptor(&file)?;
        Ok(self.keep_open(
            Archive {
                file,
                uri: uri.to_string(),
                name: name.to_string(),
                set: None,
                primary,
                writable,
            },
            size,
        ))
    }

    /// [`Bridge::open`] for a split set found through the folder grant
    /// `tree`: `first` is its first volume and `later` the others, in the
    /// order [`volume_names`] gives. A volume the app found gone has no
    /// descriptor, which only a run that emptied it already accepts.
    pub fn open_set(
        &self,
        first: Part,
        later: Vec<Part>,
        tree: &str,
        primary: bool,
    ) -> BridgeResult<Opened> {
        let file = first.file.ok_or_else(|| BridgeError {
            // Typed, so the app says it in its own language.
            detail: Some(Detail::MissingPart {
                name: first.name.clone(),
            }),
            ..BridgeError::new(
                ErrorKind::Refused,
                format!(
                    "{} is missing. Put every volume in one folder and try again. Nothing was \
                     modified",
                    first.name
                ),
            )
        })?;
        let mut size = writable_descriptor(&file)?;
        for part in &later {
            if let Some(f) = &part.file {
                size += writable_descriptor(f)?;
            }
        }
        Ok(self.keep_open(
            Archive {
                file,
                uri: first.uri,
                name: first.name,
                set: Some((tree.to_string(), later)),
                primary,
                writable: true,
            },
            size,
        ))
    }

    fn keep_open(&self, archive: Archive, size: u64) -> Opened {
        let handle = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.archives).insert(handle, Arc::new(archive));
        Opened { handle, size }
    }

    /// Closes the descriptor, once no call that is using it still is.
    pub fn release(&self, handle: i64) {
        lock(&self.archives).remove(&handle);
    }

    /// The space plan for extracting into `output_dir`, the folder the app
    /// chose, or the one a recorded run of the same document began in. An
    /// encrypted archive needs its `password` here already: the plan proves
    /// it, so a wrong one is caught on the Check screen, not in the run.
    /// `other_volume`: the person chose a folder on another storage volume
    /// than the archive's ([`Archive::in_place`]).
    pub fn plan(
        &self,
        handle: i64,
        output_dir: &Path,
        password: Option<&str>,
        other_volume: bool,
    ) -> BridgeResult<Plan> {
        let archive = self.archive(handle)?;
        let key = run_key(&archive.uri);
        self.refuse_another_run(&key, &archive, password)?;
        let paths = self.paths(&key, &archive.name);
        let output = self.output_for(&key, output_dir);
        // Only looking: no lock, and nothing is written.
        let state = core(archive.open(&paths, Output::Named(output.clone()), false, password))?;
        let (job, out, resuming, keep, kept_for_other_volume, kept_not_in_place) = match state {
            State::Fresh(job, out) => {
                check_password(&job)?;
                // A read-only open skips the checks of the folder; the app
                // can't see every file other apps made there, so the folder
                // is checked here as start will check it.
                let out = core(session::retarget(&job, &out))?;
                archive.vouch(&job);
                let (in_place, kept_for_volume) =
                    archive.in_place(self.in_place, &job, other_volume);
                let refused = archive.kept_not_in_place(self.in_place, &job);
                (job, out, false, !in_place, kept_for_volume, refused)
            }
            State::Resume(job, journal) => {
                check_password(&job)?;
                archive.vouch(&job);
                // A kept run says why again when it goes on.
                let kept_for_volume = journal.keep
                    && read_record(&self.run_dir(&key)).is_ok_and(|r| r.kept_for_other_volume);
                let refused = journal.keep && archive.kept_not_in_place(self.in_place, &job);
                (
                    job,
                    journal.output.clone(),
                    true,
                    journal.keep,
                    kept_for_volume,
                    refused,
                )
            }
            // Every entry is out; starting it only finishes the cleanup.
            State::Orphan(journal) => {
                let free = session::free_space(&journal.output).unwrap_or(0);
                return Ok(Plan {
                    output_dir: journal.output,
                    needed: 0,
                    normal_needs: 0,
                    free,
                    solid_block_bound: false,
                    archive_kept_whole: journal.keep,
                    file_bound_size: 0,
                    file_bound_parts: 0,
                    refused_names: Vec::new(),
                    kept_for_other_volume: false,
                    kept_not_in_place: false,
                    renamed_count: 0,
                    renamed_names: Vec::new(),
                });
            }
        };
        let plan = core(session::plan(&job, &out, resuming, 0, keep))?;
        let (renamed_count, renamed_names) = renamed_of(&job);
        Ok(Plan {
            output_dir: out,
            needed: plan.needed,
            normal_needs: plan.normal_needs,
            free: plan.free,
            solid_block_bound: plan.solid_block_bound,
            archive_kept_whole: plan.archive_kept_whole,
            file_bound_size: plan.file_bound.map_or(0, |f| f.size),
            file_bound_parts: plan.file_bound.map_or(0, |f| f.parts),
            refused_names: Vec::new(),
            kept_for_other_volume,
            kept_not_in_place,
            renamed_count,
            renamed_names,
        })
    }

    /// Begins a run, or goes on with one the journal records, on a thread of
    /// its own. Returns the run's id, which is the same for every run of
    /// the same document. The `password` of an encrypted archive is proved
    /// before anything is written or cut, and only the run's thread holds it:
    /// it is never written down, so a run resumed after the app was killed
    /// needs it again.
    ///
    /// `output_tree` is the grant on a folder the person chose for the
    /// output, kept in the run's record until it ends; a run that goes on
    /// keeps the one it began with. `other_volume` as for [`Bridge::plan`].
    pub fn start(
        &self,
        handle: i64,
        output_dir: &Path,
        password: Option<&str>,
        output_tree: Option<&str>,
        other_volume: bool,
    ) -> BridgeResult<String> {
        let _changing = lock(&self.changing);
        let archive = self.archive(handle)?;
        let key = run_key(&archive.uri);
        if self
            .slot(&key)
            .is_some_and(|s| s.state() == RunState::Running)
        {
            return Err(BridgeError::new(
                ErrorKind::Internal,
                "this archive is being extracted already",
            ));
        }
        self.refuse_another_run(&key, &archive, password)?;
        let paths = self.paths(&key, &archive.name);
        // A writable open checks the folder as session::retarget does.
        let output = self.output_for(&key, output_dir);
        let state = core(archive.open(&paths, Output::Named(output.clone()), true, password))?;
        let (job, journal) = match state {
            State::Fresh(job, out) => {
                check_password(&job)?;
                archive.vouch(&job);
                let (in_place, kept_for_other_volume) =
                    archive.in_place(self.in_place, &job, other_volume);
                let keep = !in_place;
                fits(core(session::plan(&job, &out, false, 0, keep))?)?;
                let mut record = Record {
                    uri: archive.uri.clone(),
                    name: archive.name.clone(),
                    output: out.clone(),
                    keep,
                    tree: archive.set.as_ref().map(|(tree, _)| tree.clone()),
                    parts: match archive.set {
                        Some(_) => archive.names(),
                        None => Vec::new(),
                    },
                    output_tree: output_tree.map(str::to_string),
                    kept_for_other_volume,
                    started: false,
                    inode: archive.file.metadata().ok().map(|m| m.ino()),
                    files_total: files_of(&job.units),
                };
                write_record(&self.run_dir(&key), &record)
                    .map_err(|e| BridgeError::from_core(&e))?;
                let journal = match session::begin(&job, &paths, out, keep, None) {
                    Ok(j) => j,
                    Err(e) => {
                        // Nothing began, so nothing is left to list.
                        let _ = fs::remove_dir_all(self.run_dir(&key));
                        return Err(BridgeError::from_core(&e));
                    }
                };
                // Killed before this, the journal says the run is there to
                // continue, and the Resume branch marks it.
                record.started = true;
                write_record(&self.run_dir(&key), &record)
                    .map_err(|e| BridgeError::from_core(&e))?;
                (job, journal)
            }
            State::Resume(job, journal) => {
                archive.may_go_on(journal.keep)?;
                check_password(&job)?;
                archive.vouch(&job);
                // A kill between the journal and the record's mark above
                // leaves a run that can finish with its record unmarked.
                if let Ok(mut record) = read_record(&self.run_dir(&key))
                    && !record.started
                {
                    record.started = true;
                    write_record(&self.run_dir(&key), &record)
                        .map_err(|e| BridgeError::from_core(&e))?;
                }
                fits(core(session::plan(
                    &job,
                    &journal.output,
                    true,
                    0,
                    journal.keep,
                ))?)?;
                core(session::clear_uncommitted(&job, &journal.output, None))?;
                (job, journal)
            }
            // The run got past its last commit before it was stopped: only
            // the cleanup is left, and the archive is not cut any more.
            State::Orphan(mut journal) => {
                archive.may_go_on(journal.keep)?;
                core(engine::finish_orphaned(&mut journal, &paths))?;
                let ended = archive.ended(journal.keep);
                // Killed after the last cut, before the app saw the parts
                // emptied: the ones still the run's and empty are offered.
                let emptied = Arc::new(journal.emptied_held_volumes().into());
                let slot = Arc::new(Slot::finished(&journal, archive.clone(), ended, emptied));
                lock(&self.runs).insert(key.clone(), slot);
                return Ok(key);
            }
        };
        let files_total = read_record(&self.run_dir(&key)).map_or(0, |r| r.files_total);
        let slot = Arc::new(Slot::new(
            &job,
            &journal,
            archive.clone(),
            files_total,
            &self.run_dir(&key),
        ));
        lock(&self.runs).insert(key.clone(), slot.clone());
        if let Err(e) = spawn(job, journal, paths, slot) {
            // The journal is written, so the run stays listed as paused.
            lock(&self.runs).remove(&key);
            return Err(BridgeError::new(
                ErrorKind::Io,
                format!("starting the extraction: {e}"),
            ));
        }
        Ok(key)
    }

    pub fn progress(&self, run: &str) -> Snapshot {
        match self.slot(run) {
            Some(slot) => slot.snapshot(),
            None => Snapshot {
                state: RunState::Failed,
                bytes_done: 0,
                bytes_total: 0,
                files_done: 0,
                files_total: 0,
                bytes_freed: 0,
                archive_emptied: false,
                archive_inode: 0,
                archive_left: false,
                parts_emptied: Vec::new(),
                error: Some(BridgeError::new(
                    ErrorKind::Internal,
                    format!("no run {run} is going"),
                )),
            },
        }
    }

    /// Asks the run to stop after its next commit; [`Bridge::progress`]
    /// says when it has.
    pub fn cancel(&self, run: &str) {
        if let Some(slot) = self.slot(run) {
            slot.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Forgets a finished run: its record and whatever the core left of
    /// its progress files. Also one that finished, or never began, before
    /// the app was killed ([`Unfinished::finished`]).
    pub fn finish(&self, run: &str) -> BridgeResult<()> {
        let _changing = lock(&self.changing);
        match self.slot(run).map(|s| s.state()) {
            Some(RunState::Finished) => {}
            Some(RunState::Running) => {
                return Err(BridgeError::new(
                    ErrorKind::Internal,
                    "the run has not finished",
                ));
            }
            // Ended in this process (failed after the core dropped its
            // journal) or in an earlier one: what decides is the journal,
            // as in list_runs.
            _ => {
                if !self.ended(run) {
                    return Err(BridgeError::new(
                        ErrorKind::Internal,
                        format!("no run {run} has finished"),
                    ));
                }
            }
        }
        lock(&self.runs).remove(run);
        remove_dir(&self.run_dir(run))
    }

    /// Runs whose folder holds a journal, which the app offers to continue
    /// or restore, and runs that finished before the app forgot them.
    pub fn list_runs(&self) -> Vec<Unfinished> {
        let Ok(entries) = fs::read_dir(self.state_dir.join(RUNS)) else {
            return Vec::new();
        };
        let mut runs: Vec<Unfinished> = entries
            .flatten()
            .filter_map(|e| {
                let key = e.file_name().to_str()?.to_string();
                // A run this process is watching is settled by the app as
                // it ends.
                if self
                    .slot(&key)
                    .is_some_and(|s| matches!(s.state(), RunState::Finished | RunState::Running))
                {
                    return None;
                }
                let record = read_record(&self.run_dir(&key)).ok()?;
                let paths = self.paths(&key, &record.name);
                // A run with no journal is one finish can end, a failed
                // one of this process included.
                if !paths.journal.exists() {
                    return Some(Unfinished {
                        run: key,
                        display_name: record.name,
                        document_uri: record.uri,
                        output_dir: record.output,
                        bytes_done: 0,
                        bytes_total: 0,
                        bytes_freed: 0,
                        finished: true,
                        started: record.started,
                        in_place: !record.keep,
                        tree_uri: record.tree,
                        part_names: record.parts,
                        output_tree_uri: record.output_tree,
                    });
                }
                let (journal, _) = Journal::load(&paths).ok()?;
                let original = journal_original_len(&journal);
                let freed = journal_done(&journal, original);
                let out = read_out(&self.run_dir(&key).join(OUT), &paths.journal)
                    .filter(|o| o.total == journal.total_size);
                let (done, total) = out.map_or((freed, original), |o| (o.done, o.total));
                Some(Unfinished {
                    run: key,
                    display_name: record.name,
                    document_uri: record.uri,
                    bytes_done: done,
                    output_dir: journal.output,
                    bytes_total: total,
                    bytes_freed: if journal.keep { 0 } else { freed },
                    finished: false,
                    started: true,
                    in_place: !journal.keep,
                    tree_uri: record.tree,
                    part_names: record.parts,
                    output_tree_uri: record.output_tree,
                })
            })
            .collect();
        runs.sort_by(|a, b| a.display_name.cmp(&b.display_name));
        runs
    }

    /// Gives up on a run. With the archive open ([`Bridge::open`]) the core
    /// checks it is the file the run began on, clears what a batch half
    /// wrote, and rebuilds it with what is left. A run that kept its archive
    /// never touched it, so without it, or when the document is no longer
    /// that file, only its progress is dropped. An in-place run is never
    /// dropped here: without its archive this refuses, and the app asks the
    /// person before [`Bridge::forget`]. The files already extracted stay in
    /// the output folder either way.
    ///
    /// The `password` of an encrypted archive is asked for only when restore
    /// needs it, to check a file an encrypted entry was extracted to before
    /// removing it: without one it answers [`ErrorKind::PasswordNeeded`], and
    /// [`ErrorKind::WrongPassword`] for a wrong one, with nothing changed.
    /// It is never kept.
    pub fn restore(&self, run: &str, password: Option<&str>) -> BridgeResult<RestoreReport> {
        let _changing = lock(&self.changing);
        if self
            .slot(run)
            .is_some_and(|s| s.state() == RunState::Running)
        {
            return Err(BridgeError::new(
                ErrorKind::Internal,
                "pause the run before restoring it",
            ));
        }
        let record = read_record(&self.run_dir(run)).map_err(|_| {
            BridgeError::new(ErrorKind::Internal, format!("no run {run} is recorded"))
        })?;
        let paths = self.paths(run, &record.name);
        let open = lock(&self.archives)
            .values()
            .find(|a| a.uri == record.uri)
            .cloned();
        let restored = match open {
            Some(archive) => match hatchzip_core::restore::restore_held_with_password(
                &archive.file,
                Path::new(&record.name),
                &paths,
                password,
            ) {
                Ok(r) => RestoreReport::rebuilt(&r),
                // Refused, not failed: the document at that URI is no longer
                // the file the run began on (replaced or edited), and nothing
                // will hand that file over again. A run that kept its archive
                // never touched it, so dropping the progress loses nothing.
                // An in-place run is never dropped this way: its archive may
                // still be somewhere, and the refusal says why.
                Err(e) if record.keep && BridgeError::from_core(&e).kind == ErrorKind::Refused => {
                    core(session::discard_held(&paths))?;
                    RestoreReport::only(Restored::Forgotten)
                }
                Err(e) => return Err(BridgeError::from_core(&e)),
            },
            None if record.keep => {
                core(session::discard_held(&paths))?;
                RestoreReport::only(Restored::Forgotten)
            }
            None if record.parts.len() > 1 => {
                return Err(BridgeError {
                    detail: Some(Detail::SplitCannotRestore),
                    ..BridgeError::new(
                        ErrorKind::Refused,
                        format!(
                            "{} is a split archive that can't be given back what is left of it on \
                             this device. Continue the extraction instead. Nothing was modified",
                            record.name
                        ),
                    )
                });
            }
            None => {
                return Err(BridgeError::new(
                    ErrorKind::Refused,
                    format!(
                        "{} is not open, so it can't be given back what is left of it. Nothing \
                         was modified",
                        record.name
                    ),
                ));
            }
        };
        lock(&self.runs).remove(run);
        remove_dir(&self.run_dir(run))?;
        Ok(restored)
    }

    /// Drops a run's progress without its archive, which the app does only
    /// for an archive the person confirmed is gone: what was left of an
    /// archive extracted in place can no longer be given back after this.
    /// The files already extracted stay in the output folder.
    pub fn forget(&self, run: &str) -> BridgeResult<()> {
        let _changing = lock(&self.changing);
        if self
            .slot(run)
            .is_some_and(|s| s.state() == RunState::Running)
        {
            return Err(BridgeError::new(
                ErrorKind::Internal,
                "pause the run before forgetting it",
            ));
        }
        let record = read_record(&self.run_dir(run)).map_err(|_| {
            BridgeError::new(ErrorKind::Internal, format!("no run {run} is recorded"))
        })?;
        core(session::discard_held(&self.paths(run, &record.name)))?;
        lock(&self.runs).remove(run);
        remove_dir(&self.run_dir(run))
    }

    /// Refuses `archive` when it is the file of a run recorded under another
    /// key: the same document reached through another URI, such as another
    /// document root. Runs are keyed by URI, so without this the file would
    /// look fresh, and a tar already cut at its end still reads as a shorter
    /// archive: a second run would start on it, and the first could no
    /// longer give it back. Refused rather than continued, so a run keeps
    /// the one URI its record, grant and card name.
    fn refuse_another_run(
        &self,
        key: &str,
        archive: &Archive,
        password: Option<&str>,
    ) -> BridgeResult<()> {
        match self.run_of_file(key, archive, password) {
            None => Ok(()),
            Some(name) => Err(BridgeError::new(
                ErrorKind::Refused,
                format!(
                    "{} is the archive of an extraction that has not finished, opened as {name}. \
                     Continue that extraction, or discard it, first. Nothing was modified",
                    archive.name
                ),
            )),
        }
    }

    /// The name of a run, under another key than `key`, whose archive is
    /// the file `archive` holds. Matched by file, not by link: a run of this
    /// process by device and file number of the descriptor it holds; a
    /// recorded one by file number and length first, then by the core's own
    /// check of the run's identity record. Not by device number there, which
    /// a reboot can change.
    fn run_of_file(&self, key: &str, archive: &Archive, password: Option<&str>) -> Option<String> {
        let meta = archive.file.metadata().ok()?;
        let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
        if self.has_journal(key) {
            return None;
        }
        // Copied out first: the map is never locked across a file operation.
        let slots: Vec<(String, Arc<Slot>)> = lock(&self.runs)
            .iter()
            .map(|(k, s)| (k.clone(), s.clone()))
            .collect();
        let held = slots
            .iter()
            .filter(|(k, s)| k != key && (s.state() == RunState::Running || self.has_journal(k)))
            .find_map(|(_, s)| {
                let m = s.held.file.metadata().ok()?;
                (m.dev() == dev && m.ino() == ino).then(|| s.held.name.clone())
            });
        if held.is_some() {
            return held;
        }
        let entries = fs::read_dir(self.state_dir.join(RUNS)).ok()?;
        entries.flatten().find_map(|e| {
            let other = e.file_name().to_str()?.to_string();
            if other == key {
                return None;
            }
            let record = read_record(&self.run_dir(&other)).ok()?;
            if record.inode.is_some_and(|i| i != ino)
                || record.parts.is_empty() != archive.set.is_none()
            {
                return None;
            }
            let paths = self.paths(&other, &record.name);
            // A run with no journal has finished or never began.
            let (journal, _) = Journal::load(&paths).ok()?;
            let original = journal.parts.first().map_or(0, |p| p.1);
            // A set's first volume alone says nothing of the set's length;
            // a restore may have appended past the original length.
            let too_long = len > original && journal.restoring.is_none();
            if record.parts.is_empty() && (too_long || journal.keep && len != original) {
                return None;
            }
            // Only looking: no lock, and nothing is written. A password
            // the run needs and was not given can't rule the file out.
            match archive.open(
                &paths,
                Output::Named(record.output.clone()),
                false,
                password,
            ) {
                Ok(_) => Some(record.name),
                Err(e)
                    if find::<archive::PasswordNeeded>(&e).is_some()
                        || find::<archive::WrongPassword>(&e).is_some() =>
                {
                    Some(record.name)
                }
                Err(_) => None,
            }
        })
    }

    /// Whether the run under `key` has a journal: begun and not finished.
    fn has_journal(&self, key: &str) -> bool {
        read_record(&self.run_dir(key)).is_ok_and(|r| self.paths(key, &r.name).journal.exists())
    }

    fn slot(&self, run: &str) -> Option<Arc<Slot>> {
        lock(&self.runs).get(run).cloned()
    }

    fn archive(&self, handle: i64) -> BridgeResult<Arc<Archive>> {
        lock(&self.archives)
            .get(&handle)
            .cloned()
            .ok_or_else(|| BridgeError::new(ErrorKind::Internal, "the archive is no longer open"))
    }

    fn run_dir(&self, key: &str) -> PathBuf {
        self.state_dir.join(RUNS).join(key)
    }

    fn paths(&self, key: &str, name: &str) -> Paths {
        Paths::held(Path::new(name), &self.run_dir(key))
    }

    /// Whether `run` is recorded with no journal: it finished, or never
    /// began, and only [`Bridge::finish`] is left.
    fn ended(&self, run: &str) -> bool {
        read_record(&self.run_dir(run)).is_ok_and(|r| !self.paths(run, &r.name).journal.exists())
    }

    /// The folder a recorded run writes to, which it keeps, or `chosen`.
    /// A run with no journal (finished, or never begun) keeps nothing.
    fn output_for(&self, key: &str, chosen: &Path) -> PathBuf {
        match read_record(&self.run_dir(key)) {
            Ok(record) if self.paths(key, &record.name).journal.exists() => record.output,
            _ => chosen.to_path_buf(),
        }
    }
}

/// The volumes of the split set `picked` belongs to, first to last, among
/// `names`, the files in its folder; `None` for a whole archive. A volume
/// missing before the last one found is refused with the desktop's words.
pub fn volume_names(picked: &str, names: &[String]) -> BridgeResult<Option<Vec<String>>> {
    hatchzip_core::archive::storage::held_volume_names(picked, names).map_err(|e| BridgeError {
        detail: Detail::of(&e),
        ..BridgeError::new(ErrorKind::Refused, format!("{e:#}"))
    })
}

/// Checks a handed-over descriptor can be extracted, and gives its length
/// and whether it was opened for writing. Anything but a regular file (a
/// pipe from a provider that streams) is refused, as is a descriptor opened
/// write only or for appending. A read-only one is only extracted with the
/// archive kept.
fn check_descriptor(file: &File) -> BridgeResult<(u64, bool)> {
    let meta = file
        .metadata()
        .map_err(|e| BridgeError::new(ErrorKind::Io, format!("reading the archive: {e}")))?;
    if !meta.is_file() {
        return Err(BridgeError::new(
            ErrorKind::NotInPlace,
            "this document is not a file on this phone. Copy the archive to this phone first",
        ));
    }
    // SAFETY: F_GETFL only reads the flags of a descriptor `file` owns.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        let e = std::io::Error::last_os_error();
        return Err(BridgeError::new(
            ErrorKind::Io,
            format!("reading the archive: {e}"),
        ));
    }
    let mode = flags & libc::O_ACCMODE;
    if (mode != libc::O_RDWR && mode != libc::O_RDONLY) || flags & libc::O_APPEND != 0 {
        return Err(not_changeable());
    }
    Ok((meta.len(), mode == libc::O_RDWR))
}

/// [`check_descriptor`] for a volume of a split set, which comes through a
/// folder grant and so is always opened for reading and writing.
fn writable_descriptor(file: &File) -> BridgeResult<u64> {
    match check_descriptor(file)? {
        (len, true) => Ok(len),
        (_, false) => Err(not_changeable()),
    }
}

fn not_changeable() -> BridgeError {
    BridgeError::new(
        ErrorKind::NotInPlace,
        "this app may not change that file. Copy the archive to this phone first",
    )
}

fn read_record(dir: &Path) -> Result<Record> {
    let path = dir.join(RECORD);
    let text = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))
}

fn write_record(dir: &Path, record: &Record) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(RECORD);
    let tmp = dir.join("record.json.new");
    let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    serde_json::to_writer(&mut f, record)?;
    f.sync_all()
        .with_context(|| format!("flushing {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("saving {}", path.display()))?;
    Ok(())
}

/// A poisoned lock only means a thread panicked while holding it; the maps
/// it guards are never left half changed.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Decrypts a little of an encrypted archive, as the desktop does before
/// anything is deleted, so a wrong password is refused up front instead of
/// failing the run after the archive is partly cut.
fn check_password(job: &Job) -> BridgeResult<()> {
    if job.encrypted() {
        core(job.check_password())?;
    }
    Ok(())
}

fn fits(plan: session::SpacePlan) -> BridgeResult<()> {
    if plan.fits {
        return Ok(());
    }
    Err(BridgeError {
        detail: Some(Detail::NoSpace {
            more: Some(plan.needed.saturating_sub(plan.free)),
        }),
        ..BridgeError::new(
            ErrorKind::NotEnoughSpace,
            format!(
                "the extraction needs {} bytes free and {} are. Nothing was modified",
                plan.needed, plan.free
            ),
        )
    })
}

fn remove_dir(dir: &Path) -> BridgeResult<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(BridgeError::new(
            ErrorKind::Io,
            format!("removing {}: {e}", dir.display()),
        )),
        _ => Ok(()),
    }
}

/// A file name for a document URI: the same URI always gives the same run.
/// FNV-1a, since this only spreads names and guards nothing.
fn run_key(uri: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in uri.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn spawn(job: Job, journal: Journal, paths: Paths, slot: Arc<Slot>) -> std::io::Result<()> {
    thread::Builder::new()
        .name("hatchzip-run".into())
        .spawn(move || {
            let (bytes, commits) = (slot.clone(), slot.clone());
            let run = Run {
                job,
                journal,
                paths,
                stop: &slot.stop,
                progress: EngineProgress {
                    on_bytes: Box::new(move |n| {
                        bytes.done.fetch_add(n, Ordering::Relaxed);
                    }),
                    on_commit: Box::new(move |len| {
                        commits.archive_len.store(len, Ordering::Relaxed)
                    }),
                },
                keep_free: 0,
            };
            // A panic in the engine ends the run as failed instead of leaving
            // it "running" forever; the journal is as safe as at any crash.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run.execute()));
            let end = match result {
                Ok(Ok(Outcome::Finished(_))) => {
                    slot.done
                        .store(slot.total.load(Ordering::Relaxed), Ordering::Relaxed);
                    slot.archive_len.store(0, Ordering::Relaxed);
                    let ended = slot.held.ended(slot.keep);
                    (RunState::Finished, None, ended)
                }
                Ok(Ok(Outcome::Paused)) => (RunState::Paused, None, Ended::default()),
                Ok(Err(e)) => (
                    RunState::Failed,
                    Some(BridgeError::from_core(&e)),
                    Ended::default(),
                ),
                Err(_) => (
                    RunState::Failed,
                    Some(BridgeError::new(
                        ErrorKind::Internal,
                        "the engine stopped on an internal error",
                    )),
                    Ended::default(),
                ),
            };
            // Paused: the card on Start shows what this run had out. Not for
            // a failed run, whose last batch may be past its last commit:
            // Continue would start from less than the card said. Written
            // before the run is seen stopped, so the app's listing right
            // after never finds an older number.
            if end.0 == RunState::Paused {
                slot.save_out();
            }
            *lock(&slot.end) = end;
        })?;
    Ok(())
}

/// [`OUT`], when it was written after the journal's last save: a run that
/// was killed, or continued and committed since, has an older one.
fn read_out(out: &Path, journal: &Path) -> Option<Out> {
    let written = fs::metadata(out).and_then(|m| m.modified()).ok()?;
    let saved = fs::metadata(journal).and_then(|m| m.modified()).ok()?;
    if written < saved {
        return None;
    }
    serde_json::from_slice(&fs::read(out).ok()?).ok()
}

fn journal_original_len(journal: &Journal) -> u64 {
    journal
        .parts
        .iter()
        .fold(0u64, |acc, p| acc.saturating_add(p.1))
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "rar"))]
mod rar_tests;
