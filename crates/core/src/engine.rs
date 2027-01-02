//! In-place extraction, independent of the archive format.
//!
//! Units are processed from the highest offset down. After each batch the
//! archive is truncated to where the batch began, which every filesystem
//! supports, FAT32 and exFAT included, so this path needs no hole punching.
//!
//! A unit too large for the free space would need room for all of its
//! output before any of its archive bytes could go. Where the filesystem can
//! punch holes and the format can resume decoding mid-file, such a unit is
//! streamed instead: every [`stream_step`] of output it is flushed, a resume
//! point is journaled, and only then are the archive bytes before that point
//! punched out. The archive's length stays the same until the unit commits
//! through the ordinary path.
//!
//! Before any archive bytes are freed, at a commit or at a resume point, the
//! output they were decoded to is read back from its path and compared with
//! a checksum of what was written (see [`Written`]), so a file that another
//! program removed or changed in the meantime stops the run while the
//! archive still holds it.
//!
//! A compressed tar is one stream that decodes only from the front, so it is
//! one unit holding every entry, always streamed, front to back, with resume
//! points between the files as well as inside them (see
//! [`Run::stream_solid`]). Without hole punching it still streams, so a
//! crash resumes from the last point, but nothing is freed until the end.
//!
//! A format whose decoder finds a unit only by reading everything before it
//! (RAR, through UnRAR) says so with [`Format::serial`]; its batches are
//! decoded on one thread, lowest unit first, by one worker.
//!
//! An extraction that keeps the archive (`Journal::keep`) runs the same
//! batches, checks and commits, so it resumes the same way, but never
//! truncates, punches or deletes: its storage is protected, and the run
//! frees nothing, exactly like an output on another disk.
//!
//! An extraction of some entries only ([`Job::select`]) must keep the
//! archive, since truncating it would destroy the entries left out. Units
//! with nothing selected are dropped from the job; a unit that holds both,
//! such as a solid 7z block, is still decoded whole, and what was not
//! selected is read and discarded.

pub mod nested;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;

use crate::archive::names::{NameEncoding, NameMode};
use crate::archive::resumable::{self, Decoder};
use crate::archive::storage::{Reads, Shared, Storage, Tail};
use crate::archive::targz::{Event, Profile};
use crate::archive::{
    self, BlockRestarts, Codec, DamagedData, Fault, Format, Item, Kind, PasswordCheck, Proof, Sink,
    SolidStream, SolidWalker, Stream, Unit, Worker, lzma2,
};
use crate::download_mark::{self, Mark};
use crate::fsutil::Alloc;
use crate::journal::{Damage, DamagedEntry, Journal, Link, LinkKind, Paths, Resume, TarAt};
use crate::one_line;
use crate::renames::Renames;
use crate::session::FileBound;
use crate::writers::{self, Pool, Writers};
use crate::{folders, fsutil, platform, replace};

/// Larger batches extract in parallel better, smaller ones redo less work
/// after a crash and keep the archive shrinking in fine steps.
const BATCH_MAX_UNITS: usize = 512;
const BATCH_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const BUF_SIZE: usize = 1024 * 1024;
/// Free space the runtime guard keeps while a compressed stream is between
/// resume points. This is not part of the space used by output.
const STREAM_HEADROOM: u64 = 2 * BUF_SIZE as u64;
/// How much of an entry a sink gathers before it writes it. A decoder
/// returns what one buffer of its input decodes to, and the zip crate hands
/// it 8 KiB at a time: 250 MiB that deflate could not shrink came out of it
/// in 32,006 reads, and went to the file in as many writes. Gathered, they
/// are 970. libarchive hands a ZIP entry's data on 256 KiB at a time.
const GATHER: usize = 256 * 1024;
const MAX_SYMLINK: u64 = 64 * 1024;

/// Output written between two resume points of a streamed unit. Each point
/// costs a flush and a journal write; the space check counts one step as the
/// most a streamed unit holds that its archive bytes don't offset.
const STREAM_STEP: u64 = 256 * 1024 * 1024;

fn stream_step() -> u64 {
    test_knob("HATCHZIP_STREAM_STEP").map_or(STREAM_STEP, u64::from)
}

/// [`stream_step`] for `solid`, which may ask for a larger one. Not where
/// the test suite sets it.
fn step_of(solid: &dyn SolidStream) -> u64 {
    match always_stream() {
        true => stream_step(),
        false => stream_step().max(solid.step()),
    }
}

/// Units smaller than this are always extracted whole: streaming one would
/// save less than a couple of steps.
pub(crate) fn stream_threshold() -> u64 {
    2 * stream_step()
}

/// The test suite streams every unit it can, whether it fits or not, so the
/// streaming path runs on small archives.
fn always_stream() -> bool {
    test_knob("HATCHZIP_STREAM_STEP").is_some()
}

/// More than any disk holds. An archive whose files add up to more is
/// refused, so the space check's sums of sizes stay far from overflowing.
const MAX_TOTAL_SIZE: u64 = 1 << 62;

/// The most an archive may hold after its last unit: the index and whatever
/// else is saved before the extraction starts. Journals use it too, so a
/// saved tail larger than any index is refused before it is read.
pub(crate) fn max_tail() -> u64 {
    test_knob("HATCHZIP_MAX_TAIL").map_or(1_000_000_000, u64::from)
}

/// What every file and link a run creates takes besides its data: its own
/// record in the file system's metadata. On a 64 MB APFS disk image, 3,000
/// files of one byte each took 418 bytes more than their 4 KiB blocks, and
/// an NTFS file record is 1 KiB. Counting only the blocks, a ZIP of 5,000
/// such files stopped after 4,490 on a disk with exactly the planned space.
pub const ENTRY_RECORD: u64 = 1024;

/// What the run's own files beside the archive take while it runs, on a
/// disk that allocates as `alloc`, each in whole blocks with its record: the
/// saved tail, the list of folders and the journal, which a fresh run
/// writes, and the temporary copy each journal save writes before it takes
/// the journal's place. `journal` is the most the journal will hold
/// ([`Job::journal_bound`]). A resumed run already has the others, so only
/// the copy is new. On an APFS image extracted to exactly the plan, the
/// journal and the tail took a 4 KiB block each, and the plan, which counted
/// the tail's 246 bytes and no journal, was 8.1 KB short.
pub(crate) fn side_files(
    units: &[Unit],
    tail: u64,
    journal: u64,
    fresh: bool,
    alloc: Alloc,
) -> u64 {
    let file = |bytes: u64| match bytes {
        0 => 0,
        n => alloc.file(n).saturating_add(ENTRY_RECORD),
    };
    let journal = file(journal);
    if !fresh {
        return journal;
    }
    let folders: u64 = units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind == Kind::Dir)
        // `{"path":…,"mode":…,"mtime":[…,…]},` with every number at its
        // longest is the path and 71 bytes.
        .map(|i| json_len(&i.path).saturating_add(80))
        .fold(0, u64::saturating_add);
    file(tail.max(1))
        .saturating_add(file(folders))
        .saturating_add(journal.saturating_mul(2))
}

/// How long `value` is written as JSON, as the journal writes it. A path
/// JSON can't hold as text is counted as long as escaping could make it.
pub(crate) fn json_len<T: serde::Serialize + ?Sized + AsRef<std::ffi::OsStr>>(value: &T) -> u64 {
    serde_json::to_vec(value).map_or_else(
        |_| {
            (value.as_ref().len() as u64)
                .saturating_mul(6)
                .saturating_add(2)
        },
        |b| b.len() as u64,
    )
}

/// The most a gzip resume point adds to a journal: its window of the last
/// 32 KiB of output, written as hex, and the rest of the point, the path of
/// the file it lies in aside. Points of the other formats carry a few
/// bytes of state at most.
const POINT_BOUND: u64 = 2 * 32 * 1024 + 1024;

/// Besides its path key, a backup identity takes at most 173 JSON bytes
/// (three u64s, two timestamp pairs, field names and punctuation). A
/// finished hard link target with its checkpoint and mtime takes less.
const IDENTITY_BOUND: u64 = 176;
// Finished identity, a SHA-256 digest as a JSON array, and punctuation.
const SKIP_OUTPUT_BOUND: u64 = 352;

/// What the journal of a run over `units` holds at most, besides what
/// depends on the output folder ([`journal_bound_in`]) and on the archive's
/// volumes: its fixed fields, every link with its path and target, a resume
/// point when `streams`, inside the longest path (at least `longest`, an
/// entry's name before it was renamed), and the entries saved as damaged
/// when `damaged`: one for each file, up to the run's limit, each listing
/// the archive's volumes, `parts` bytes of names.
pub(crate) fn journal_bound_of(
    units: &[Unit],
    streams: bool,
    damaged: bool,
    parts: u64,
    longest: u64,
) -> u64 {
    let items = || units.iter().flat_map(|u| &u.items);
    let mut bytes: u64 = 4096;
    for i in items() {
        let link = match &i.kind {
            // The target is the link's data, `size` bytes, any of which
            // JSON may have to escape.
            Kind::Symlink => i.size.saturating_mul(6),
            // A RAR digest and copy metadata, plus the pending target identity.
            Kind::HardLink(to) | Kind::FileCopy(to) => json_len(to)
                .saturating_mul(2)
                .saturating_add(256 + IDENTITY_BOUND),
            _ => continue,
        };
        bytes = bytes
            .saturating_add(json_len(&i.path))
            .saturating_add(link)
            .saturating_add(64);
    }
    let longest = items()
        .map(|i| json_len(&i.path))
        .max()
        .unwrap_or(0)
        .max(longest);
    if streams {
        bytes = bytes.saturating_add(POINT_BOUND).saturating_add(longest);
    }
    if damaged {
        let files = items().filter(|i| i.kind == Kind::File).count();
        let each = longest.saturating_add(160).saturating_add(parts);
        bytes = bytes.saturating_add((files.min(MAX_DAMAGED) as u64).saturating_mul(each));
    }
    bytes
}

/// What the journal holds that depends on the output folder `out`: its
/// path, the folders the run creates there (the highest new folder of each
/// branch), the entries already there that a run replacing files sets aside
/// and lists, and `case_folders`, the folders where names differ in case.
pub(crate) fn journal_bound_in(units: &[Unit], out: &Path, case_folders: u64) -> u64 {
    let mut bytes = json_len(out)
        .saturating_add(64)
        .saturating_add(case_folders);
    if fs::symlink_metadata(out).is_err() {
        // Everything is new: the output folder is the one folder made.
        return bytes.saturating_add(16);
    }
    let mut folders: BTreeSet<&Path> = BTreeSet::new();
    for i in units.iter().flat_map(|u| &u.items) {
        if fs::symlink_metadata(out.join(&i.path)).is_ok() && i.kind != Kind::Dir {
            // Skip lists the path in both the choices and the output records.
            bytes = bytes
                .saturating_add(json_len(&i.path).saturating_mul(2))
                .saturating_add(SKIP_OUTPUT_BOUND);
        }
        let own = (i.kind == Kind::Dir).then_some(i.path.as_path());
        folders.extend(own.into_iter().chain(i.path.ancestors().skip(1)));
    }
    for f in folders.into_iter().filter(|f| !f.as_os_str().is_empty()) {
        let parent_there = f
            .parent()
            .is_none_or(|p| p.as_os_str().is_empty() || fs::symlink_metadata(out.join(p)).is_ok());
        if parent_there && fs::symlink_metadata(out.join(f)).is_err() {
            bytes = bytes.saturating_add(json_len(f)).saturating_add(8);
        }
    }
    bytes
}

/// What a unit's files and links take on a disk that allocates as `alloc`
/// says: each one's data rounded up to whole blocks, so a file of one byte
/// takes a block and one of exactly two blocks takes two, plus what a large
/// file may keep past its data ([`Alloc::file`]), plus its record. Folders
/// are counted once for the whole run, by [`new_folders`].
fn on_disk(u: &Unit, alloc: Alloc) -> u64 {
    u.items
        .iter()
        .filter(|i| i.kind != Kind::Dir)
        .fold(0u64, |sum, i| {
            sum.saturating_add(alloc.file(i.size))
                .saturating_add(ENTRY_RECORD)
        })
}

/// How many folders each of `units` is the first to need, taken in the
/// order they are extracted: its own folder entries and every folder above
/// its items. Each takes at least a block, which on ext4 is a whole block
/// per folder and on APFS covers its records. A folder that is there
/// already is counted too, which errs on the safe side.
fn new_folders(units: &[Unit]) -> Vec<u64> {
    let mut seen: HashSet<&Path> = HashSet::new();
    units
        .iter()
        .map(|u| {
            let mut n = 0;
            for item in &u.items {
                let own = (item.kind == Kind::Dir).then_some(item.path.as_path());
                // Every folder in `seen` has its parents there too, so the
                // walk up stops at the first one already counted.
                for folder in own.into_iter().chain(item.path.ancestors().skip(1)) {
                    if folder.as_os_str().is_empty() || !seen.insert(folder) {
                        break;
                    }
                    n += 1;
                }
            }
            n
        })
        .collect()
}

pub struct Job {
    pub storage: Arc<Storage>,
    pub format_name: &'static str,
    format: Box<dyn Format>,
    /// Units still to do, highest offset first.
    pub units: Vec<Unit>,
    pub tail_start: u64,
    /// Where the archive currently ends: its original length, or wherever
    /// the last commit truncated it.
    pub top: u64,
    /// Whether the archive's filesystem can free bytes inside a file, and
    /// what punching costs around a range there. Probed once, on first use.
    punch: OnceLock<Option<Punch>>,
    /// [`Job::journal_bound`], worked out once.
    journal_bound: OnceLock<u64>,
    /// How long a resumed run's journal is as it was loaded: its lists of
    /// files set aside and folders made are fixed by then.
    journal_len: Option<u64>,
    /// The run will be allowed to go past damaged entries
    /// ([`Job::plan_skipping_damaged`]), so the plan counts them.
    skip_planned: bool,
    /// For an archive handed over open, the folder to try punching in: see
    /// [`Self::punch_beside`].
    punch_probe: Option<PathBuf>,
    /// The streamed unit a previous run left half done, if any.
    resume: Option<Resume>,
    /// Whether a run may have extracted anything yet. Until it has, what
    /// sits at the paths of entries belongs to the person: a fresh archive,
    /// or a run still moving the files it replaces aside.
    started: bool,
    /// Entries whose paths differ only in case. A filesystem that ignores
    /// case would put both in one place, so these depend on the destination:
    /// see [`Job::check_case`]. A resumed run goes by what its journal
    /// recorded when it began, since a tar no longer lists the entries it
    /// has extracted.
    case_clashes: Box<CaseClashes>,
    /// The entries chosen, when only some are extracted.
    only: Option<Only>,
    /// The output folder is one its person goes on using; see
    /// [`Journal::shared`]. Only the part files are this run's then.
    shared: bool,
    /// An export set can share the destination even before its first collision.
    pub(crate) merging: bool,
    pub(crate) owned: crate::ownership::Files,
    pub(crate) staging: crate::ownership::Staging,
    /// This run may save a damaged entry as far as it decoded and go on,
    /// instead of stopping at it: see [`Job::allow_skip`].
    skip: bool,
    /// A run of this extraction was allowed to, now or earlier, so a
    /// `.damaged` file at the path of an entry left to do is its own.
    skipped: bool,
    /// The damaged entries of the batch being extracted, until its commit
    /// puts them in the journal.
    found: Mutex<Vec<DamagedEntry>>,
    /// Paths of links already recorded in the journal, made only at the end.
    pending_links: Vec<PathBuf>,
    /// Files finished and named since the last commit or resume point and
    /// not flushed yet, where [`platform::DEFER_FILE_SYNC`] leaves that to
    /// [`Job::flush_finished`]. Each run keeps its own: the tests run
    /// extractions side by side in one process.
    unflushed: Unflushed,
    /// How many threads write the large files of a unit decoded on one.
    writers: Writers,
    activity: ActivityMonitor,
    /// Entries extracted under another name than the archive's, already
    /// applied to `units`; see [`Renames`].
    pub renamed: Renames,
    /// Whether this extraction was opened with trailing space/dot renaming
    /// (`--rename-trailing`).
    pub(crate) rename_trailing: bool,
    /// Case-only pairs introduced by trailing space/dot renaming, folded into
    /// [`Self::case_clashes`] by [`Self::check_layout`].
    rename_case_pairs: Vec<(PathBuf, PathBuf)>,
    /// Hard-link refusal computed against the archive's original names before
    /// [`Renames::apply`] rewrote entry paths and hard-link targets, surfaced
    /// by [`Self::check_layout`] on fresh opens.
    dangling_hard_link: Option<String>,
    /// The archive's download mark; see [`crate::download_mark`].
    mark: Arc<Mark>,
    /// [`Reads::gaps`] when the current batch or stream unit began.
    batch_gaps: u64,
}

/// Files waiting for [`Job::flush_finished`], shared with the writer
/// threads that finish some of them ([`crate::writers`]).
pub(crate) type Unflushed = Arc<Mutex<Vec<Deferred>>>;

/// A file waiting for [`Job::flush_finished`].
pub(crate) struct Deferred {
    /// The entry, as the archive names it.
    name: PathBuf,
    at: PathBuf,
    len: u64,
}

/// A file that was not at an entry's path when the run looked is there now,
/// in a folder the run shares with its person. It was not written over.
#[derive(Debug)]
pub(crate) struct InTheWay(pub PathBuf);

impl std::fmt::Display for InTheWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is in the way of a file that is being put back, and it was not written over. \
             Run `hatchzip pack --restore` on this archive again: what is there is compared \
             with the archive and kept, with the archive's copy next to it if they differ",
            self.0.display()
        )
    }
}

impl std::error::Error for InTheWay {}

/// Whether an output rename must flush its new name: when the output is on
/// another volume from the journal, or on a file system whose journal save
/// does not order the rename. The journal is next to the archive unless a
/// front end keeps it elsewhere, as one handed the archive open must.
fn names_need_flush(paths: &Paths, out: &Path) -> bool {
    !(fsutil::same_filesystem(&paths.journal, out) && platform::journal_save_orders_renames(out))
}

/// See [`Job::defer_flush`].
pub(crate) fn defer_flush(list: &Mutex<Vec<Deferred>>, item: &Item, at: &Path) {
    list.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Deferred {
            name: item.path.clone(),
            at: at.to_path_buf(),
            len: item.size,
        });
}

/// Gives a finished file its name. In a shared folder nothing already at
/// that name is replaced. `flush` flushes the new name; see
/// [`names_need_flush`].
pub(crate) fn place(part: &Path, dest: &Path, shared: bool, flush: bool) -> Result<()> {
    if !shared {
        return Ok(platform::rename_flushed(part, dest, flush)?);
    }
    appear(dest);
    match platform::rename_no_replace(part, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Err(anyhow::Error::new(InTheWay(dest.to_path_buf())))
        }
        Err(e) => Err(e.into()),
    }
}

/// Lets the test suite put a file at an entry's path just before the run
/// gives its own file that name, as the folder's person might:
/// `HATCHZIP_APPEAR=<file name>`. Once, and in debug builds only.
pub(crate) fn appear(dest: &Path) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if !cfg!(debug_assertions) {
        return;
    }
    let named = std::env::var_os("HATCHZIP_APPEAR");
    if named.as_deref().is_some_and(|name| dest.ends_with(name))
        && !DONE.swap(true, Ordering::Relaxed)
        && let Ok(mut file) = platform::create_new_no_follow(dest)
    {
        let _ = file.write_all(b"appeared while the files were put back");
    }
}

/// How many damaged entries one extraction keeps track of. They are listed
/// in the journal, which is rewritten at every commit.
const MAX_DAMAGED: usize = 100_000;

/// The entries an extraction is limited to. `units` then holds only units
/// with something selected, and their items only what is selected.
struct Only {
    /// As the journal records them: every path chosen, and the targets of
    /// the hard links among them.
    paths: Vec<PathBuf>,
    /// The unit as the archive has it, for each unit that also holds entries
    /// left out: a solid block decodes only whole, in order.
    whole: HashMap<u64, Unit>,
    /// Where every unit began before the selection dropped those it has
    /// nothing in: see [`Job::damaged_parts`].
    starts: Vec<u64>,
}

/// Whether `path` is one of `only` or lies inside a folder among them.
pub fn picks(only: &[PathBuf], path: &Path) -> bool {
    only.iter().any(|p| path.starts_with(p))
}

/// A path to select, as typed: `docs`, `docs/` and `./docs` are the same
/// folder. Anything that could not be a path inside the archive is refused.
pub fn selection_path(given: &Path) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for c in given.components() {
        match c {
            Component::Normal(n) => path.push(n),
            Component::CurDir => {}
            _ => bail!(
                "'{}' is not a path inside the archive. Give it as the archive lists it, such as \
                 docs/readme.txt. Nothing was modified",
                given.display()
            ),
        }
    }
    if path.as_os_str().is_empty() {
        bail!(
            "'{}' names no entry. Give a path as the archive lists it, such as docs/readme.txt. \
             Nothing was modified",
            given.display()
        );
    }
    Ok(path)
}

/// How many folders of one archive may hold names that differ only in case.
/// A run lists them in its journal, which is rewritten at every commit, and a
/// real tree has a handful.
const MAX_CASE_FOLDERS: usize = 1000;

/// Names of an archive differ only in case, and the output folder is not
/// known to keep such names apart, so the extraction is refused before
/// anything is changed. Front ends look for it to say what to do in their
/// own language: rename one of the names, or extract elsewhere.
#[derive(Debug)]
pub struct CaseClash {
    message: String,
}

impl CaseClash {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CaseClash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CaseClash {}

/// The entries of a fresh archive whose paths differ only in case.
#[derive(Default)]
pub(crate) struct CaseClashes {
    /// One pair for each folder where such names meet, as a path inside the
    /// output folder.
    pub(crate) met_in: BTreeMap<PathBuf, (PathBuf, PathBuf)>,
    /// A pair outside plain ASCII, which a system that normalizes names may
    /// make one file wherever it lands.
    beyond_ascii: Option<(PathBuf, PathBuf)>,
    /// A resumed run has no list of its own, only what its journal recorded.
    recorded: Vec<PathBuf>,
    recorded_beyond_ascii: bool,
    /// For each folder, a long name and the entry whose name Windows may
    /// give it as its short one.
    short: BTreeMap<PathBuf, (PathBuf, PathBuf)>,
}

impl CaseClashes {
    /// How long the folders where names meet are written in a journal, as
    /// its `case_folders`, each with room for a separator.
    pub(crate) fn folders_json_len(&self) -> u64 {
        let folders = self.met_in.keys().chain(&self.recorded);
        folders
            .map(|f| json_len(f).saturating_add(4))
            .fold(0, u64::saturating_add)
    }

    /// `names` is every file, link and folder, sorted: the path with case
    /// folded, the path, and whether it is a file or link.
    fn of(names: &[(String, &Path, bool)]) -> Self {
        let mut clashes = Self::default();
        for group in names.chunk_by(|a, b| a.0 == b.0) {
            // Folders alone just merge on a filesystem that ignores case.
            if !group.iter().any(|n| n.2) {
                continue;
            }
            // A path shares the most components with the nearest file on
            // either side. These pairs cover every meeting folder without
            // imposing case separation between folders alone in a branch.
            let mut previous_file = None;
            for (_, path, is_file) in group {
                if let Some(file) = previous_file {
                    clashes.add_pair(file, path);
                }
                if *is_file {
                    previous_file = Some(*path);
                }
            }
            let mut next_file = None;
            for (_, path, is_file) in group.iter().rev() {
                if *is_file {
                    next_file = Some(*path);
                } else if let Some(file) = next_file {
                    clashes.add_pair(path, file);
                }
            }
        }
        clashes
    }

    /// Refuses names that differ only in case, unless the folder where they
    /// meet inside `out` is known to keep them apart: see [`Job::check_case`].
    pub(crate) fn check(&self, out: &Path) -> Result<()> {
        check_case_record(out, &self.recorded, self.recorded_beyond_ascii)?;
        if let Some((a, b)) = self.beyond_ascii.as_ref().filter(|_| normalizes_names()) {
            return Err(CaseClash::new(format!(
                "'{}' and '{}' {}, and with characters outside ASCII this \
                 system may treat them as one file on any volume; extraction refused. Extract \
                 this archive with another program",
                one_line(a),
                one_line(b),
                how_they_differ(a, b)
            ))
            .into());
        }
        let met_in = &self.met_in;
        if met_in.len() > MAX_CASE_FOLDERS {
            return Err(CaseClash::new(format!(
                "this archive has names that differ only in case in {} folders, more than \
                 HatchZip can keep track of; extraction refused. Extract this archive with \
                 another program",
                met_in.len()
            ))
            .into());
        }
        let folders = met_in.keys().map(PathBuf::as_path);
        if let Some((met, nearest)) = first_not_apart(out, folders, keeps_case_apart) {
            let (a, b) = &met_in[met];
            return Err(CaseClash::new(format!(
                "'{}' and '{}' {}, and {} is not known to keep such names \
                 apart; extraction refused. Extract to a folder on a case-sensitive filesystem, \
                 or with another program",
                one_line(a),
                one_line(b),
                how_they_differ(a, b),
                one_line(&nearest)
            ))
            .into());
        }
        Ok(())
    }

    /// Fills [`CaseClashes::short`] from `names`, as [`CaseClashes::of`]
    /// takes them.
    fn add_short_names(&mut self, names: &[(String, &Path, bool)]) {
        fn split(path: &Path) -> Option<(String, Cow<'_, str>)> {
            let folder = fsutil::fold_name(&path.parent()?.to_string_lossy());
            Some((folder, path.file_name()?.to_string_lossy()))
        }
        let mut short: HashMap<(String, platform::ShortStem), &Path> = HashMap::new();
        // Few archives hold a name with a tilde, and the rest end here.
        for (_, path, _) in names.iter().filter(|n| n.0.contains('~')) {
            let Some((folder, name)) = split(path) else {
                continue;
            };
            for stem in platform::stems_behind(&name) {
                short.insert((folder.clone(), stem), path);
            }
        }
        if short.is_empty() {
            return;
        }
        for (_, path, _) in names {
            let Some((folder, name)) = split(path) else {
                continue;
            };
            for stem in platform::stems_of(&name) {
                if let Some(taken) = short.get(&(folder.clone(), stem)) {
                    self.short
                        .entry(path.parent().unwrap_or(Path::new("")).to_path_buf())
                        .or_insert_with(|| (path.to_path_buf(), taken.to_path_buf()));
                }
            }
        }
    }

    /// Refuses a long name next to the name Windows may give it as its short
    /// one, where `out` gives files short names: opening either would open
    /// the same file, so one entry would replace the other.
    pub(crate) fn check_short_names(&self, out: &Path) -> Result<()> {
        let folders = self.short.keys().map(PathBuf::as_path);
        if let Some((met, nearest)) =
            first_not_apart(out, folders, |dir| !platform::gives_short_names(dir))
        {
            let (long, short) = &self.short[met];
            bail!(
                "in {}, Windows also gives files a short name, and the one for '{}' can be \
                 '{}', which is another entry of this archive, so one could replace the other; \
                 extraction refused. Extract to a drive without short names, or with another \
                 program",
                one_line(&nearest),
                one_line(long),
                one_line(short)
            );
        }
        Ok(())
    }

    /// Refuses `a` and `b`, two paths in `out` that differ only in case, as
    /// [`CaseClashes::check`] refuses such a pair of a whole archive: for an
    /// extraction that meets its names one at a time.
    pub(crate) fn check_pair(out: &Path, a: &Path, b: &Path) -> Result<()> {
        let mut clashes = Self::default();
        clashes.add_pair(a, b);
        clashes.check(out)
    }

    fn add_pair(&mut self, a: &Path, b: &Path) {
        self.met_in
            .entry(meeting_folder(a, b))
            .or_insert_with(|| (a.to_path_buf(), b.to_path_buf()));
        if !(a.to_string_lossy().is_ascii() && b.to_string_lossy().is_ascii()) {
            self.beyond_ascii
                .get_or_insert_with(|| (a.to_path_buf(), b.to_path_buf()));
        }
    }
}

/// How two names one folder may take for one file differ: `é` written as
/// one character or as `e` and an accent is no difference of case, though
/// both spellings print the same.
fn how_they_differ(a: &Path, b: &Path) -> &'static str {
    use unicode_normalization::{UnicodeNormalization, is_nfc};
    let (a, b) = (a.to_string_lossy(), b.to_string_lossy());
    if a.nfc().eq(b.nfc()) {
        "are one name with its accented letters encoded two ways"
    } else if is_nfc(&a) != is_nfc(&b) {
        "differ in case and in how their accented letters are encoded"
    } else {
        "differ only in case"
    }
}

/// The folder holding the first names that differ between `a` and `b`, as a
/// path inside the output folder. That one decides: if it keeps them apart,
/// everything below is in two different folders.
fn meeting_folder(a: &Path, b: &Path) -> PathBuf {
    a.components()
        .zip(b.components())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect()
}

/// Whether `dir` is known to keep apart names that differ only in case. A
/// debug build can be told it isn't, anywhere or at one folder, so that tests
/// reach the refusals on a disk that does.
pub(crate) fn keeps_case_apart(dir: &Path) -> bool {
    let at = std::env::var_os("HATCHZIP_IGNORE_CASE_AT").filter(|_| cfg!(debug_assertions));
    test_knob("HATCHZIP_IGNORE_CASE").is_none()
        && at.is_none_or(|at| Path::new(&at) != dir)
        && platform::case_sensitive(dir)
}

/// Whether this system can make one file of different names even where case
/// is kept. Likewise, so that tests reach the refusal everywhere.
fn normalizes_names() -> bool {
    platform::NORMALIZES_NAMES || test_knob("HATCHZIP_NORMALIZE_NAMES").is_some()
}

/// What a run recorded when it began, asked again: the output folder can have
/// moved to a filesystem that ignores case, or to a system that normalizes
/// names, and a tar no longer lists the entries it has extracted. There, an
/// entry left to do resolves to its twin that is already out, which a resume
/// would overwrite and a restore would delete as its own.
pub(crate) fn check_case_record(out: &Path, folders: &[PathBuf], beyond_ascii: bool) -> Result<()> {
    if beyond_ascii && normalizes_names() {
        bail!(
            "this extraction has names that differ only in case with characters outside ASCII, \
             which this system may treat as one file, so going on here could lose files. Go on \
             where it started"
        );
    }
    let folders = folders.iter().map(PathBuf::as_path);
    if let Some((_, nearest)) = first_not_apart(out, folders, keeps_case_apart) {
        bail!(
            "this extraction has names that differ only in case, and {} is not known to keep \
             such names apart, so going on here could lose files. Move the output folder back \
             to a case-sensitive filesystem and run the command again",
            nearest.display()
        );
    }
    Ok(())
}

/// The first of `folders`, paths inside `out`, whose names `apart` can't
/// vouch for, with the folder it asked. A folder that doesn't exist yet takes
/// after the nearest one above it that does, which can be a mount of its own.
fn first_not_apart<'a>(
    out: &Path,
    folders: impl IntoIterator<Item = &'a Path>,
    apart: impl Fn(&Path) -> bool,
) -> Option<(&'a Path, PathBuf)> {
    let mut known = HashMap::new();
    for folder in folders {
        let nearest = if folder.as_os_str().is_empty() {
            fsutil::existing_ancestor(out)
        } else {
            fsutil::existing_ancestor(&out.join(folder))
        };
        let ok = match known.get(&nearest) {
            Some(ok) => *ok,
            None => {
                let ok = apart(&nearest);
                known.insert(nearest.clone(), ok);
                ok
            }
        };
        if !ok {
            return Some((folder, nearest));
        }
    }
    None
}

/// The tail is read into memory when the extraction begins and stays there
/// until it ends. An index is nowhere near [`max_tail`], so a new
/// extraction of an archive that holds more after its last unit is refused,
/// and a journal checks its saved tail against the same bound before
/// reading it.
pub(crate) fn check_tail(len: u64, tail_start: u64) -> Result<()> {
    if len.saturating_sub(tail_start) > max_tail() {
        bail!(
            "this archive holds more than {} after its last entry, which HatchZip would \
             have to keep in memory for the whole extraction. The archive was not modified",
            human(max_tail())
        );
    }
    Ok(())
}

/// What [`Job::open`] refuses in any archive's units, whatever the format:
/// data past the end of the file, two units at one offset, sizes no disk
/// holds, names this system can't create and entries listed twice. Drops
/// the units from `top` up, which an earlier run extracted, and sorts the
/// rest highest offset first.
pub(crate) fn check_units(
    units: &mut Vec<Unit>,
    len: u64,
    tail_start: u64,
    top: u64,
    rename_trailing: bool,
) -> Result<()> {
    // Units from `top` up were extracted by an earlier run. Ones that
    // start at or past the end of the file never existed, and dropping
    // them quietly would lose their files with the archive.
    if tail_start > len || units.iter().any(|u| u.start >= len) {
        return Err(archive::Damaged(anyhow!(
            "this archive records data past the end of the file, so it is damaged or \
             incomplete. Nothing was modified"
        ))
        .into());
    }
    units.retain(|u| u.start < top);
    units.sort_by_key(|u| std::cmp::Reverse(u.start));
    // A unit owns its bytes up to the next one's start. Two that start
    // at the same offset can't both own them: committing one would
    // truncate the other before it is extracted.
    if units.windows(2).any(|w| w[0].start == w[1].start) {
        bail!(
            "two parts of this archive start at the same offset, so extracting it in place \
             could destroy data before it is extracted; extraction refused"
        );
    }
    let total = units
        .iter()
        .flat_map(|u| &u.items)
        .try_fold(0u64, |sum, i| sum.checked_add(i.size));
    if total.is_none_or(|t| t > MAX_TOTAL_SIZE) {
        return Err(archive::Damaged(anyhow!(
            "the file sizes recorded in this archive add up to more than any disk can hold, \
             so the archive is damaged. Nothing was modified"
        ))
        .into());
    }

    // Links are made last, once the archive is gone, so a system that can't
    // make one has to say so now.
    let links = units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind == Kind::Symlink)
        .count();
    if links > 0 && (!platform::SYMLINKS || platform::android_rules_forced()) {
        bail!(
            "Android's shared storage cannot hold symbolic links; this archive has {links}. \
             The archive was not modified"
        );
    }

    let mut seen = HashSet::new();
    for item in units.iter().flat_map(|u| &u.items) {
        let rule = if rename_trailing && platform::path_len(&item.path) > platform::MAX_PATH_LEN {
            // `Renames::plan_for` leaves entries longer than the system allows
            // out of its map (just as `check_layout` does), so a trailing space
            // or dot on such a path is not renamed here; `session::check_path_lengths`
            // refuses it unless `--only` or `--exclude` leaves it out, while
            // any other invalid component is still refused right here.
            crate::renames::RenameRule::Trailing
        } else {
            crate::renames::RenameRule::Default
        };
        if let Some((why, suggest)) = crate::renames::path_problem(&item.path, rule) {
            let err = anyhow!(
                "'{}' cannot be created at this location: {why}. The archive was not modified",
                one_line(&item.path)
            );
            let err = if suggest {
                archive::TrailingName(err).into()
            } else {
                err
            };
            return Err(archive::NameRefused(err, None).into());
        }
        if item.kind != Kind::Dir && !seen.insert(item.path.as_path()) {
            return Err(archive::NameRefused(
                anyhow!(
                    "'{}' appears more than once in the archive; extraction refused",
                    one_line(&item.path)
                ),
                None,
            )
            .into());
        }
    }
    Ok(())
}

/// The suffix HatchZip gives a file while it writes it that `path` ends a
/// component with, if any. Every file is first written under its name plus
/// such a suffix. An entry named so would share that name with another
/// entry's file, and which of the two is lost would depend on timing. Pack
/// writes an archive under its name plus its own suffix and removes one an
/// earlier run left, and so does an extraction from a pipe, so an archive
/// may not bring one of those either.
pub(crate) fn writing_suffix(path: &Path) -> Option<&'static str> {
    path.iter().find_map(|c| {
        let name = c.to_string_lossy().to_lowercase();
        [
            PART_SUFFIX,
            PIPE_PART_SUFFIX,
            crate::pack::TEMP_SUFFIX,
            crate::pack::remove::WORK_SUFFIX,
            crate::convert::WORK_SUFFIX,
        ]
        .into_iter()
        .find(|s| name.ends_with(*s))
    })
}

/// Refuses any hard link in `units` whose target is not a file or symbolic
/// link in `units`. Called against the archive's original names before
/// [`Renames::apply`] so a hard link targeting a renamed name that never
/// existed in the archive is refused instead of matching the renamed entry.
pub(crate) fn check_hard_links(units: &[Unit]) -> Result<()> {
    let items = || units.iter().flat_map(|u| &u.items);
    let linkable: HashSet<&Path> = items()
        .filter(|i| matches!(i.kind, Kind::File | Kind::Symlink))
        .map(|i| i.path.as_path())
        .collect();
    for item in items() {
        if let Kind::HardLink(target) | Kind::FileCopy(target) = &item.kind
            && !linkable.contains(target.as_path())
        {
            bail!(
                "hard link '{}' points to '{}', which is not a file or symbolic link in the archive; \
                 extraction refused",
                one_line(&item.path),
                one_line(target)
            );
        }
    }
    Ok(())
}

/// The body of [`Job::check_layout`], over any list of units, so a listing
/// that never opened an archive is checked the same way.
pub(crate) fn check_layout(units: &[Unit]) -> Result<CaseClashes> {
    let key = |p: &Path| crate::fsutil::fold_name(&p.to_string_lossy());
    let items = || units.iter().flat_map(|u| &u.items);
    if let Some((item, suffix)) = items().find_map(|i| writing_suffix(&i.path).map(|s| (i, s))) {
        bail!(
            "'{}' uses a name ending in {suffix}, which HatchZip gives a file while it \
             writes it, so extraction is refused. Extract this archive with another program. \
             Nothing was modified",
            one_line(&item.path)
        );
    }
    // HatchZip keeps an extraction's progress in files named after the
    // archive, and resumes from whatever it finds there. An archive that
    // brought its own would have them trusted for an archive next to
    // them, the person's or one it also holds.
    if let Some((item, suffix)) = items().find_map(|i| {
        i.path.iter().find_map(|c| {
            let name = c.to_string_lossy().to_lowercase();
            PROGRESS_SUFFIXES
                .into_iter()
                .find(|s| name.ends_with(*s))
                .map(|s| (i, s))
        })
    }) {
        bail!(
            "'{}' uses a name ending in {suffix}, which HatchZip gives the progress files of \
             an extraction, so extraction is refused. Extract this archive with another \
             program. Nothing was modified",
            one_line(&item.path)
        );
    }
    // An entry whose path is longer than this system allows can't be
    // created in any folder, and every run that includes it refuses it for
    // that (session::check_path_lengths), so its folders and its name are
    // left out of what follows. Walking every folder above it costs time in
    // the square of its depth, which a small archive could make minutes,
    // and an archive whose run leaves the entry out, with --only or
    // --exclude, still opens as before.
    let creatable = |i: &&Item| platform::path_len(&i.path) <= platform::MAX_PATH_LEN;
    // Every folder the extraction creates, with the first entry inside
    // that needs it, or `None` if it has an entry of its own.
    let mut folders: HashMap<&Path, Option<&Path>> = HashMap::new();
    for item in items().filter(creatable) {
        if item.kind == Kind::Dir {
            folders.insert(&item.path, None);
        }
        for parent in item.path.ancestors().skip(1) {
            if parent.as_os_str().is_empty() {
                break;
            }
            folders.entry(parent).or_insert(Some(&item.path));
        }
    }
    let linkable: HashSet<&Path> = items()
        .filter(|i| matches!(i.kind, Kind::File | Kind::Symlink))
        .map(|i| i.path.as_path())
        .collect();
    for item in items() {
        let what = match &item.kind {
            Kind::Dir => continue,
            Kind::File => "a file",
            Kind::Symlink => "a symbolic link",
            Kind::HardLink(_) => "a hard link",
            Kind::FileCopy(_) => "a file copy",
        };
        match folders.get(item.path.as_path()) {
            Some(None) => bail!(
                "'{}' is both {what} and a folder in the archive; extraction refused",
                one_line(&item.path)
            ),
            Some(Some(inside)) => bail!(
                "'{}' is {what}, but '{}' requires a folder at that location; extraction \
                 refused",
                one_line(&item.path),
                one_line(inside)
            ),
            None => {}
        }
        if let Kind::HardLink(target) | Kind::FileCopy(target) = &item.kind
            && !linkable.contains(target.as_path())
        {
            bail!(
                "hard link '{}' points to '{}', which is not a file or symbolic link in the archive; \
                 extraction refused",
                one_line(&item.path),
                one_line(target)
            );
        }
    }
    let mut names: Vec<(String, &Path, bool)> = items()
        .filter(creatable)
        .filter(|i| i.kind != Kind::Dir)
        .map(|i| (key(&i.path), i.path.as_path(), true))
        .chain(folders.keys().map(|f| (key(f), *f, false)))
        .collect();
    names.sort_unstable();
    let mut clashes = CaseClashes::of(&names);
    clashes.add_short_names(&names);
    Ok(clashes)
}

/// The replay behind [`Job::space_needed`], one unit at a time, as the run
/// extracts them when space is short ([`batch_room`]), over `units` highest
/// offset first, in an archive that ends at `top`. `streamed` gives `(rise, net)` for a unit that frees its own bytes
/// while it is extracted, from its index and span; every other unit holds
/// all of its files until it commits. Files are counted as the output's
/// disk allocates them, in `block`s ([`on_disk`]), and every folder a unit
/// is the first to need takes a block from the moment the unit starts.
pub(crate) fn replay(
    units: &[Unit],
    top: u64,
    fresh: bool,
    reclaims: bool,
    alloc: Alloc,
    streamed: impl Fn(usize, i128) -> Option<(i128, i128)>,
) -> (u64, i128) {
    let block_i = i128::from(alloc.block);
    // A fresh run also creates the output folder. The run's own files are
    // the same size throughout, so the plan adds them ([`side_files`]).
    let mut extra: i128 = if fresh { block_i } else { 0 };
    let mut peak = extra;
    let folders = new_folders(units);
    for (i, u) in units.iter().enumerate() {
        let end = if i == 0 { top } else { units[i - 1].start };
        // Freed once the unit commits: everything from its start up to
        // whatever came after it.
        let span = (end - u.start) as i128;
        extra += i128::from(folders[i]) * block_i;
        if let Some((rise, net)) = streamed(i, span) {
            peak = peak.max(extra + rise);
            extra += net;
            continue;
        }
        let on_disk = on_disk(u, alloc) as i128;
        peak = peak.max(extra + on_disk);
        extra += on_disk;
        if reclaims {
            extra -= span;
        }
    }
    if reclaims {
        // Whatever precedes the first unit is deleted at the very end.
        let stub = units.last().map_or(top, |u| u.start);
        extra -= stub as i128;
    }
    (peak.max(0) as u64, extra)
}

/// What freeing an archive's bytes costs around a punched range: `margin` is
/// the most the filesystem may keep allocated at each end, which the space
/// estimate reserves; `overlap` is how far before the last punch ended the
/// next one starts, to free the block it kept. They differ by orders of
/// magnitude on btrfs, where an extent is 128 MiB but a block is 4 KiB.
#[derive(Clone, Copy, Debug)]
pub struct Punch {
    pub margin: u64,
    pub overlap: u64,
}

pub enum InPlaceLimit {
    Volumes,
    HardLink,
    AmbiguousZipIndex,
    Format(&'static str),
    Held,
}

impl Job {
    /// `password` is only needed for encrypted archives. A missing one shows
    /// up as [`archive::PasswordNeeded`], from here or from
    /// [`Job::check_password`]. What opening reads is counted in `reads`.
    pub fn open(
        path: &Path,
        writable: bool,
        password: Option<&str>,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        Self::open_names(path, writable, password, None, reads)
    }

    /// [`Job::open`], reading the names a ZIP does not mark as UTF-8 as
    /// `names`, or as what they are detected to be when `None`.
    pub fn open_names(
        path: &Path,
        writable: bool,
        password: Option<&str>,
        names: Option<NameEncoding>,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        Self::open_with(path, writable, password, names, false, reads)
    }

    /// [`Job::open_names`], optionally replacing trailing spaces and dots in
    /// each path component with `_`.
    pub fn open_with(
        path: &Path,
        writable: bool,
        password: Option<&str>,
        names: Option<NameEncoding>,
        rename_trailing: bool,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        let storage = Storage::open(path, writable)?;
        let mut job = Self::open_storage(
            storage,
            password,
            NameMode::from_explicit(names),
            reads,
            rename_trailing,
            None,
        )?;
        job.case_clashes = Box::new(job.check_layout()?);
        Ok(job)
    }

    /// [`Job::open_names`] for an archive of one file the caller already
    /// opened, called `name` (see [`Storage::open_held`]).
    pub fn open_held(
        file: &fs::File,
        name: &Path,
        writable: bool,
        password: Option<&str>,
        names: Option<NameEncoding>,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        let storage = Storage::open_held(file, name, writable)?;
        let mut job = Self::open_storage(
            storage,
            password,
            NameMode::from_explicit(names),
            reads,
            false,
            None,
        )?;
        job.case_clashes = Box::new(job.check_layout()?);
        Ok(job)
    }

    /// [`Job::open`] without [`Job::check_layout`]. Restore checks what it
    /// rebuilt with this: an archive an older release started on may hold
    /// entries that collide, and giving it back is still the right thing to
    /// do. A later extraction of it is refused as usual. Its entries get the
    /// names in `renamed`, which the extraction they are left from chose
    /// from the whole archive.
    pub(crate) fn open_as_is(
        path: &Path,
        writable: bool,
        password: Option<&str>,
        names: NameMode,
        reads: Arc<Reads>,
        renamed: &Renames,
    ) -> Result<Self> {
        let storage = Storage::open(path, writable)?;
        Self::open_storage(
            storage,
            password,
            names,
            reads,
            false,
            Some(renamed.clone()),
        )
    }

    /// [`Job::open_held`] for a split set handed over open: see
    /// [`Storage::open_held_parts`].
    pub fn open_held_set(
        first: &fs::File,
        names: &[PathBuf],
        later: Vec<fs::File>,
        writable: bool,
        password: Option<&str>,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        if later.is_empty() {
            return Self::open_held(first, &names[0], writable, password, None, reads);
        }
        let storage = Storage::open_held_parts(first, names, later, writable)?;
        // A set that ends early reads as a damaged archive; the likely
        // cause is a part that is not there.
        let after = storage.volume_after_last();
        let mut job = Self::open_storage(storage, password, NameMode::Auto, reads, false, None)
            .map_err(|e| match after.as_deref().and_then(Path::file_name) {
                Some(next)
                    if !e.is::<archive::PasswordNeeded>()
                        && !e.is::<archive::WrongPassword>()
                        && !e.is::<archive::StrayVolume>() =>
                {
                    e.context(format!(
                        "{} was not found next to the first part. If the archive has more \
                         parts, put them in one folder. Nothing was modified",
                        next.to_string_lossy()
                    ))
                }
                _ => e,
            })?;
        job.case_clashes = Box::new(job.check_layout()?);
        Ok(job)
    }

    /// [`Self::open_as_is`] for an archive handed over open, read only.
    pub(crate) fn open_held_as_is(
        file: &fs::File,
        name: &Path,
        password: Option<&str>,
        names: NameMode,
        renamed: &Renames,
    ) -> Result<Self> {
        let storage = Storage::open_held(file, name, false)?;
        Self::open_storage(
            storage,
            password,
            names,
            Arc::default(),
            false,
            Some(renamed.clone()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_selected_volumes(
        primary: &Path,
        selected: &[PathBuf],
        writable: bool,
        keep: bool,
        password: Option<&str>,
        names: Option<NameEncoding>,
        rename_trailing: bool,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        let mut storage = Storage::open_selected_volumes(primary, selected, writable)?;
        if !keep {
            let identified = storage.identify_volumes();
            if writable {
                identified?;
            }
        }
        if keep || !writable {
            storage.protect();
        }
        // A set that ends early reads as a damaged archive; the likely cause
        // is a later part that is somewhere else. A set that runs on past its
        // end is whole already, and that advice would be wrong.
        let after = storage.volume_after_last();
        let opened = Self::open_storage(
            storage,
            password,
            NameMode::from_explicit(names),
            reads,
            rename_trailing,
            None,
        );
        let mut job = opened.map_err(|e| match after {
            Some(next) if archive::reads_cut_short(&e) => {
                e.context(archive::PartsEndEarly { next })
            }
            _ => e,
        })?;
        job.case_clashes = Box::new(job.check_layout()?);
        Ok(job)
    }

    /// The volumes left of a selected set once restore has rebuilt it, plus
    /// `new_last`, the `.zip` restore wrote for a split ZIP whose own one
    /// the extraction deleted.
    pub(crate) fn reopen_volume_prefix(
        &self,
        committed: u64,
        new_last: Option<&Path>,
        password: Option<&str>,
        names: NameMode,
    ) -> Result<Self> {
        let paths = self
            .storage
            .parts()
            .iter()
            .take_while(|part| part.start < committed)
            .map(|part| part.path.clone())
            .chain(new_last.map(Path::to_path_buf))
            .collect();
        let storage = Storage::open_paths(paths, false)?.with_volume_selection();
        let renamed = Some(self.renamed.clone());
        Self::open_storage(storage, password, names, Default::default(), false, renamed)
    }

    fn open_storage(
        mut storage: Storage,
        password: Option<&str>,
        names: NameMode,
        reads: Arc<Reads>,
        rename_trailing: bool,
        renamed: Option<Renames>,
    ) -> Result<Self> {
        storage.count_reads(reads);
        storage.check_download()?;
        let storage = Arc::new(storage);
        let rule = match &renamed {
            Some(r) => crate::renames::RenameRule::Recorded {
                renames: r,
                trailing: rename_trailing,
            },
            None if rename_trailing => crate::renames::RenameRule::Trailing,
            None => crate::renames::RenameRule::Default,
        };
        let opened = archive::open_with_names(&storage, None, password, names, rule)?;
        let top = storage.original_len();
        // The tail is read into memory when the extraction begins and stays
        // there until it ends. An index is nowhere near this big. A run
        // that already began is refused at its journal, which checks the
        // saved tail against the same bound before reading it.
        check_tail(top, opened.tail_start)?;
        Self::build_named(storage, opened, top, rename_trailing, renamed)
    }

    /// Reopens an archive a previous run already started on. A read-only
    /// open leaves a pending truncation for the next writable one. The
    /// password is never stored, so an encrypted archive needs it again.
    pub fn resume(
        journal: &Journal,
        tail: Arc<Tail>,
        writable: bool,
        password: Option<&str>,
        reads: Arc<Reads>,
    ) -> Result<Self> {
        Self::reopen_journaled(journal, tail, writable, password, reads, false)
    }

    /// A kept archive was never cut, so it still holds the units its
    /// extraction committed. Opens it read only with those as well, for a
    /// restore to compare a file the run committed with its entry before
    /// it writes over that file.
    pub(crate) fn reopen_kept_whole(
        journal: &Journal,
        tail: Arc<Tail>,
        password: Option<&str>,
    ) -> Result<Self> {
        if !journal.keep {
            bail!("only a kept archive still holds the entries its extraction committed");
        }
        Self::reopen_journaled(journal, tail, false, password, Default::default(), true)
    }

    fn reopen_journaled(
        journal: &Journal,
        tail: Arc<Tail>,
        writable: bool,
        password: Option<&str>,
        reads: Arc<Reads>,
        whole: bool,
    ) -> Result<Self> {
        if journal.selected_volumes() && journal.keep {
            let samples = journal.kept_volume_samples()?;
            for (i, (path, expected_len)) in journal.active_parts().iter().enumerate() {
                match fs::metadata(path) {
                    Ok(metadata) if metadata.is_file() && metadata.len() == *expected_len => {}
                    Ok(_) => bail!(
                        "{} has changed. Put the original volume back to continue. Nothing was modified",
                        path.display()
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if i > 0 {
                            return Err(crate::archive::MovedVolume {
                                expected: path.clone(),
                            }
                            .into());
                        }
                        bail!(
                            "{} is missing. Reconnect its drive or return the volume to that location to continue. Nothing was modified",
                            path.display()
                        );
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("reading {}", path.display()));
                    }
                }
                let sample = fs::File::open(path)
                    .and_then(|file| {
                        crate::archive::bound_volume::kept_sample(&file, *expected_len)
                    })
                    .with_context(|| format!("checking the kept volume {}", path.display()))?;
                if sample != samples[i] {
                    bail!(
                        "{} is no longer the original volume. Put the original volume back to continue. Nothing was modified",
                        path.display()
                    );
                }
            }
        }
        let mut storage = journal.reopen_storage(writable)?;
        if journal.selected_volumes() {
            storage = storage.with_volume_selection();
        }
        if let Some(ids) = journal.volume_bindings()? {
            storage = storage.with_volume_bindings(ids);
            storage.check_volume_prefix(journal.committed_len)?;
        }
        storage.count_reads(reads);
        storage.check_download()?;
        let storage = Arc::new(storage);
        let current = storage.current_len_from(journal.volumes_spent())?;
        if journal.keep {
            // Never truncated, so `committed_len` only marks progress and
            // the whole archive must still be there.
            storage.protect();
            if current != storage.original_len() {
                bail!(
                    "{} has changed since the extraction started. Put the original archive back \
                     to resume, or run restore to discard the progress",
                    storage.primary().display()
                );
            }
        }
        if current < journal.committed_len {
            bail!(
                "{} is shorter than HatchZip left it and will not be modified",
                storage.primary().display()
            );
        }
        // A whole kept archive is read from its start, past any point.
        let point = journal.resume.as_ref().filter(|_| !whole);
        // Names are read as the run that began recorded, whatever detection
        // would say now: the paths of the entries left, and of files a batch
        // wrote but never committed, must be the ones it used. A journal
        // without a record read them as CP437, which every build before
        // detection did.
        let names = journal.name_mode();
        let renamed = Renames::recorded(&journal.renamed)?;
        let rule = crate::renames::RenameRule::Recorded {
            renames: &renamed,
            trailing: journal.rename_trailing,
        };
        let opened = if journal.selected_volumes() && journal.keep {
            // Every original volume is present when a kept set resumes.
            archive::open_with_names(&storage, None, password, names, rule)?
        } else {
            archive::open_with_names(
                &storage,
                Some((&journal.format, tail, point)),
                password,
                names,
                rule,
            )?
        };
        // Before the first checkpoint a different archive can still fit the
        // journal. Both resume and restore must refuse it before cutting
        // anything or removing files from the interrupted batch.
        if !journal.keep
            && let Some(why) = opened.format.refuses_in_place()
        {
            return Err(archive::Damaged(anyhow!(
                "{why}. Put the original archive back and run the same command again"
            ))
            .into());
        }
        let top = if whole {
            u64::MAX
        } else {
            journal.committed_len
        };
        let mut job =
            Self::build_named(storage, opened, top, journal.rename_trailing, Some(renamed))?;
        if let Some(initial) = &journal.rar_initial {
            let mut current = job.solid_rar_volumes().cloned();
            // Older initial journals have no content digests and still
            // require the original file numbers.
            if let Some(now) = &mut current
                && initial.0.iter().all(|v| !v.remaining_sha256.is_empty())
            {
                now.bind_initial(&job.storage)?;
                for (found, was) in now.0.iter_mut().zip(&initial.0).skip(1) {
                    // Compare everything except the copy's new identity.
                    // The job itself keeps the new numbers for the next save.
                    found.id = was.id;
                    found.device = was.device;
                }
            }
            for (v, was) in initial.0.iter().enumerate() {
                if current.as_ref().and_then(|c| c.0.get(v)) != Some(was) {
                    return Err(archive::Damaged(anyhow!(
                        "{} is not the volume this extraction began with. Nothing was modified. Put the original volume back and run the same command again",
                        job.storage.parts()[v].path.display()
                    )).into());
                }
            }
        }
        if let Some(only) = &journal.only {
            // The selection never streams, so it never leaves a point.
            if journal.resume.is_some() {
                bail!(
                    "the journal of {} records a partially extracted file in an extraction of \
                     selected entries, which never has one. The archive will not be modified",
                    job.storage.primary().display()
                );
            }
            job.restrict(only.clone());
        }
        job.started = journal.replace.as_ref().is_none_or(|r| r.moved);
        job.shared = journal.shared;
        job.merging = journal.replace.as_ref().is_some_and(|r| r.merge);
        job.owned.clone_from(&journal.owned);
        job.staging.clone_from(&journal.staging);
        job.skipped = journal.skip_damaged;
        job.journal_len = serde_json::to_vec(journal).ok().map(|b| {
            let len = journal
                .replace
                .iter()
                .flat_map(|r| &r.keep)
                .filter(|p| !journal.skip_outputs.contains_key(*p))
                .fold(b.len() as u64, |len, path| {
                    len.saturating_add(json_len(path))
                        .saturating_add(SKIP_OUTPUT_BOUND)
                });
            journal
                .links
                .iter()
                .filter(|l| l.kind != LinkKind::Symbolic)
                .fold(len, |len, link| {
                    len.saturating_add(json_len(&link.target))
                        .saturating_add(IDENTITY_BOUND)
                })
        });
        job.pending_links = journal.links.iter().map(|l| l.path.clone()).collect();
        job.case_clashes.recorded.clone_from(&journal.case_folders);
        job.case_clashes.recorded_beyond_ascii = journal.case_beyond_ascii;
        if let Some(r) = journal.resume.as_ref().filter(|_| !whole) {
            // Only the highest uncommitted unit is ever streamed, so a point
            // for any other one means the journal and archive disagree.
            if job.units.first().map(|u| u.start) != Some(r.unit) {
                bail!(
                    "the journal of {} records a partially extracted file that is not the next one \
                     in the archive. The archive will not be modified",
                    job.storage.primary().display()
                );
            }
            job.resume = Some(r.clone());
            // A 7z block half streamed is continued only as a stream, and
            // making it one follows its chunks from the point to the
            // block's end. Refused here, before the archive is cut below.
            if r.stream
                .as_ref()
                .is_some_and(|s| s.kind == archive::targz::CodecKind::SevenZ)
                && job.solid_of(0).is_none()
            {
                bail!(
                    "the journal of {} records part of a 7z block as extracted, but the block \
                     cannot be continued from where it stopped. The archive will not be modified",
                    job.storage.primary().display()
                );
            }
        }
        // The last run committed a batch but stopped before truncating. Cut
        // only once everything above agrees with the journal: one that does
        // not belong to this archive must leave it as it was.
        if writable
            && !journal.keep
            && (current > journal.committed_len || job.storage.volume_bindings().is_some())
        {
            job.storage.set_len(journal.committed_len)?;
        }
        Ok(job)
    }

    #[cfg(test)]
    fn build(storage: Arc<Storage>, opened: archive::Opened, top: u64) -> Result<Self> {
        Self::build_named(storage, opened, top, false, None)
    }

    /// [`Self::build`] with the names a journal recorded, if any, instead
    /// of choosing them from the whole archive, which a resume may no
    /// longer have.
    fn build_named(
        storage: Arc<Storage>,
        opened: archive::Opened,
        top: u64,
        rename_trailing: bool,
        recorded: Option<Renames>,
    ) -> Result<Self> {
        let mark = Arc::new(Mark::of(&storage));
        let mut units = opened.units;
        // Check hard links against original archive names before renames are
        // applied so a link targeting a renamed name that the archive never
        // held is refused rather than silently matching the renamed entry.
        let dangling_hard_link = if recorded.is_none() {
            check_hard_links(&units).err().map(|e| format!("{e:#}"))
        } else {
            None
        };
        let (renamed, rename_case_pairs) = match recorded {
            Some(recorded) => (recorded, Vec::new()),
            None => {
                let planned = Renames::plan_for(&units, rename_trailing)
                    .map_err(|e| archive::NameRefused::noting(e, opened.format.name_encoding()))?;
                (planned.renames, planned.case_pairs)
            }
        };
        renamed.apply(&mut units);
        check_units(
            &mut units,
            storage.original_len(),
            opened.tail_start,
            top,
            rename_trailing,
        )
        .map_err(|e| archive::NameRefused::noting(e, opened.format.name_encoding()))?;
        let batch_gaps = storage.reads().gaps.load(Ordering::Relaxed);
        Ok(Self {
            storage,
            format_name: opened.name,
            format: opened.format,
            units,
            tail_start: opened.tail_start,
            top,
            punch: OnceLock::new(),
            journal_bound: OnceLock::new(),
            journal_len: None,
            skip_planned: false,
            punch_probe: None,
            resume: None,
            started: false,
            case_clashes: Box::default(),
            only: None,
            shared: false,
            merging: false,
            owned: Default::default(),
            staging: Default::default(),
            skip: false,
            skipped: false,
            found: Mutex::default(),
            pending_links: Vec::new(),
            unflushed: Unflushed::default(),
            writers: Writers::Auto,
            activity: ActivityMonitor::default(),
            renamed,
            rename_trailing,
            rename_case_pairs,
            dangling_hard_link,
            mark,
            batch_gaps,
        })
    }

    /// How many threads write the large files of a unit that one decoder
    /// hands over in order; see [`crate::writers`].
    pub fn set_writers(&mut self, writers: Writers) {
        self.writers = writers;
    }

    /// Share the run's current operation with a front end that samples it.
    pub fn monitor(&mut self, activity: ActivityMonitor) {
        activity.set(Activity::Preparing);
        self.activity = activity;
    }

    /// Gives no extracted file the archive's download mark. `convert` gives
    /// it to the ZIP it makes instead: `pack --remove-sources` refuses files
    /// with a stream it would not keep.
    pub fn without_download_mark(&mut self) {
        self.mark = Arc::new(Mark::default());
    }

    /// Makes this an extraction into a folder its person goes on using.
    pub(crate) fn share(&mut self) {
        self.shared = true;
    }

    pub(crate) fn shared(&self) -> bool {
        self.shared
    }

    /// Why no run may save this archive's damaged entries and go on, if
    /// none may. Then damage stops it, as it does without being asked.
    pub fn skip_refusal(&self) -> Option<&'static str> {
        if self.is_stream() {
            Some(
                "a compressed tar is one stream that is checked whole before anything is \
                 extracted, so damage in it stops the extraction while the archive is still \
                 untouched, and there is never a damaged entry to save",
            )
        } else if let Some(why) = self.format.skip_refusal() {
            Some(why)
        } else if self.encrypted() && self.format.password_check() != PasswordCheck::Headers {
            // Where the headers prove the password for every encrypted
            // entry, as RAR 5 does, data that fails with it is damage.
            Some(
                "the archive is encrypted, and in an encrypted entry a wrong password cannot be \
                 told from damage",
            )
        } else {
            None
        }
    }

    /// Refuses what would keep a damaged entry from being saved under its
    /// name plus [`DAMAGED_SUFFIX`]: another entry of that name, or anything
    /// at it in `out`. With both ruled out before a run is allowed to save
    /// one, the name is always free, nothing is ever replaced, and a file
    /// found there later is the extraction's own.
    pub(crate) fn check_damaged_names(&self, out: &Path) -> Result<()> {
        let key = |p: &Path| fsutil::fold_name(&p.to_string_lossy());
        let items = || self.units.iter().flat_map(|u| &u.items);
        let mut taken = HashSet::new();
        for path in items()
            .map(|i| i.path.as_path())
            .chain(self.pending_links.iter().map(PathBuf::as_path))
        {
            for p in path.ancestors() {
                if p.as_os_str().is_empty() || !taken.insert(key(p)) {
                    break;
                }
            }
        }
        let look = out.exists();
        // The list such a run leaves in the output folder must not be taken
        // for an entry, or an entry for the list. A file of that name that
        // is already in the output folder is no obstacle: the list then
        // gets a name with a number (see [`write_damaged_list`]).
        if taken.contains(&key(Path::new(DAMAGED_LIST))) {
            bail!(
                "the archive holds '{DAMAGED_LIST}', which is the name of the list an extraction \
                 that goes past damaged entries leaves in the output folder, so damaged entries \
                 cannot be saved in this extraction. Nothing was modified"
            );
        }
        for item in items().filter(|i| i.kind == Kind::File) {
            let saved = damaged_path(&item.path);
            if taken.contains(&key(&saved)) {
                bail!(
                    "the archive holds '{}' as well as '{}', which is the name the second would \
                     be saved under if it were damaged, so damaged entries cannot be saved in \
                     this extraction. Nothing was modified",
                    one_line(&saved),
                    one_line(&item.path)
                );
            }
            if look && fs::symlink_metadata(out.join(&saved)).is_ok() {
                bail!(
                    "{} already exists, and '{}' would be saved under that name if it were \
                     damaged. HatchZip does not replace a file it did not create. Move it or \
                     choose another destination. Nothing was modified",
                    one_line(out.join(&saved)),
                    one_line(&item.path)
                );
            }
        }
        Ok(())
    }

    /// Says, before the plan is made, that this run will be allowed to save
    /// damaged entries and go on ([`crate::session::skip_damaged`]), so that
    /// the plan counts the journal with room for them. A front end that
    /// allows it only after planning plans a journal without that room,
    /// and the run keeps to the plan.
    pub fn plan_skipping_damaged(&mut self) {
        self.skip_planned = true;
    }

    /// Include creation records in the space check before starting a merge.
    pub fn plan_merge(&mut self) {
        self.merging = true;
        self.journal_bound.take();
    }

    /// Lets this run save damaged entries and go on. Only
    /// [`crate::session::skip_damaged`] calls it, once the journal says so.
    pub(crate) fn allow_skip(&mut self) {
        self.skip = true;
        self.skipped = true;
    }

    /// Whether this run saves damaged entries and goes on.
    pub fn skips_damaged(&self) -> bool {
        self.skip
    }

    /// The damaged entries found since the last commit, in a fixed order.
    fn take_found(&self) -> Vec<DamagedEntry> {
        let mut found = std::mem::take(&mut *self.found.lock().unwrap_or_else(|e| e.into_inner()));
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    /// Notes a file finished at `at` without a flush, for the next commit or
    /// resume point to flush.
    pub(crate) fn defer_flush(&self, item: &Item, at: &Path) {
        defer_flush(&self.unflushed, item, at);
    }

    /// The list [`Job::defer_flush`] adds to, for threads that do not hold
    /// the job.
    pub(crate) fn unflushed(&self) -> Unflushed {
        Arc::clone(&self.unflushed)
    }

    /// The archive's download mark, for the writer threads.
    pub(crate) fn mark(&self) -> Arc<Mark> {
        Arc::clone(&self.mark)
    }

    /// Flushes every file noted by [`Job::defer_flush`], before anything
    /// claims them. The archive is about to lose its copy of each, so one
    /// that is gone or cannot be opened stops the run, as the read back
    /// would, and the files stay noted. `restorable` says whether the advice
    /// may offer `hatchzip restore`.
    fn flush_finished(&self, out: &Path, restorable: bool) -> Result<()> {
        remove_before_flush(out);
        crash_point("before-flush");
        let mut unflushed = self.unflushed.lock().unwrap_or_else(|e| e.into_inner());
        let paths: Vec<PathBuf> = unflushed.iter().map(|u| u.at.clone()).collect();
        // The test suite kills a run with half of them flushed.
        let half = if cfg!(debug_assertions) {
            paths.len() / 2
        } else {
            paths.len()
        };
        let flushed = platform::flush_files(&paths[..half], out).and_then(|()| {
            crash_point("mid-flush");
            platform::flush_files(&paths[half..], out).map_err(|(i, e)| (half + i, e))
        });
        if let Err((i, e)) = flushed {
            let u = &unflushed[i];
            let file = OnDisk {
                name: &u.name,
                at: &u.at,
                from: 0,
                len: u.len,
                part: false,
                restorable,
            };
            // A file that is gone or changed says more than the flush did.
            file.check()?;
            return Err(file.unflushed(e));
        }
        unflushed.clear();
        Ok(())
    }

    /// `reread_from` is where the second decoding of the entry began: see
    /// [`DamagedEntry::reread_from`].
    fn note_damaged(&self, item: &Item, saved: u64, why: Damage, reread_from: u64) {
        self.found
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(DamagedEntry {
                path: item.path.clone(),
                size: item.size,
                saved,
                why,
                reread_from,
                parts: self
                    .damaged_parts_of(&item.path)
                    .map(|p| p.names)
                    .unwrap_or_default(),
            });
    }

    /// Whether any unit left to do holds more than one entry with data, as
    /// a solid 7z block does. There a run that goes past damage can lose
    /// entries with nothing saved of them: see
    /// [`crate::session::skip_damaged`].
    pub fn has_solid_units(&self) -> bool {
        self.units.iter().any(|u| {
            let whole = self.decodable(u);
            whole.items.iter().filter(|i| i.size > 0).count() > 1
        })
    }

    /// Takes back what a sink saved of `unit`'s damaged entry, for a failure
    /// that turned out not to be damage. The batch then fails like any
    /// other, and nothing of it is committed.
    fn forget_damaged(&self, unit: &Unit, out: &Path) {
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        found.retain(|d| {
            let ours = unit.items.iter().any(|i| i.path == d.path);
            if ours && d.saved > 0 {
                let _ = fs::remove_file(damaged_path(&out.join(&d.path)));
            }
            !ours
        });
    }

    /// [`Reads::gaps`] so far: see [`Watch::trusted`].
    fn gaps(&self) -> u64 {
        self.storage.reads().gaps.load(Ordering::Relaxed)
    }

    fn mark_gaps(&mut self) {
        self.batch_gaps = self.gaps();
    }

    fn check_gaps(&self) -> Result<()> {
        if self.gaps() != self.batch_gaps {
            bail!(
                "part of the archive could not be read (was a volume moved or unplugged?). \
                 Put it back and extract it again. The archive was not cut any further"
            );
        }
        Ok(())
    }

    /// Limits a fresh job to the entries at `given` and everything inside
    /// the folders among them. Every path must name something in the
    /// archive. A hard link brings its target along, since the link is made
    /// from the extracted target and would otherwise point at whatever is at
    /// that path in the output folder, or at nothing. Symbolic links are
    /// extracted as they are, whether their targets are selected or not: a
    /// link is only text and never reaches outside what it names.
    ///
    /// Nothing is touched here. Such a job may only be extracted while the
    /// archive is kept, which [`crate::session::begin`] enforces.
    pub fn select(&mut self, given: &[PathBuf]) -> Result<()> {
        if self.only.is_some() {
            bail!("the entries to extract were already chosen");
        }
        if given.is_empty() {
            bail!("no entries were selected. Nothing was modified");
        }
        let mut paths: Vec<PathBuf> = Vec::new();
        for g in given {
            let p = selection_path(g)?;
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        let items = || self.units.iter().flat_map(|u| &u.items);
        for p in &paths {
            if !items().any(|i| i.path.starts_with(p)) {
                bail!(
                    "'{}' is not in the archive. Run `hatchzip list` on it to see its paths, and \
                     give one as listed. Nothing was modified",
                    p.display()
                );
            }
        }
        let targets: Vec<PathBuf> = items()
            .filter(|i| picks(&paths, &i.path))
            .filter_map(|i| match &i.kind {
                Kind::HardLink(t) | Kind::FileCopy(t) if !picks(&paths, t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        for t in targets {
            if !paths.contains(&t) {
                paths.push(t);
            }
        }
        self.restrict(paths);
        Ok(())
    }

    /// Drops every unit with nothing in `paths`, and every item outside it
    /// from the units left, keeping the whole of a unit that loses some.
    fn restrict(&mut self, paths: Vec<PathBuf>) {
        let starts = self.units.iter().map(|u| u.start).collect();
        let mut whole = HashMap::new();
        self.units.retain_mut(|u| {
            let picked = u.items.iter().filter(|i| picks(&paths, &i.path)).count();
            if picked == 0 {
                return false;
            }
            if picked < u.items.len() {
                whole.insert(u.start, u.clone());
                u.items.retain(|i| picks(&paths, &i.path));
            }
            true
        });
        self.only = Some(Only {
            paths,
            whole,
            starts,
        });
    }

    /// The entries this job is limited to, if it is: what the journal
    /// records.
    pub fn selection(&self) -> Option<&[PathBuf]> {
        self.only.as_ref().map(|o| o.paths.as_slice())
    }

    /// Every renamed entry or folder in this job, as the archive names it and
    /// where it goes. When only some entries are selected, only renames
    /// affecting the selected paths (themselves, entries inside them, or
    /// their ancestor folders) are included.
    pub fn renamed_changes(&self) -> impl Iterator<Item = (&Path, PathBuf)> {
        let only = self.selection();
        self.renamed.changes().filter(move |(_, to)| {
            only.is_none_or(|paths| {
                paths
                    .iter()
                    .any(|sel| to.starts_with(sel) || sel.starts_with(to))
            })
        })
    }

    /// `unit` as the decoder needs it: whole, with the entries left out of
    /// the selection, which a sink then skips.
    fn decodable<'a>(&'a self, unit: &'a Unit) -> &'a Unit {
        self.only
            .as_ref()
            .and_then(|o| o.whole.get(&unit.start))
            .unwrap_or(unit)
    }

    /// Refuses entries that differ only in case, unless the folder where
    /// their names meet is known to keep them apart. Anywhere else they
    /// would be one file, and would race inside a parallel batch.
    pub(crate) fn check_case(&self, out: &Path) -> Result<()> {
        self.case_clashes.check(out)
    }

    /// [`Job::check_case`], and [`CaseClashes::check_short_names`] too, which
    /// may make a file next to the output for a moment to ask.
    pub(crate) fn check_names(&self, out: &Path) -> Result<()> {
        self.check_case(out)?;
        self.case_clashes.check_short_names(out)
    }

    /// What a run has to record: see [`Journal::case_folders`].
    pub(crate) fn case_folders(&self) -> Vec<PathBuf> {
        self.case_clashes.met_in.keys().cloned().collect()
    }

    pub(crate) fn case_beyond_ascii(&self) -> bool {
        self.case_clashes.beyond_ascii.is_some()
    }

    /// Refuses entries that can't all be created where the archive puts
    /// them: a file or link at a path where another entry needs a folder,
    /// which includes any entry inside a link, and a hard link to anything
    /// but a file or symbolic link in the archive. Links are only made at the very end, once
    /// the archive is gone, so without this such an archive fails after it
    /// has been consumed. Paths that differ only in case depend on the
    /// destination, so they are returned for [`Job::check_case`]. Names
    /// ending in [`PART_SUFFIX`] or a [`PROGRESS_SUFFIXES`] one are compared
    /// ignoring case everywhere.
    ///
    /// Only a fresh archive is checked: a resumed run no longer lists the
    /// entries it has extracted, and one an older release started on has to
    /// stay resumable and restorable.
    fn check_layout(&self) -> Result<CaseClashes> {
        let mut clashes = check_layout(&self.units)
            .map_err(|e| archive::NameRefused(e, self.format.name_encoding()))?;
        if let Some(msg) = &self.dangling_hard_link {
            return Err(archive::NameRefused(anyhow!("{msg}"), self.format.name_encoding()).into());
        }
        for (a, b) in &self.rename_case_pairs {
            clashes.add_pair(a, b);
        }
        Ok(clashes)
    }

    /// `Some(punch)` if holes punched in the archive give its space back.
    /// `None` on filesystems that can only truncate, such as FAT32 and
    /// exFAT, which keep today's whole-unit behavior.
    pub fn punch_support(&self) -> Option<Punch> {
        *self.punch.get_or_init(|| {
            if test_knob("HATCHZIP_NO_PUNCH").is_some() {
                return None;
            }
            // An archive handed over open has a name, not a folder: the
            // probe goes in the output folder, on the archive's file system
            // or nowhere. One elsewhere frees no space by punching anyway.
            let dir = if self.storage.is_held() {
                let dir = self.punch_probe.as_deref()?;
                if !self.storage.on_filesystem_of(dir) {
                    return None;
                }
                fsutil::existing_ancestor(dir)
            } else {
                match self.storage.primary().parent() {
                    Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                    _ => PathBuf::from("."),
                }
            };
            let dir = dir.as_path();
            fsutil::can_punch(dir).then(|| Punch {
                margin: platform::punch_margin(dir),
                overlap: platform::punch_overlap(dir),
            })
        })
    }

    /// Where [`Self::punch_support`] tries punching for an archive handed
    /// over open: `out`, the folder it extracts to. Before anything asks.
    pub(crate) fn punch_beside(&mut self, out: &Path) {
        self.punch_probe = Some(out.to_path_buf());
    }

    pub fn encrypted(&self) -> bool {
        self.units.iter().any(|u| u.encrypted)
    }

    /// The archive is one compressed stream, extracted front to back.
    /// The most the journal of a run into `out` will hold, in bytes: see
    /// [`journal_bound_of`] and [`journal_bound_in`], with the selection,
    /// the entries renamed, and every volume of the archive.
    pub(crate) fn journal_bound(&self, out: &Path) -> u64 {
        *self.journal_bound.get_or_init(|| {
            let skip = self.skip || self.skip_planned;
            // Each damaged entry also lists the volumes its data lay in.
            let parts: u64 = self
                .storage
                .parts()
                .iter()
                .map(|p| {
                    p.path
                        .file_name()
                        .map_or(0, |n| json_len(Path::new(n)))
                        .saturating_add(4)
                })
                .sum();
            // A renamed entry's point names it as the archive does.
            let originals = self.renamed.pairs();
            let longest = originals
                .iter()
                .map(|(p, _)| json_len(p))
                .max()
                .unwrap_or(0);
            // Room for a resume point whatever the units: whether a 7z
            // block streams depends on how far the search for its restart
            // points got, and the plan must not.
            let mut growth = journal_bound_of(&self.units, true, skip, parts, longest);
            // A pending RAR reference can still gain its target digest,
            // a staging name and a creation record.
            if self.format_name == archive::RAR {
                for path in &self.pending_links {
                    growth = growth
                        .saturating_add(json_len(path).saturating_mul(2))
                        .saturating_add(384);
                }
            }
            if self.merging {
                // Input bindings, including header and cut samples.
                growth = growth.saturating_add(4096 * self.storage.parts().len() as u64);
            }
            if self.merging || self.format_name == archive::RAR {
                // Four u64s, field names and punctuation, plus the key.
                for file in self.units.iter().flat_map(|u| &u.items).filter(|i| {
                    (self.merging && i.kind != Kind::Dir)
                        || matches!(i.kind, Kind::FileCopy(_) | Kind::HardLink(_))
                }) {
                    // The batch also reserves a staging name for each file.
                    growth = growth
                        .saturating_add(json_len(&file.path).saturating_mul(2))
                        .saturating_add(224);
                }
            }
            // And for the volumes a solid RAR's point names.
            let volumes = (0..self.units.len())
                .filter_map(|i| {
                    self.solid_of(i)
                        .filter(|s| s.rar_volumes().is_some())
                        .map(|s| {
                            s.point_bound(step_of(s), self.punch_support().map_or(0, |p| p.overlap))
                        })
                })
                .max()
                .unwrap_or(0);
            let growth = growth.saturating_add(volumes);
            if let Some(len) = self.journal_len {
                // A resumed run's journal holds the lists of files set aside
                // and folders made already, and the files it extracted are
                // at their paths now: only links, damaged entries and a
                // point can be added to it.
                return len.saturating_add(growth);
            }
            let mut bytes = growth;
            let case = self.case_clashes.folders_json_len();
            bytes = bytes.saturating_add(journal_bound_in(&self.units, out, case));
            for part in self.storage.parts() {
                bytes = bytes
                    .saturating_add(json_len(&part.path))
                    .saturating_add(32);
            }
            for path in self.selection().unwrap_or(&[]) {
                bytes = bytes.saturating_add(json_len(path)).saturating_add(8);
            }
            bytes = bytes.saturating_add(self.renamed.json_len());
            bytes
        })
    }

    /// What the run's own files take on the output's disk ([`side_files`]),
    /// with the record of an archive handed over open and its temporary
    /// copy, and the stub journal of a split ZIP.
    pub fn side_files(&self, out: &Path, fresh: bool, alloc: Alloc) -> u64 {
        let tail = self.storage.original_len().saturating_sub(self.tail_start);
        let mut bytes = side_files(&self.units, tail, self.journal_bound(out), fresh, alloc);
        let small = alloc.file(4096).saturating_add(ENTRY_RECORD);
        if self.storage.is_held() {
            let parts = self.storage.parts().len() as u64;
            let held = alloc
                .file(parts.saturating_mul(512).saturating_add(4096))
                .saturating_add(ENTRY_RECORD);
            bytes = bytes.saturating_add(held.saturating_mul(if fresh { 2 } else { 1 }));
        }
        if fresh && self.format_name == crate::archive::SPLIT_ZIP {
            bytes = bytes.saturating_add(small.saturating_mul(2));
        }
        bytes
    }

    pub fn is_stream(&self) -> bool {
        self.format.solid().is_some()
    }

    /// The archive is one compressed stream that stays whole until the run
    /// ends, because the filesystem can't free space inside it: the disk
    /// has to hold the archive and every extracted file at once.
    pub fn kept_whole(&self, reclaims: bool) -> bool {
        self.is_stream() && reclaims && self.punch_support().is_none()
    }

    /// Proves the password before anything is deleted: decrypts the smallest
    /// encrypted unit, which checks its CRC, up to a limit so a huge solid
    /// block doesn't stall. ZipCrypto accepts about one wrong password in 256
    /// at first sight; decompressing the data catches those. Data that is
    /// only decrypted, as a stored ZIP entry or a 7z block of AES and Copy,
    /// decodes with any password, so there the first file is read to its
    /// end, where its CRC tells.
    pub fn check_password(&self) -> Result<()> {
        let enough = password_sample();
        let Some(unit) = self.smallest_encrypted() else {
            return Ok(());
        };
        let (left, first_file) = match self.format.password_check() {
            PasswordCheck::Headers => return self.format.prove_password(),
            PasswordCheck::Sample if self.format.sample_proves(unit) => (enough, false),
            // Decrypted bytes alone prove nothing: a wrong password would
            // pass, and the run would fail at the first checksum with the
            // archive untouched but the password taken for right.
            PasswordCheck::Sample => (u64::MAX, true),
            // A wrong password only shows in the checksum at the end, so a
            // sample would let it through and the run would fail later, after
            // the archive is partly gone.
            PasswordCheck::WholeUnit => (u64::MAX, false),
        };
        // As far as the check itself decodes: a ZIP password that passes in
        // two encodings is settled by decoding, and on the paths that read
        // to a file's end that is the whole file.
        self.format.settle_password(unit, left);
        let mut worker = self.format.worker(1)?;
        let mut sink = ProbeSink {
            left,
            first_file,
            buf: vec![0; BUF_SIZE],
        };
        match worker.extract(self.decodable(unit), &mut sink) {
            Ok(()) => Ok(()),
            Err(e) if e.chain().any(|c| c.is::<ProbeDone>()) => Ok(()),
            Err(e) if e.chain().any(|c| c.is::<archive::PasswordNeeded>()) => Err(e),
            Err(_) => Err(archive::WrongPassword.into()),
        }
    }

    /// The smallest encrypted unit with data: an empty file decodes with
    /// any password in formats whose only check is the file's checksum.
    fn smallest_encrypted(&self) -> Option<&Unit> {
        self.units
            .iter()
            .filter(|u| u.encrypted)
            .min_by_key(|u| (u.size() == 0, u.size()))
    }

    /// When [`check_password`](Self::check_password) has to decode a whole
    /// file to prove the password, as for RAR 4: that file and its size, so
    /// a front end can say the check may take a while.
    pub fn slow_password_check(&self) -> Option<(&Path, u64)> {
        if !self.encrypted() {
            return None;
        }
        let unit = self.smallest_encrypted()?;
        // What the check decodes: with --only, the entries picked.
        let probed = self.decodable(unit);
        match self.format.password_check() {
            PasswordCheck::WholeUnit => Some((probed.items.first()?.path.as_path(), probed.size())),
            PasswordCheck::Sample if !self.format.sample_proves(unit) => {
                let file = probed.items.iter().find(|i| i.size > 0)?;
                Some((file.path.as_path(), file.size))
            }
            _ => None,
        }
    }

    /// What names a ZIP does not mark as UTF-8 were read as, if it has any.
    pub fn name_encoding(&self) -> Option<NameEncoding> {
        self.format.name_encoding()
    }

    pub(crate) fn names_explicit(&self) -> bool {
        self.format.names_explicit()
    }

    pub(crate) fn names_auto(&self) -> bool {
        self.format.names_auto()
    }

    /// Why the archive can't be extracted at all, if it can't, though it
    /// can be listed.
    pub fn extraction_refusal(&self) -> Option<String> {
        self.format.refuses_extraction()
    }

    /// Why the archive can't be extracted in place, if it can't. It can
    /// still be extracted while it is kept.
    pub fn in_place_refusal(&self) -> Option<String> {
        self.in_place_limit().map(|(_, detail)| detail)
    }

    /// The cause for translated interfaces, alongside the detailed diagnostic.
    pub fn in_place_limit(&self) -> Option<(InPlaceLimit, String)> {
        if self.storage.identification_failed() {
            return Some((
                InPlaceLimit::Volumes,
                "Volumes selected in separate locations that cannot be identified are kept \
                 during extraction"
                    .into(),
            ));
        }
        self.format
            .refuses_in_place()
            .map(|why| (self.format.in_place_cause(self.format_name), why))
            .or_else(|| {
                self.storage.hard_linked().map(|path| {
                    let detail = format!(
                        "{} has another hard link, which extracting in place would empty as well",
                        path.display()
                    );
                    (InPlaceLimit::HardLink, detail)
                })
            })
            .or_else(|| self.held_refusal().map(|why| (InPlaceLimit::Held, why)))
    }

    /// Why an archive handed over open is not extracted in place: a run
    /// that stopped is taken up only for a file with the same file number,
    /// and FAT and exFAT, as on most SD cards, can give the same file
    /// another one after a remount, which would leave it cut with nothing
    /// able to continue or restore it.
    fn held_refusal(&self) -> Option<String> {
        if !self.storage.is_held() {
            return None;
        }
        if self.storage.held_read_only() {
            return Some(format!(
                "{} was handed over to be read only, so it is kept",
                self.storage.primary().display()
            ));
        }
        match self.storage.keeps_file_numbers() {
            Ok(Some(true)) => None,
            Ok(Some(false)) => Some(format!(
                "{} is on a FAT or exFAT file system, which may give it another file number \
                 after a restart, and a stopped extraction in place could then not be continued",
                self.storage.primary().display()
            )),
            Ok(None) => Some(format!(
                "{} is on storage that does not say whether it keeps a file's number after a \
                 restart, and a stopped extraction in place could then not be continued",
                self.storage.primary().display()
            )),
            Err(e) => Some(format!("{e:#}")),
        }
    }

    /// What the solid blocks of at least `min` bytes of output say about
    /// decoding them from the middle, in archive order. Only reads, and
    /// changes nothing about how they are extracted.
    ///
    /// It reads the packed data of every LZMA2 block it reports on, which
    /// for a large block takes as long as reading the block does. `stop` is
    /// what bounds that: it is asked before every read (256 KiB at most),
    /// and once it answers yes the block being read is reported as
    /// [`Restarts::Partial`], as is every LZMA2 block after it. A caller
    /// passes a time limit, a flag another thread sets, or both.
    pub fn block_restarts(&self, min: u64, stop: &dyn Fn() -> bool) -> Vec<BlockRestarts> {
        // The test suite ends the walk after a number of reads and leaves
        // `stop` unasked: a time limit does not end it at the same place
        // twice, and on a loaded machine could end it inside a small fixture.
        let reads_allowed = test_knob("HATCHZIP_RESTART_READS");
        let reads = std::cell::Cell::new(0);
        let stop = || match reads_allowed {
            Some(allowed) => reads.replace(reads.get() + 1) >= allowed,
            None => stop(),
        };
        let mut budget = lzma2::Budget::default().until(&stop);
        self.units
            .iter()
            .rev()
            .filter(|u| u.size() >= min)
            .filter_map(|u| self.format.restarts(u, &mut budget))
            .collect()
    }

    /// [`block_restarts`](Self::block_restarts) for the blocks large enough
    /// that freeing space inside them could matter: the size from which a
    /// single file is streamed.
    pub fn large_block_restarts(&self, stop: &dyn Fn() -> bool) -> Vec<BlockRestarts> {
        self.block_restarts(stream_threshold(), stop)
    }

    /// A selected set needs stable identities for every volume before its
    /// files can be reclaimed in place.
    pub fn selected_volumes_require_keep(&self) -> bool {
        self.storage.selected_volumes() && self.storage.volume_bindings().is_none()
    }

    pub fn item_count(&self) -> usize {
        self.units.iter().map(|u| u.items.len()).sum()
    }

    /// The parts of a split set that hold `unit`'s bytes, from its start to
    /// the next unit's, or to where the data ends. `None` for an archive in
    /// one file, and for an encrypted unit its format does not vouch for
    /// ([`Format::damage_proof`]): a ZIP entry or 7z block, where a wrong
    /// password fails the same way as damage and the part named could be
    /// one that is fine. ZipCrypto's check byte lets a wrong password
    /// through 1 time in 256, and 7z has no check. A RAR file whose
    /// password its check value proved is vouched for.
    pub fn damaged_parts(&self, unit: &Unit) -> Option<archive::DamagedParts> {
        let parts = self.storage.parts();
        let unproven = unit.encrypted && self.format.damage_proof(unit).is_none();
        if parts.len() < 2 || unproven {
            return None;
        }
        // A selection drops the units it has nothing in; the unit's bytes
        // still end where the next unit of the archive begins.
        let starts: Vec<u64> = match &self.only {
            Some(only) => only.starts.clone(),
            None => self.units.iter().map(|u| u.start).collect(),
        };
        let end = starts
            .into_iter()
            .filter(|&s| s > unit.start)
            .min()
            .unwrap_or(self.tail_start.min(self.top))
            .max(unit.start + 1);
        let holding: Vec<usize> = (0..parts.len())
            .filter(|&i| {
                let p = &parts[i];
                p.len > 0 && p.start < end && unit.start < p.start + p.len
            })
            .collect();
        let (&first, &last) = (holding.first()?, holding.last()?);
        Some(archive::DamagedParts {
            names: parts[first..=last]
                .iter()
                .map(|p| {
                    p.path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
            first: first + 1,
            of: parts.len(),
        })
    }

    /// [`damaged_parts`](Self::damaged_parts) of the unit holding the entry
    /// at `path`.
    fn damaged_parts_of(&self, path: &Path) -> Option<archive::DamagedParts> {
        let unit = self
            .units
            .iter()
            .find(|u| u.items.iter().any(|i| i.path == path))?;
        self.damaged_parts(unit)
    }

    /// `e`, saying which parts hold `unit` when it says the unit's data is
    /// damaged.
    fn locate_damage(&self, unit: &Unit, e: anyhow::Error) -> anyhow::Error {
        match self.damaged_parts(unit) {
            Some(parts) if damage_like(&e) => e.context(parts),
            _ => e,
        }
    }

    pub fn remaining_size(&self) -> u64 {
        let done = self.resume.as_ref().map_or(0, |r| r.written);
        self.units
            .iter()
            .fold(0u64, |sum, u| sum.saturating_add(u.size()))
            .saturating_sub(done)
    }

    /// The resume point recorded for `units[i]`, if it is half streamed.
    fn resumed(&self, i: usize) -> Option<&Resume> {
        self.resume
            .as_ref()
            .filter(|r| r.unit == self.units[i].start)
    }

    /// Resume has checked the contents before accepting a new file number.
    /// Carry it into any journal saved before the first stream point.
    pub(crate) fn refresh_rar_ids(&self, journal: &mut Journal) {
        if let Some(initial) = &mut journal.rar_initial
            && let Some(current) = self.solid_rar_volumes()
        {
            for (was, now) in initial.0.iter_mut().zip(&current.0) {
                was.id = now.id;
                was.device = now.device;
            }
        }
    }

    pub(crate) fn solid_rar_volumes(&self) -> Option<&archive::rar_volumes::Volumes> {
        if self.format_name != archive::RAR {
            return None;
        }
        self.format.solid_unit(self.units.first()?)?.rar_volumes()
    }

    /// The stream `units[i]` is, if the format decodes it as one.
    fn solid_of(&self, i: usize) -> Option<&dyn SolidStream> {
        self.format.solid_unit(&self.units[i])
    }

    /// Whether the space an in-place run needs is worked out rather than
    /// measured: see `SpacePlan::in_place_estimated`.
    pub fn space_estimated(&self) -> bool {
        (0..self.units.len()).any(|i| self.solid_of(i).is_some_and(|s| s.profile().estimated))
    }

    /// The stream `units[i]` may be extracted as. A compressed tar's one
    /// unit always is, and so is a half streamed unit. A unit among others
    /// is only when freeing its bytes while it is extracted can help: the
    /// run frees archive space on the output's disk, extracts every entry,
    /// can punch, and the unit is large enough to save more than a couple
    /// of steps. Never with volumes in several folders, which commit whole
    /// units across drives and never punch, whatever `reclaims` says. The
    /// cheap tests come first, since asking the format may read the unit's
    /// packed data.
    pub(crate) fn streams_solid(&self, i: usize, reclaims: bool) -> Option<&dyn SolidStream> {
        let must = self.is_stream() || self.resumed(i).is_some();
        if !must
            && (!reclaims
                || self.storage.selected_volumes()
                || self.only.is_some()
                || self.units[i].size() < stream_threshold()
                || self.punch_support().is_none())
        {
            return None;
        }
        self.solid_of(i)
    }

    /// The most of `units[i]`'s punched bytes the filesystem may keep, if it
    /// can punch at all: a margin at both ends of the punched range, and in
    /// a split set, where every volume is punched on its own and rounds its
    /// range inwards, also the part of the last punch unit that each volume
    /// ending inside the range ends partway into. Each volume's range starts
    /// at its own first byte, which is on a unit boundary and keeps nothing,
    /// so volumes whose length is a whole number of units add nothing.
    fn punch_kept(&self, i: usize, punch: Option<Punch>) -> Option<u64> {
        let punch = punch?;
        let unit = punch.margin.max(1);
        let (start, end) = (self.units[i].start, self.unit_end(i));
        let inside: u64 = self
            .storage
            .parts()
            .iter()
            .filter(|p| {
                let ends = p.start.saturating_add(p.len);
                p.start < end && ends > start && ends < end
            })
            .map(|p| p.len % unit)
            .sum();
        // Where a volume's own first headers stay, so does the block they
        // end in, and what is freed of the volume is whole blocks.
        let heads = self.solid_of(i).map_or(0, |s| {
            let parts = self.storage.parts().iter();
            s.heads()
                .iter()
                .zip(parts)
                .map(|(head, p)| head.saturating_add(unit.saturating_mul(2)).min(p.len))
                .fold(0u64, u64::saturating_add)
        });
        Some(
            punch
                .margin
                .saturating_mul(2)
                .saturating_add(inside)
                .saturating_add(heads),
        )
    }

    /// Where `units[i]`'s bytes end: the top of the archive for the first
    /// unit, otherwise where the unit extracted before it begins.
    fn unit_end(&self, i: usize) -> u64 {
        if i == 0 {
            self.top
        } else {
            self.units[i - 1].start
        }
    }

    /// Where the data of `units[i]` lies, if it is one file whose decoding
    /// can be resumed from the middle.
    fn stream_of(&self, i: usize) -> Option<Stream> {
        let unit = &self.units[i];
        match unit.items.as_slice() {
            [item] if item.kind == Kind::File && !unit.encrypted => {
                self.format.stream(unit).ok().flatten()
            }
            _ => None,
        }
    }

    /// Whether `units[i]` may free its own archive bytes while it is
    /// extracted. A half-streamed unit always continues streaming: the bytes
    /// before its resume point may be gone.
    fn streams(&self, i: usize, reclaims: bool) -> Option<Stream> {
        if self.resumed(i).is_some() {
            return self.stream_of(i);
        }
        if !reclaims || self.units[i].size() < stream_threshold() {
            return None;
        }
        self.punch_support()?;
        self.stream_of(i)
    }

    /// The largest single file, when it alone needs more than `free` and
    /// gives none of its archive space back until all of it is out: a RAR
    /// file running across volumes, or a compressed file no format can
    /// resume from the middle. Its size, how many parts of the archive it
    /// runs across, and whether it is all the archive holds.
    pub(crate) fn file_bound(&self, free: u64, reclaims: bool) -> Option<FileBound> {
        let (i, unit) = self
            .units
            .iter()
            .enumerate()
            .filter(|(_, u)| matches!(u.items.as_slice(), [item] if item.kind == Kind::File))
            .max_by_key(|(_, u)| u.size())?;
        let size = unit.size();
        if size <= free
            || self.streams_solid(i, reclaims).is_some()
            || self.streams(i, reclaims).is_some()
        {
            return None;
        }
        let (start, end) = (unit.start, self.unit_end(i));
        let parts = self
            .storage
            .parts()
            .iter()
            .filter(|p| p.start < end && p.start.saturating_add(p.len) > start)
            .count()
            .max(1);
        let total = self
            .units
            .iter()
            .fold(0u64, |sum, u| sum.saturating_add(u.size()));
        Some(FileBound {
            size,
            parts,
            whole: size == total,
        })
    }

    /// Replays the extraction one unit at a time and returns `(peak, end)`:
    /// the most free space it ever consumes beyond what is free now, and how
    /// much it consumes once finished. `fresh` means the tail hasn't been
    /// saved yet; `reclaims` that freed archive space lands on the output's
    /// disk.
    /// `alloc` is how the output's disk allocates files ([`Alloc::of`]); a
    /// bare block size counts nothing past the blocks.
    pub fn space_needed(
        &self,
        fresh: bool,
        reclaims: bool,
        alloc: impl Into<Alloc>,
    ) -> (u64, i128) {
        let alloc = alloc.into();
        let streamed = |i: usize, span: i128| match self.streams_solid(i, reclaims) {
            Some(solid) => Some(self.solid_cost(i, solid.profile(), span, reclaims, alloc)),
            None => self
                .streams(i, reclaims)
                .map(|s| self.stream_cost(i, &s, span, reclaims, alloc)),
        };
        replay(&self.units, self.top, fresh, reclaims, alloc, streamed)
    }

    /// `in_place`, the `(peak, end)` of a run that frees the archive, when a
    /// copy or a snapshot shares `shared` bytes of it, which freeing them
    /// does not give back. At no moment is more than that missing from what
    /// the replay counted as freed. Nor does it cost more than freeing
    /// nothing at all: `kept`, the same for a run that keeps the archive,
    /// and what only a stream that frees its input asks for on top, its
    /// snapshot files and headroom.
    pub(crate) fn sharing(
        &self,
        in_place: (u64, i128),
        kept: (u64, i128),
        shared: u64,
    ) -> (u64, i128) {
        if shared == 0 {
            return in_place;
        }
        let on_top = (0..self.units.len())
            .filter_map(|i| match self.streams_solid(i, true) {
                Some(solid) => Some(solid.profile().side),
                None => self.streams(i, true).map(|_| 0),
            })
            .max()
            .map_or(0, |side| side.saturating_add(STREAM_HEADROOM));
        let (peak, end) = in_place;
        (
            peak.saturating_add(shared)
                .min(kept.0.saturating_add(on_top))
                .max(peak),
            (end + i128::from(shared)).min(kept.1).max(end),
        )
    }

    /// Replays whole units of a selected set against the destination drive.
    /// A unit can span several volumes, so the bytes freed at commit may land
    /// on more than one drive, and only those on the destination's count.
    /// The offset is in the joined archive. `fresh` means the saved index
    /// (the tail) is still to be written; it is charged to the destination
    /// whichever drive its file is on, and given back at the end.
    pub(crate) fn selected_volumes_space(&self, out: &Path, fresh: bool) -> ((u64, i128), bool) {
        let parts = self.storage.parts();
        let mut before = Vec::with_capacity(parts.len());
        let mut total = 0;
        for part in parts {
            let local = part.start < self.top && fsutil::same_filesystem(&part.path, out);
            before.push((total, local));
            if local {
                total += part.len;
            }
        }
        let mut last = parts.len() - 1;
        let mut local_before = |at: u64| {
            while parts[last].start > at {
                last -= 1;
            }
            let (earlier, local) = before[last];
            earlier + if local { at - parts[last].start } else { 0 }
        };
        let reclaimable = local_before(self.top);
        let mut previous = reclaimable;
        // As in `replay`: blocks for every file and one per folder.
        let alloc = Alloc::of(out);
        let block_i = i128::from(alloc.block);
        let mut extra = if fresh { block_i } else { 0 };
        let mut peak = extra;
        let folders = new_folders(&self.units);
        for (unit, folders) in self.units.iter().zip(folders) {
            extra += i128::from(folders) * block_i;
            extra += i128::from(on_disk(unit, alloc));
            peak = peak.max(extra);
            let remaining = local_before(unit.start);
            extra -= i128::from(previous - remaining);
            previous = remaining;
        }
        // The first volume's remaining headers only go at final cleanup.
        extra -= i128::from(previous);
        ((peak.max(0) as u64, extra), reclaimable > 0)
    }

    /// What streaming `units[i]` costs in free space: `(rise, net)`, the most
    /// it consumes at any moment and what it consumes once committed.
    ///
    /// At any moment the unit holds the output written since the last resume
    /// point (at most a step, plus one read buffer or deflate block), the
    /// archive bytes at either end of the punched range the filesystem keeps
    /// (a margin each), and however far the output so far has outgrown the
    /// input it came from. For stored data that last part is zero. For
    /// deflate it only grows as decoding goes on, since encoders fall back to
    /// stored blocks rather than expand data, so the end state bounds it; a
    /// 1/1024 margin covers block headers.
    ///
    /// Without punching (the filesystem stopped supporting it after a run
    /// began), the unit holds all of its remaining output until it commits.
    fn stream_cost(
        &self,
        i: usize,
        s: &Stream,
        span: i128,
        reclaims: bool,
        alloc: Alloc,
    ) -> (i128, i128) {
        let at = self.resumed(i);
        // What a crashed run already wrote is on disk, so the free space
        // measured now has paid for it.
        let done = at.map_or(0, |r| r.written / alloc.block * alloc.block);
        let out_left = on_disk(&self.units[i], alloc).saturating_sub(done) as i128;
        let read_to = at.map_or(s.data_start, |r| r.bit / 8);
        let data_left = (s.data_start + s.packed).saturating_sub(read_to) as i128;
        // At most this much was punched already. It is free now, so the
        // final truncation gives back that much less; assuming the most
        // keeps the estimate on the safe side.
        let freed = read_to.saturating_sub(s.data_start) as i128;
        let net = if reclaims {
            out_left - (span - freed)
        } else {
            out_left
        };
        let rise = match self.punch_support() {
            Some(punch) if reclaims => {
                let slack = match s.codec {
                    Codec::Stored => 0,
                    Codec::Deflate => out_left / 1024,
                };
                let step = (stream_step() + BUF_SIZE as u64 + 2 * punch.margin) as i128;
                ((out_left - data_left).max(0) + slack + step).min(out_left)
            }
            _ => out_left,
        };
        // Even when the estimate caps at the whole output size, a deflate
        // block that cannot resume yet may still hit the free-space guard.
        let headroom = if s.codec == Codec::Deflate {
            STREAM_HEADROOM as i128
        } else {
            0
        };
        (rise + headroom, net)
    }

    /// What streaming a compressed tar, `units[i]`, costs in free space:
    /// `(rise, net)` as for [`stream_cost`](Self::stream_cost).
    ///
    /// Before each resume point is taken, the files hold what they held at
    /// the point before, `lead` at most ahead of the compressed bytes freed
    /// up to it, plus what was written since: under a step, plus the output
    /// to the next point after the step is full, at most `gap`. The scan
    /// measured both at the very points the run will meet. A read buffer
    /// and a margin at each end of the punched range come on top. Links are
    /// made at the end, once the archive is gone.
    fn solid_cost(
        &self,
        i: usize,
        p: &Profile,
        span: i128,
        reclaims: bool,
        alloc: Alloc,
    ) -> (i128, i128) {
        // The profile measured every file in 4 KiB blocks. What the disk
        // takes beyond that, in larger blocks and a record per file, stays
        // taken for as long as the files are there, so it comes on top of
        // what the profile measured at every point.
        let unit = &self.units[i];
        let in_4k = unit
            .items
            .iter()
            .filter(|i| i.kind != Kind::Dir)
            .fold(0u64, |sum, i| {
                sum.saturating_add(i.size.checked_next_multiple_of(4096).unwrap_or(u64::MAX))
            });
        let more = on_disk(unit, alloc).saturating_sub(in_4k);
        // A selection writes its own files, not every one the profile saw.
        let out_left = match self.only {
            Some(_) => on_disk(unit, alloc),
            None => (p.files + p.links).saturating_add(more),
        } as i128;
        // Assumed punched already, as for a single streamed file. The
        // unit's own bytes start at its start, not at the archive's, and
        // its punches where the stream says they may.
        let floor = self
            .solid_of(i)
            .and_then(|s| s.punch_floor())
            .unwrap_or(self.units[i].start)
            .max(self.units[i].start);
        let freed = self
            .resumed(i)
            .map_or(0, |r| (r.bit / 8).saturating_sub(floor)) as i128;
        let net = if reclaims {
            out_left - (span - freed)
        } else {
            out_left
        };
        // What the punched range keeps at its ends, and at the volume ends
        // inside it: see `punch_kept`.
        let rise = match self.punch_kept(i, self.punch_support()) {
            Some(kept) if reclaims => {
                let step = self.solid_of(i).map_or_else(stream_step, step_of);
                let ahead = (step + p.gap + BUF_SIZE as u64).saturating_add(kept);
                // The cap bounds the output, not the free space that the
                // guard will ask for after those bytes have been written.
                (p.lead.max(0) + ahead.saturating_add(more) as i128).min(out_left)
                    + STREAM_HEADROOM as i128
            }
            // Nothing is freed until the run commits, so every file is on
            // disk next to the whole archive.
            _ => out_left,
        };
        // The snapshot files lie next to the journal, on the archive's disk,
        // from the first point until the commit deletes them: on the
        // output's disk too when that is the same one. Not in `net`, which
        // is what is left once the unit commits.
        let rise = rise + if reclaims { p.side as i128 } else { 0 };
        (rise.max(net), net)
    }

    /// The unit a resume point stopped inside of a file of, if any: the one
    /// that starts where the point says. A load checks that this is the
    /// first one left.
    fn open_unit(&self) -> Option<usize> {
        let r = self.resume.as_ref()?;
        let inside = match &r.stream {
            Some(s) => matches!(s.at, TarAt::File { .. }),
            None => true,
        };
        if !inside {
            return None;
        }
        self.units.iter().position(|u| u.start == r.unit)
    }

    /// The entry a resume point stopped inside of, if any: the first item
    /// of its unit, whose part file holds `written` bytes.
    fn open_entry(&self) -> Option<&Item> {
        self.units[self.open_unit()?].items.first()
    }

    /// Output a crashed run wrote for units it never committed. Nothing was
    /// at those paths when it started, or it was moved aside before the
    /// first entry was extracted, so anything there now is ours. A
    /// half-streamed file is not in the list: its archive bytes may be gone,
    /// so it is the only copy of its first part. For a compressed tar that
    /// is the entry its point is in; the files after the point are still in
    /// the archive.
    ///
    /// In a shared folder that premise does not hold, and only the part
    /// files, which carry the run's own suffix, are listed:
    /// [`crate::session::reconcile`] compares what is at an entry's path
    /// with the entry before anything is done about it.
    pub fn uncommitted(&self, out: &Path) -> Vec<(PathBuf, u64)> {
        self.uncommitted_files(out, true)
    }

    /// A kept run being discarded has the whole archive, so its open file
    /// can go too. Earlier files committed by a stream point stay out of
    /// this list, just as they do on resume.
    pub(crate) fn discarded_output(&self, out: &Path) -> Vec<(PathBuf, u64)> {
        self.uncommitted_files(out, false)
    }

    fn uncommitted_files(&self, out: &Path, preserve_open: bool) -> Vec<(PathBuf, u64)> {
        if !self.started {
            return Vec::new();
        }
        let open = self
            .open_unit()
            .filter(|&i| preserve_open && !self.units[i].items.is_empty());
        let mut found = Vec::new();
        for (i, u) in self.units.iter().enumerate() {
            for (k, item) in u.items.iter().enumerate() {
                if item.kind != Kind::File || (open == Some(i) && k == 0) {
                    continue;
                }
                let dest = out.join(&item.path);
                // What a batch saved of a damaged entry is as uncommitted as
                // its other files, and the entry is still in the archive. In
                // a shared folder only the part file is the run's.
                let damaged = self.skipped.then(|| damaged_path(&dest));
                let named = (!self.shared).then(|| dest.clone());
                for p in [part_path(&dest)].into_iter().chain(named).chain(damaged) {
                    if let Ok(m) = fs::symlink_metadata(&p)
                        && m.is_file()
                    {
                        found.push((p, m.len().next_multiple_of(4096)));
                    }
                }
            }
        }
        found
    }

    /// The entry a resume point is inside of, by its path.
    pub(crate) fn open_path(&self) -> Option<&Path> {
        self.open_entry().map(|i| i.path.as_path())
    }

    /// Decodes the entries at `rels` and compares each with what is at its
    /// path in `out`, byte for byte, a link by its target. Gives, for every
    /// one that holds exactly the entry's bytes, what the file was while it
    /// was compared; every other one differs, or could not be read.
    pub(crate) fn compare_existing(
        &self,
        out: &Path,
        rels: &HashSet<PathBuf>,
    ) -> Result<HashMap<PathBuf, platform::Identity>> {
        self.compare_with(out, rels, false, None, false)
            .map(|(same, _)| same)
    }

    /// Like [`Self::compare_existing`], keeping matches gathered before any
    /// non-interrupt decode failure and returning only the unreached or failed
    /// entries as the second list. With `zeroed`, a file whose every byte is
    /// either the entry's or zero up to the entry's length counts as the same.
    pub(crate) fn compare_partial(
        &self,
        out: &Path,
        rels: &HashSet<PathBuf>,
        zeroed: bool,
        stop: Option<&AtomicBool>,
    ) -> Result<(HashMap<PathBuf, platform::Identity>, Vec<PathBuf>)> {
        self.compare_with(out, rels, zeroed, stop, true)
    }

    fn compare_with(
        &self,
        out: &Path,
        rels: &HashSet<PathBuf>,
        zeroed: bool,
        stop: Option<&AtomicBool>,
        partial: bool,
    ) -> Result<(HashMap<PathBuf, platform::Identity>, Vec<PathBuf>)> {
        let mut sink = CompareSink {
            out,
            renamed: &self.renamed,
            rels,
            pending: Some(HashSet::new()),
            zeroed,
            partial,
            same: HashMap::new(),
            unchecked: Vec::new(),
            starts: None,
            on_bytes: &|_| {},
            stop,
            ours: vec![0; BUF_SIZE],
            theirs: vec![0; BUF_SIZE],
        };
        let mut worker = None;
        let mut unchecked = Vec::new();
        // From the lowest up, so the archive is read front to back.
        for (i, unit) in self.units.iter().enumerate().rev() {
            let pending: HashSet<PathBuf> = unit
                .items
                .iter()
                .filter(|item| rels.contains(&item.path))
                .map(|item| item.path.clone())
                .collect();
            if pending.is_empty() {
                continue;
            }
            sink.pending = Some(pending);
            let compared = if let Some(from) = self.resumed(i)
                && let Some(solid) = self.solid_of(i)
            {
                solid.walk(Some(from)).and_then(|walk| sink.stream(walk))
            } else {
                let worker = match worker.as_mut() {
                    Some(worker) => worker,
                    None => match self.format.worker(1) {
                        Ok(created) => worker.insert(created),
                        Err(_) if partial => {
                            if let Some(pending) = &mut sink.pending {
                                unchecked.extend(pending.drain());
                            }
                            continue;
                        }
                        Err(e) => return Err(anyhow!("opening the archive: {e:#}")),
                    },
                };
                worker.extract(self.decodable(unit), &mut sink)
            };
            match compared {
                Ok(()) => {}
                Err(e) if is_all_compared(&e) => {}
                Err(e) if is_interrupt(&e) => return Err(e),
                Err(_) if partial => {
                    if let Some(pending) = &mut sink.pending {
                        unchecked.extend(pending.drain());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        unchecked.extend(sink.unchecked);
        Ok((sink.same, unchecked))
    }

    /// [`Self::compare_existing`] over the whole archive, on as many threads
    /// as [`Self::verify`] takes: every unit is decoded to its end, so an
    /// archive with damage anywhere is an error, and an entry not in `rels`
    /// is read without being compared. `on_bytes` hears of every byte
    /// decoded, and `stop` ends the pass with an [`is_interrupt`] error.
    pub(crate) fn compare_all(
        &self,
        out: &Path,
        rels: &HashSet<PathBuf>,
        on_bytes: &(dyn Fn(u64) + Sync),
        stop: &AtomicBool,
    ) -> Result<Compared> {
        let sink = || CompareSink {
            out,
            renamed: &self.renamed,
            rels,
            pending: None,
            zeroed: false,
            partial: false,
            same: HashMap::new(),
            unchecked: Vec::new(),
            starts: Some(HashMap::new()),
            on_bytes,
            stop: Some(stop),
            ours: vec![0; BUF_SIZE],
            theirs: vec![0; BUF_SIZE],
        };
        let take = |sink: &mut CompareSink| Compared {
            same: std::mem::take(&mut sink.same),
            starts: sink.starts.replace(HashMap::new()).unwrap_or_default(),
        };
        if self.format.serial() {
            let mut worker = self.format.worker(1)?;
            let mut sink = sink();
            for unit in self.units.iter().rev() {
                worker.extract(self.decodable(unit), &mut sink)?;
            }
            return Ok(take(&mut sink));
        }
        let threads = threads_per_unit(self.units.len());
        self.units
            .par_iter()
            .map_init(
                || (self.format.worker(threads), sink()),
                |(worker, sink), unit| {
                    let worker = worker.as_mut().map_err(|e| anyhow!("{e:#}"))?;
                    worker.extract(self.decodable(unit), sink)?;
                    Ok(take(sink))
                },
            )
            .try_reduce(Compared::default, |mut a, b| {
                a.same.extend(b.same);
                a.starts.extend(b.starts);
                Ok(a)
            })
    }

    /// Whether every byte of the archive is an entry, the format's own
    /// structure or a zero, and then whether its headers hold extended
    /// attributes: see [`Format::accounted`]. `None` when some byte is none
    /// of those, or can't be read.
    pub(crate) fn accounts_for_itself(&self) -> Option<archive::accounted::Accounted> {
        let reads = self.storage.reads();
        let gaps = reads.gaps.load(Ordering::Relaxed);
        let mut found = self.format.accounted(&self.units).ok()??;
        let spans = std::mem::take(&mut found.spans);
        let zeros = archive::accounted::zeros_outside(&self.storage, spans).ok()?;
        (zeros && reads.gaps.load(Ordering::Relaxed) == gaps).then_some(found)
    }

    /// Whether a resume point is recorded for an entry or stream in this job.
    pub(crate) fn has_resume_point(&self) -> bool {
        self.resume.is_some()
    }

    /// Output a crashed stream wrote past its last resume point. It is cut
    /// off before the stream continues, so it counts as free.
    pub fn past_resume_point(&self, out: &Path) -> u64 {
        let (Some(r), Some(item)) = (self.resume.as_ref(), self.open_entry()) else {
            return 0;
        };
        let dest = out.join(&item.path);
        // Only an extraction that was allowed to go past damage has left the
        // entry under its `.damaged` name; in any other, a file there is not
        // the run's.
        let damaged = self.skipped.then(|| damaged_path(&dest));
        let kept = r.written.checked_next_multiple_of(4096).unwrap_or(u64::MAX);
        [Some(part_path(&dest)), damaged, Some(dest)]
            .iter()
            .flatten()
            .find_map(|p| Some((p, fs::metadata(p).ok()?)))
            .map_or(0, |(p, m)| {
                let past = m
                    .len()
                    .checked_next_multiple_of(4096)
                    .unwrap_or(u64::MAX)
                    .saturating_sub(kept);
                // Only what the file occupies is given back when it is cut:
                // a tail with holes in it holds less than its length says.
                let occupied = platform::allocated_bytes(p).map_or(0, |a| a.saturating_sub(kept));
                past.min(occupied)
            })
    }

    /// Reads every unit and lets the decoders check their checksums,
    /// writing nothing.
    pub fn verify(&self, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<()> {
        match self.verify_all(on_bytes, false)? {
            failures if failures.is_empty() => Ok(()),
            failures => Err(Self::damaged_units(&failures)),
        }
    }

    /// [`verify`](Self::verify) for a run that saves damaged entries and
    /// goes on ([`crate::session::skip_damaged`]): the entries that fail,
    /// each with why, if such a run gets past every one of them. A failure
    /// it would stop at is an error here, as in [`verify`](Self::verify),
    /// before anything is touched. A solid block is read on past an entry
    /// that only fails its checksum, as the run does, and ends at one its
    /// decoder fails at, which then says how many entries follow it there.
    pub fn verify_skipping(&self, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<Vec<String>> {
        let failures = self.verify_all(on_bytes, true)?;
        if failures.iter().all(|f| f.damage) {
            Ok(failures.into_iter().map(|f| f.why).collect())
        } else {
            Err(Self::damaged_units(&failures))
        }
    }

    /// What fails to verify, and for each whether a run that goes past
    /// damage (`skipping`) gets past it.
    fn verify_all(
        &self,
        on_bytes: &(dyn Fn(u64) + Sync),
        skipping: bool,
    ) -> Result<Vec<Unverified>> {
        let sink = || VerifySink {
            on_bytes,
            stop: None,
            buf: vec![0; BUF_SIZE],
            proof: None,
            handed: 0,
            found: skipping.then(Vec::new),
            ahead: false,
        };
        if self.format.serial() {
            // One worker walks every unit from the lowest up.
            let mut worker = self.format.worker(1)?;
            let mut sink = sink();
            return Ok(self
                .units
                .iter()
                .rev()
                .flat_map(|u| self.verify_unit(&mut *worker, u, &mut sink))
                .collect());
        }
        // As in the run itself: see [`Run::threads`].
        let threads = match skipping {
            true => 1,
            false => threads_per_unit(self.units.len()),
        };
        Ok(self
            .units
            .par_iter()
            .map_init(
                || (self.format.worker(threads), sink()),
                |(worker, sink), unit| match worker.as_mut() {
                    Ok(w) => self.verify_unit(&mut **w, unit, sink),
                    Err(e) => vec![Unverified {
                        why: format!("{e:#}"),
                        damage: false,
                        parts: None,
                    }],
                },
            )
            .flatten()
            .collect())
    }

    fn damaged_units(failures: &[Unverified]) -> anyhow::Error {
        let mut message = format!("{} damaged:", failures.len());
        for f in failures.iter().take(10) {
            message.push_str("\n  ");
            message.push_str(&f.why);
        }
        let mut parts: Vec<archive::DamagedParts> = Vec::new();
        for p in failures.iter().filter_map(|f| f.parts.clone()) {
            if !parts.contains(&p) {
                parts.push(p);
            }
        }
        parts.sort_by_key(|p| (p.first, p.last()));
        archive::DamageFound { message, parts }.into()
    }

    /// What failed to verify in `unit`, each with whether it is damaged
    /// data and nothing else.
    fn verify_unit(
        &self,
        worker: &mut dyn Worker,
        unit: &Unit,
        sink: &mut VerifySink,
    ) -> Vec<Unverified> {
        let whole = self.decodable(unit);
        sink.begin(self.format.damage_proof(unit), worker.decodes_ahead(whole));
        let result = worker.extract(whole, sink);
        let handed = sink.handed;
        let mut failed: Vec<(String, bool, bool)> = sink
            .found
            .iter_mut()
            .flat_map(|found| found.drain(..))
            .map(|(_, why)| (why, true, true))
            .collect();
        match result {
            Ok(()) => {}
            Err(e) if is_skipped(&e) => {
                let after = whole.items.iter().skip(handed);
                let lost = after.filter(|i| i.size > 0).count();
                if let (Some((why, _, _)), 1..) = (failed.last_mut(), lost) {
                    let entries = if lost == 1 { "entry" } else { "entries" };
                    why.push_str(&format!(
                        " (the {lost} {entries} after it in its block cannot be decoded either)"
                    ));
                }
            }
            Err(e) => failed.push((
                format!("{e:#}"),
                sink.proof.is_some() && is_damage(&e),
                damage_like(&e),
            )),
        }
        // Only damage is said to lie somewhere; a read the system failed
        // or a method refused is not about the archive's bytes.
        let parts = failed
            .iter()
            .any(|f| f.2)
            .then(|| self.damaged_parts(unit))
            .flatten();
        failed
            .into_iter()
            .map(|(mut why, damage, located)| {
                let parts = parts.clone().filter(|_| located);
                if let Some(parts) = &parts {
                    why.push_str(&format!("; {parts}"));
                }
                Unverified { why, damage, parts }
            })
            .collect()
    }
}

fn threads_per_unit(units: usize) -> u32 {
    (cores() / units.max(1)).max(1) as u32
}

/// The cores units are shared out over: a run given `threads` per unit
/// decodes at most `cores() / threads` units at once.
pub(crate) fn cores() -> usize {
    // The test suite sets the core count of the machines CI runs on, where
    // a block's decoder threads report a failure differently.
    test_knob("HATCHZIP_CORES").map_or_else(
        || std::thread::available_parallelism().map_or(1, |n| n.get()),
        |n| n as usize,
    )
}

/// Added to a file's name while it is written.
pub(crate) const PART_SUFFIX: &str = ".hatchzip-part";

/// Added to a file's name while an extraction from a pipe writes it. Kept
/// apart from [`PART_SUFFIX`] because a rerun removes a leftover one: the
/// pipe can be read again, while a part file of an extraction in place may
/// hold the only copy of bytes already cut from its archive. The same
/// length, so [`platform::MAX_PATH_LEN`] holds for both.
pub(crate) const PIPE_PART_SUFFIX: &str = ".hatchzip-pipe";

/// Added to an archive's name for its journal, saved tail and folder list,
/// and to a split ZIP's `.zip` for its stub; see [`crate::journal::Paths`].
/// `.hatchzip-pack` is kept for the journal of a pack that removes its
/// sources, so no archive can bring one along before that exists, and
/// `.hatchzip-convert` for the journal of `convert`.
pub(crate) const PROGRESS_SUFFIXES: [&str; 9] = [
    ".hatchzip",
    ".hatchzip-tail",
    ".hatchzip-folders",
    ".hatchzip-pack",
    ".hatchzip-convert",
    ".hatchzip-state-0",
    ".hatchzip-state-1",
    // Where a snapshot file is written before it is renamed into place.
    ".hatchzip-state-0.tmp",
    ".hatchzip-state-1.tmp",
];

pub(crate) fn part_path(dest: &Path) -> PathBuf {
    working_path(dest, PART_SUFFIX)
}

/// `dest` with `suffix` added to its name, for a file that stands in for
/// it: one being written, or what decoded of a damaged one. A name with no
/// room left for the suffix under the 255 bytes file systems allow gets a
/// shorter one in the same folder instead: its start, a hash of the whole
/// name, and the suffix twice. No entry may end in a writing suffix, so no
/// other entry's part name ends in one twice, and the hash keeps long names
/// that start alike apart. It comes from `dest` alone, so a resumed run, a
/// restore and a cleanup find what a crashed run left.
pub(crate) fn working_path(dest: &Path, suffix: &str) -> PathBuf {
    use sha2::{Digest, Sha256};

    // Counted as the system counts a name (UTF-16 units on Windows), so
    // every name an older release wrote a long-form part for keeps it.
    const MAX: usize = 255;
    let name = dest.file_name().unwrap_or_default();
    let len = |s: &str| platform::name_len(std::ffi::OsStr::new(s));
    if platform::name_len(name) + suffix.len() <= MAX {
        let mut path = dest.as_os_str().to_owned();
        path.push(suffix);
        return PathBuf::from(path);
    }
    let hash: String = Sha256::digest(name.as_encoded_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let text = name.to_string_lossy();
    let room = MAX - 1 - len(&hash) - 2 * len(suffix);
    let keep = text
        .char_indices()
        .map(|(at, c)| at + c.len_utf8())
        .take_while(|&end| len(&text[..end]) <= room)
        .last()
        .unwrap_or(0);
    dest.with_file_name(format!("{}~{hash}{suffix}{suffix}", &text[..keep]))
}

/// Added to an entry's name for what decoded of it when its data is damaged
/// and the run goes on: see [`crate::session::skip_damaged`].
pub const DAMAGED_SUFFIX: &str = ".damaged";

/// Where what decoded of a damaged entry is saved: never at `dest` itself,
/// where it would pass for the entry.
pub fn damaged_path(dest: &Path) -> PathBuf {
    working_path(dest, DAMAGED_SUFFIX)
}

/// The list of its damaged entries that a run which went past any leaves in
/// the output folder: once the journal is gone, nothing else records an
/// entry nothing was saved of.
pub const DAMAGED_LIST: &str = "hatchzip-damaged-entries.txt";

/// What [`DAMAGED_LIST`] says for `journal`.
fn damaged_list(journal: &Journal) -> String {
    let archive = journal.parts.first().and_then(|(p, _)| p.file_name());
    let archive = archive.unwrap_or_default().to_string_lossy();
    let saved = journal.damaged.iter().filter(|d| d.saved > 0).count();
    let left = match (journal.keep, saved) {
        (true, _) => "The archive was kept and still holds every one of them as it was.",
        (false, 0) => {
            "Their data was removed from the archive with the rest, and nothing of them was saved."
        }
        (false, _) => {
            "Their data was removed from the archive with the rest, so what is listed as saved \
             here is all that is left of them."
        }
    };
    let mut text = format!(
        "Entries of {archive} that HatchZip did not extract whole (--skip-damaged).\n\
         Their data did not decode, twice in the same way. What decoded of an entry is saved \
         under its name plus {DAMAGED_SUFFIX}, never under its own name.\n{left}\n\n"
    );
    for d in &journal.damaged {
        text.push_str(&d.line());
        text.push('\n');
    }
    text
}

/// Leaves [`DAMAGED_LIST`] in `out` if `journal` records damaged entries,
/// and returns where. Nothing was at that name when the run was allowed to
/// go past damage, and nothing there is ever replaced: if the name is taken
/// by now, the list goes under the next free one with a number. A list that
/// is already there word for word is this extraction's own, from a run that
/// stopped before its journal was removed.
fn write_damaged_list(journal: &Journal, out: &Path) -> Result<Option<PathBuf>> {
    if journal.damaged.is_empty() {
        return Ok(None);
    }
    leave_list(&damaged_list(journal), out).map(Some)
}

/// Leaves `text` in `out` as [`DAMAGED_LIST`], or under the next free name
/// with a number; see [`write_damaged_list`]. Salvage leaves its list of
/// lost entries the same way.
pub(crate) fn leave_list(text: &str, out: &Path) -> Result<PathBuf> {
    let (stem, ext) = DAMAGED_LIST
        .rsplit_once('.')
        .unwrap_or((DAMAGED_LIST, "txt"));
    for n in 1..100 {
        let path = out.join(match n {
            1 => DAMAGED_LIST.to_string(),
            n => format!("{stem}-{n}.{ext}"),
        });
        match platform::create_new_no_follow(&path) {
            Ok(mut file) => {
                file.write_all(text.as_bytes())
                    .and_then(|()| file.sync_all())
                    .with_context(|| format!("writing {}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let ours = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
                    && fs::read(&path).is_ok_and(|there| there == text.as_bytes());
                if ours {
                    return Ok(path);
                }
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
    bail!(
        "every name from {DAMAGED_LIST} to {stem}-99.{ext} is taken in {}",
        out.display()
    )
}

/// [`write_damaged_list`] for a restore, which ends an extraction without
/// the list being what matters: where it cannot be written, there is none.
pub(crate) fn leave_damaged_list(journal: &Journal, out: &Path) -> Option<PathBuf> {
    write_damaged_list(journal, out).ok().flatten()
}

/// One failure [`Job::verify`] found: what to say about it, whether a run
/// that goes past damage gets past it, and the parts of a split set its
/// data lies in, when it is damage.
struct Unverified {
    why: String,
    damage: bool,
    parts: Option<archive::DamagedParts>,
}

/// Whether `e` says the archive's data is damaged, in any of the ways a
/// unit or a solid block extracted as a stream finds it.
fn damage_like(e: &anyhow::Error) -> bool {
    is_damage(e)
        || e.chain()
            .any(|c| c.is::<archive::WrongChecksum>() || c.is::<archive::WrongLength>())
}

/// What `e` says, and, where it is damage in a split set, the parts that
/// hold it, left out of the message so a front end can say it on its own.
pub fn damage_message(e: &anyhow::Error) -> (String, Option<archive::DamagedParts>) {
    let message = format!("{e:#}");
    match e.downcast_ref::<archive::DamagedParts>() {
        Some(parts) => (
            message.replacen(&format!("{parts}: "), "", 1),
            Some(parts.clone()),
        ),
        None => (message, None),
    }
}

/// Whether `e` says an entry's data is damaged, and nothing else.
pub fn is_damage(e: &anyhow::Error) -> bool {
    fault_of(e).is_some()
}

/// How the entry `e` is about is damaged, if that is what `e` says.
fn fault_of(e: &anyhow::Error) -> Option<Fault> {
    e.chain()
        .find_map(|c| c.downcast_ref::<DamagedData>())
        .map(|d| d.fault)
}

impl From<Fault> for Damage {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Checksum | Fault::UnitChecksum => Self::Checksum,
            Fault::Decode => Self::Decode,
        }
    }
}

/// One damaged entry of the unit being decoded: which of its entries, how
/// it failed, and what had come out of it by then. Two passes over a unit
/// that end with the same list failed at the same entries, in the same way,
/// after the same bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    index: usize,
    fault: Fault,
    bytes: u64,
    crc: u32,
}

impl Found {
    /// A link's target is read under a limit by one sink and whole by the
    /// other, so only a file's bytes are compared.
    fn of(index: usize, item: &Item, fault: Fault, tally: &Tally) -> Self {
        let (bytes, crc) = match item.kind {
            Kind::File => (tally.bytes, tally.sum()),
            _ => (0, 0),
        };
        Self {
            index,
            fault,
            bytes,
            crc,
        }
    }
}

/// How much is asked of a decoder at a time where damage is gone past. A
/// decoder that fails inside a read returns the failure and not what it had
/// decoded in that read, so with [`BUF_SIZE`] up to a megabyte in front of
/// the damage would be missing from what is saved. This keeps it to less
/// than a kilobyte.
const PIECE: usize = 1024;

/// What a failed read of an entry's data with `left` of its bytes still to
/// come says: damage only where [`archive::read_fault`] knows the failure
/// for that, and a decoder failure only before the read that would end the
/// entry. lzma-rust2 finds a damaged end of an LZMA2 chunk once it has put
/// the chunk's last bytes in the caller's buffer, and then returns the
/// failure in place of them, so in that read the entry may be whole and
/// what was decoded of it is lost all the same. 7-Zip writes such an entry
/// whole. Going past it would keep less, so the run stops there as it does
/// on any other error, with nothing cut.
///
/// That holds for a decoder that fails where the damage is. One that
/// decodes `ahead` ([`archive::Worker::decodes_ahead`]) fails in whatever
/// entry is being read when it finds the damage, which may lie in a later
/// entry, so how much of this one was left says nothing, and taking it into
/// account would call the same damage damaged or not by the timing of the
/// threads. Such a decoder only runs where damage is not gone past
/// ([`Run::threads`]), so the run stops all the same; a run that goes past
/// it decodes on one thread, which finds where it is.
fn read_damage(e: io::Error, proof: Option<Proof>, left: u64, ahead: bool) -> anyhow::Error {
    match proof.and_then(|proof| archive::read_fault(&e, proof)) {
        Some(Fault::Decode) if left <= PIECE as u64 && !ahead => e.into(),
        Some(fault) => DamagedData::of(e.into(), fault),
        None => e.into(),
    }
}

/// What [`fill`] read into its buffer, and how the reading ended.
struct Filled {
    len: usize,
    /// The data is over.
    ended: bool,
    /// A read failed, after `len` bytes that are good.
    failed: Option<io::Error>,
}

/// Reads `data` into `buf` in reads of at most `piece` bytes, until it is
/// full, the data ends or a read fails. With `piece` as long as `buf` it is
/// one read, as a sink does where it need not keep what came before a
/// failure. Two sinks reading the same data with the same `piece` ask the
/// decoder for the same bytes in the same order, so they meet a failure at
/// the same byte.
fn fill(data: &mut dyn Read, buf: &mut [u8], piece: usize) -> Filled {
    let mut filled = Filled {
        len: 0,
        ended: false,
        failed: None,
    };
    while filled.len < buf.len() {
        let end = (filled.len + piece).min(buf.len());
        match data.read(&mut buf[filled.len..end]) {
            Ok(0) => filled.ended = true,
            Ok(n) => filled.len += n,
            Err(e) => filled.failed = Some(e),
        }
        if filled.ended || filled.failed.is_some() || piece >= buf.len() {
            break;
        }
    }
    filled
}

/// Reads `data` into `buf` until [`GATHER`] bytes are there, the data ends
/// or a read fails. Every read is offered `room` bytes, whatever is in the
/// buffer already, so the decoder is asked exactly what it is asked when
/// each read is written before the next: [`fill`] with one read, again and
/// again. What the reads before a failed one returned is kept, as there.
/// `buf` holds `GATHER + room` bytes.
fn gather(data: &mut dyn Read, buf: &mut [u8], room: usize) -> Filled {
    let mut filled = Filled {
        len: 0,
        ended: false,
        failed: None,
    };
    while filled.len < GATHER && filled.failed.is_none() && !filled.ended {
        match data.read(&mut buf[filled.len..filled.len + room]) {
            Ok(0) => filled.ended = true,
            Ok(n) => filled.len += n,
            Err(e) => filled.failed = Some(e),
        }
    }
    filled
}

/// How much a sink has read of an entry, and the CRC-32 of it where that
/// is needed: for the read back, and for comparing two passes over a unit.
/// An extraction that does neither sums nothing, as before.
#[derive(Default)]
struct Tally {
    bytes: u64,
    crc: Option<crc32fast::Hasher>,
}

impl Tally {
    fn new(summed: bool) -> Self {
        Self {
            bytes: 0,
            crc: summed.then(crc32fast::Hasher::new),
        }
    }

    fn add(&mut self, data: &[u8]) {
        self.bytes += data.len() as u64;
        if let Some(crc) = &mut self.crc {
            crc.update(data);
        }
    }

    /// The CRC-32 so far, or 0 where none is taken.
    fn sum(&self) -> u32 {
        self.crc.clone().map_or(0, crc32fast::Hasher::finalize)
    }
}

/// What a sink returns once it has dealt with an entry whose decoder
/// failed: the rest of the unit cannot be decoded, and [`Run::extract_unit`]
/// takes it from there.
#[derive(Debug)]
struct Skipped;

pub(crate) fn is_skipped(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Skipped>())
}

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a damaged entry was saved as far as it decoded")
    }
}

impl std::error::Error for Skipped {}

/// Turns the part file of a damaged entry into `<name>.damaged`, holding
/// what decoded of it, and notes it for the journal. Nothing was at that
/// name when the run was allowed to save damaged entries, and nothing there
/// is ever replaced. With nothing decoded, no file is left. Returns how many
/// bytes were saved. `reread_from` is as in [`DamagedEntry::reread_from`].
fn keep_damaged(
    job: &Job,
    item: &Item,
    part: &Path,
    dest: &Path,
    fault: Fault,
    reread_from: u64,
) -> Result<u64> {
    let saved = fs::symlink_metadata(part)
        .with_context(|| format!("reading {}", part.display()))?
        .len();
    if saved == 0 {
        fs::remove_file(part).with_context(|| format!("removing {}", part.display()))?;
    } else {
        let kept = damaged_path(dest);
        if platform::SYNC_EACH_FILE {
            // The journal is about to say these bytes are on disk.
            platform::open_existing_no_follow(part)
                .and_then(|f| f.sync_all())
                .with_context(|| format!("flushing {}", part.display()))?;
        }
        platform::rename_no_replace(part, &kept).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                anyhow!(
                    "{} already exists, and HatchZip does not replace a file it did not create. \
                     Move it, then run the extraction again",
                    kept.display()
                )
            } else {
                anyhow::Error::new(e).context(format!("saving {}", kept.display()))
            }
        })?;
    }
    job.note_damaged(item, saved, fault.into(), reread_from);
    Ok(saved)
}

/// A decoding failure that reads like damage, met while part of the archive
/// could not be read: a volume that is gone, or a read the system failed.
/// Those bytes reach a decoder as zeros, which fail it exactly as damage
/// does, so nothing is known about the entry. It is a failed read, with or
/// without a run that goes past damage, and no longer says damage
/// ([`is_damage`]).
fn unreliable(e: anyhow::Error) -> anyhow::Error {
    anyhow!("{e:#}").context(
        "part of the archive could not be read while this entry was decoded, so this says \
         nothing about the entry itself, and nothing was saved as damaged. Check that the \
         archive, with every volume, is where it was and can be read, then run the command again",
    )
}

/// The second decoding of a unit failed as the one before did, but some of
/// what it read could not be read past the system's cache, so the failure
/// repeating proves nothing about the archive.
fn not_past_the_cache(what: &str) -> anyhow::Error {
    anyhow!(
        "{what} failed to decode twice in the same way, but the second time the archive could \
         not be read past the system's cache, which may still hold the wrong bytes of a bad \
         read, so this is not taken for damage and nothing was saved as damaged. Nothing was \
         cut. This happens on a network share and on FUSE or overlay file systems, Android's \
         shared storage among them: copy the archive to a local drive and run the command \
         there"
    )
}

/// The second decoding of a unit did not fail the way the one before did.
fn not_the_same(what: &str, clean: bool) -> anyhow::Error {
    let again = match clean {
        true => "decoded without a fault",
        false => "failed in another place or another way",
    };
    anyhow!(
        "{what} failed to decode, then {again} when it was decoded a second time, so the two \
         readings of the archive did not return the same bytes and nothing was saved as \
         damaged. Nothing was cut. Run the command again; if this keeps happening, the drive, \
         its connection or the computer's memory is unreliable"
    )
}

/// Creates the part file a new file is first written to. Whatever is
/// already at that name was not made by this run: a file there is someone
/// else's to keep, and a link there would send the data wherever it points.
/// Fresh runs refuse both before the archive is touched.
pub(crate) fn create_part(part: &Path) -> Result<File> {
    platform::create_new_no_follow(part).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            anyhow!(
                "{} already exists, and HatchZip does not replace a file it did not create. \
                 Move it, then run the extraction again",
                part.display()
            )
        } else {
            anyhow::Error::new(e).context(format!("creating {}", part.display()))
        }
    })
}

/// What a streamed file's resume point, and in a shared folder its entry,
/// say the file must hold before a run takes it back and writes on.
struct Taken<'a> {
    owned: Option<crate::ownership::Created>,
    /// How much of the file the point covers.
    written: u64,
    /// The point lies inside this file, so the run that journaled it had
    /// created its part file, even where it covers none of it yet.
    resumed: bool,
    /// CRC-32 of those bytes, compared before anything after them is cut
    /// off. `None` when the run does not read its files back.
    head: Option<u32>,
    /// The entry's size and CRC-32, which the format may not record.
    size: u64,
    crc: Option<u32>,
    /// [`Job::shared`]: whatever is under the file's real name may be the
    /// person's.
    shared: bool,
    stop: &'a AtomicBool,
}

/// Opens a streamed file's part file positioned at `written`, cutting off
/// anything written after that point.
fn open_part(dest: &Path, part: &Path, at: &Taken) -> Result<File> {
    let written = at.written;
    // With nothing of it claimed, a file that is not there at all is begun
    // as any other: nothing of it is lost.
    let nothing_there =
        || fs::symlink_metadata(part).is_err() && fs::symlink_metadata(dest).is_err();
    if written == 0 && (!at.resumed || nothing_there()) {
        return match at.owned {
            Some(record) => record.open(part),
            None => create_part(part),
        };
    }
    let mut checked = false;
    if fs::symlink_metadata(part).is_err()
        && let Ok(meta) = fs::symlink_metadata(dest)
    {
        // The previous run finished the file and renamed it, then stopped
        // before committing. The point it journaled still holds, if what is
        // there now is that file.
        if let Some(record) = at.owned {
            record.at(dest)?;
        }
        let mut compared = None;
        // The mode to put back if the file is not taken back after all.
        let mut had = None;
        if at.shared && at.owned.is_none() {
            compared = Some(finished_here(dest, &meta, at)?);
            checked = true;
        } else if let Some(head) = at.head {
            // A finished file already has its mode from the archive, which
            // may not let its owner read it. The run gives the owner access
            // back below anyway; reading the start comes first, so it is
            // done here, without following a link.
            if meta.is_file() {
                had = platform::unlock_file_no_follow(dest)
                    .with_context(|| format!("reopening {}", dest.display()))?;
            }
            checked = true;
            let read = platform::open_read_no_follow(dest)
                .map_err(anyhow::Error::from)
                .and_then(|mut file| check_head(dest, &mut file, head, at, false));
            if let Err(e) = read {
                return Err(relock(dest, had, e));
            }
        }
        swap_before_take(dest);
        let moved = if let Some(record) = at.owned {
            record.at(dest)?;
            platform::rename_no_replace(dest, part)
        } else {
            fs::rename(dest, part)
        };
        if let Err(e) = moved {
            let e = anyhow::Error::from(e).context(format!("reopening {}", dest.display()));
            return Err(relock(dest, had, e));
        }
        if let Some(compared) = compared {
            taken_as_compared(dest, part, &compared)?;
        }
    }
    // A file that was finished, or failed its read back at the commit,
    // already has its mode from the archive, which may not let its owner
    // write. Finishing it sets the mode again.
    if let Some(record) = at.owned {
        record.at(part)?;
    }
    if fs::symlink_metadata(part).is_ok_and(|m| m.is_file()) {
        platform::unlock_file(part).with_context(|| format!("reopening {}", part.display()))?;
    }
    let mut file = match platform::open_existing_no_follow(part) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!(
            "{} is missing, and the archive data it was extracted from is already released, so \
             this file cannot be completed",
            part.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("reopening {}", part.display())),
    };
    if let Some(record) = at.owned {
        record.check(part, &platform::file_identity(&file)?)?;
    }
    if file.metadata()?.len() < written {
        bail!(
            "{} is shorter than when its progress was saved; the extraction cannot continue",
            part.display()
        );
    }
    // Before the cut, so a file that is not as the run left it keeps
    // every byte it has.
    if let Some(head) = at.head.filter(|_| !checked) {
        check_head(part, &mut file, head, at, true)?;
    }
    file.set_len(written)?;
    file.seek(SeekFrom::Start(written))?;
    Ok(file)
}

/// Gives a finished file the mode `had` back, the one it had before it was
/// opened up to be read, when it is not taken back after all: a run that
/// stops or refuses here leaves it as the last run finished it.
fn relock(dest: &Path, had: Option<u32>, e: anyhow::Error) -> anyhow::Error {
    match had.map(|mode| platform::set_mode_no_follow(dest, mode)) {
        Some(Err(undo)) => e.context(format!(
            "and {} could not be given its mode back: {undo}",
            dest.display()
        )),
        _ => e,
    }
}

/// Whether the `at.written` bytes `file` starts with are the ones the point's
/// checksum describes.
fn check_head(path: &Path, file: &mut File, head: u32, at: &Taken, part: bool) -> Result<()> {
    let mut buf = vec![0; BUF_SIZE];
    match crc_of_start(file, at.written, &mut buf, at.stop) {
        Ok(crc) if crc == head => Ok(()),
        Ok(_) => {
            let way_out = if at.shared {
                ""
            } else {
                ". If it cannot be put back, running with HATCHZIP_NO_READ_BACK=1 set finishes \
                 the entry with the changed bytes left in it"
            };
            let named = if part { "" } else { " under that name" };
            bail!(
                "the {} bytes of it extracted so far are not as this extraction left them: \
                 another program changed the file, or the disk did not store it correctly. The \
                 archive data behind them is already released, so they cannot be extracted \
                 again, and nothing more was cut. Put the file back as it was at {}{named}, then \
                 run the same command again{way_out}",
                at.written,
                path.display()
            )
        }
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(e.into()),
        Err(e) => Err(e).context(format!(
            "reading the {} bytes of {} extracted so far",
            at.written,
            path.display()
        )),
    }
}

/// In a shared folder, the file under a streamed entry's real name is taken
/// back only if it is the one the run finished there: a regular file of
/// the entry's size whose bytes match the entry's checksum and the point's.
/// Anything else is the person's, since they may have put a file there
/// after the run renamed its own, and it is left exactly as it is.
///
/// Returns the identity of the file that was read, taken before the read,
/// so that what the rename takes can be compared with it: reading a large
/// file takes long enough for another one to be saved under its name.
fn finished_here(dest: &Path, meta: &fs::Metadata, at: &Taken) -> Result<platform::Identity> {
    let refuse = |why: &str| {
        anyhow!(
            "{} is not the file this restore finished there: {why}. It was left as it is. The \
             archive data that file was extracted from is already released, so it cannot be \
             extracted again: put the file back under that name as the restore left it, then \
             run the same command again",
            dest.display()
        )
    };
    if meta.is_dir() {
        return Err(refuse("a folder is there now"));
    }
    if !meta.is_file() {
        return Err(refuse("it is a link or a special file"));
    }
    if meta.len() != at.size {
        return Err(refuse(&format!(
            "it holds {} bytes where the archive's file holds {}",
            meta.len(),
            at.size
        )));
    }
    let (Some(head), Some(crc)) = (at.head, at.crc) else {
        // Only a tar entry records no checksum, and pack only writes ZIP,
        // so a shared run never gets here yet. Should one, no file can be
        // put back that this run could tell from another, so the message
        // asks for nothing it cannot check.
        bail!(
            "{} cannot be taken back: the archive records no checksum, so this restore cannot \
             tell whether the file there now is the one it finished. It was left as it is, and \
             the archive data it was extracted from is already released. Keep the file if it \
             is yours, move it elsewhere, and extract what is left of the archive with \
             `hatchzip extract`",
            dest.display()
        );
    };
    let before = platform::meta_identity(dest, meta)
        .with_context(|| format!("reading {}", dest.display()))?;
    let mut file = platform::open_read_no_follow(dest)
        .with_context(|| format!("reading {}", dest.display()))?;
    // The name may have been given to another file since `meta` was read.
    let opened =
        platform::file_identity(&file).with_context(|| format!("reading {}", dest.display()))?;
    if !same_file(&opened, &before) {
        return Err(refuse("it was replaced while this restore looked at it"));
    }
    let mut buf = vec![0; BUF_SIZE];
    let start = crc_of_start(&mut file, at.written, &mut buf, at.stop)?;
    let mut whole = crc32fast::Hasher::new_with_initial(start);
    loop {
        if at.stop.load(Ordering::Relaxed) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        match platform::read_back_read(&mut file, &mut buf) {
            Ok(0) => break,
            Ok(n) => whole.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context(format!("reading {}", dest.display())),
        }
    }
    if start != head || whole.finalize() != crc {
        return Err(refuse("its bytes are not the archive's"));
    }
    Ok(before)
}

/// Whether two identities are of the same file, unchanged. The change time
/// is left out: a rename sets it.
fn same_file(a: &platform::Identity, b: &platform::Identity) -> bool {
    (a.file, a.volume, a.size, a.mtime) == (b.file, b.volume, b.size, b.mtime)
}

/// After [`finished_here`] compared the file at `dest` and the run renamed
/// what was there to `part`: whether that was the file compared. If
/// another one was saved under the name meanwhile, it goes back under its
/// name, untouched, and the run stops.
fn taken_as_compared(dest: &Path, part: &Path, compared: &platform::Identity) -> Result<()> {
    let taken =
        platform::path_identity(part).with_context(|| format!("reading {}", part.display()))?;
    if same_file(&taken, compared) {
        return Ok(());
    }
    match platform::rename_no_replace(part, dest) {
        Ok(()) => bail!(
            "{} was replaced by another file while this restore compared it with the archive. \
             That file was left as it is. The file the restore finished there is no longer \
             under that name, and the archive data it was extracted from is already released: \
             put it back under that name as the restore left it, then run the same command \
             again",
            dest.display()
        ),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
            "{} was replaced by another file while this restore compared it with the archive, \
             and yet another file appeared under that name before the one that replaced it \
             could be put back. Both were left as they are, unchanged: the one that replaced it \
             is now {}. Move {} to a name of your choice before running the same command again, \
             since the next run takes a file by that name for its own",
            dest.display(),
            part.display(),
            part.display()
        ),
        Err(e) => Err(e).with_context(|| {
            format!(
                "{} was replaced by another file while this restore compared it with the \
                 archive, and it could not be put back from {}, where it is now unchanged",
                dest.display(),
                part.display()
            )
        }),
    }
}

/// Lets the test suite save another file under a streamed entry's name
/// after a shared restore compared the one there and before it takes it
/// back: `HATCHZIP_SWAP_BEFORE_TAKE=<file name>` renames `<file name>.theirs`
/// from the same folder over it. Once, and in debug builds only.
fn swap_before_take(dest: &Path) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if !cfg!(debug_assertions) {
        return;
    }
    let named = std::env::var_os("HATCHZIP_SWAP_BEFORE_TAKE");
    if named.is_some()
        && named.as_deref() == dest.file_name()
        && !DONE.swap(true, Ordering::Relaxed)
    {
        let mut theirs = dest.as_os_str().to_owned();
        theirs.push(".theirs");
        let _ = fs::rename(theirs, dest);
    }
}

/// A streamed entry saved as damaged, in a run that stopped before its
/// commit, goes back to being the part file its resume point describes.
fn take_back_damaged(dest: &Path, part: &Path) -> Result<()> {
    let damaged = damaged_path(dest);
    let there = |p: &Path| fs::symlink_metadata(p).is_ok();
    if !there(part) && !there(dest) && there(&damaged) {
        fs::rename(&damaged, part).with_context(|| format!("reopening {}", damaged.display()))?;
    }
    Ok(())
}

/// A file of a compressed tar being written to its part file.
struct OpenFile {
    item: Item,
    dest: PathBuf,
    part: PathBuf,
    file: File,
    image: Option<crate::sparse::Image>,
    written: u64,
    /// Where the stretch not yet read back begins, and its checksum so far,
    /// when the run reads its files back.
    unread: Option<(u64, crc32fast::Hasher)>,
}

impl OpenFile {
    /// The stretch written since the last resume point, for the read back.
    fn unread(&self, part: bool) -> Option<Written> {
        unread_of(&self.item, self.written, self.unread.as_ref(), part)
    }

    /// Gives the finished file its metadata and its real name. `flush` is
    /// as in [`place`]. A file only staged here is durable once
    /// `platform::sync_batch` has run for `out`, which every point and
    /// commit does before the journal claims the file.
    fn finish(self, job: &Job, out: &Path, flush: bool) -> Result<()> {
        if self.written != self.item.size {
            bail!("it is smaller than the archive records");
        }
        platform::give_back_ahead(&self.file)?;
        job.mark.give(&self.file, &self.part);
        if let Some(t) = self.item.mtime {
            self.file.set_modified(t)?;
        }
        platform::apply_mode(&self.file, self.item.mode)?;
        let defer = platform::defers_flush(self.item.mode);
        if platform::SYNC_EACH_FILE && !defer {
            platform::stage_file(&self.file, out)?;
        }
        drop(self.file);
        // A deferred flush reopens the file by its new name, which flushes
        // that name as well.
        job.check_created(&self.item, &self.part)?;
        place(&self.part, &self.dest, job.shared, flush && !defer)?;
        if defer {
            job.defer_flush(&self.item, &self.dest);
        }
        Ok(())
    }
}

/// The stretch of `item`'s file written since the last resume point, up to
/// `written`, for the read back.
fn unread_of(
    item: &Item,
    written: u64,
    unread: Option<&(u64, crc32fast::Hasher)>,
    part: bool,
) -> Option<Written> {
    let (from, crc) = unread?;
    Some(Written {
        path: item.path.clone(),
        at: if part { At::Part } else { At::Final },
        from: *from,
        len: written,
        crc: crc.clone().finalize(),
        // A tar's resume point holds no checksum of the open file.
        head: None,
        unreadable: !part && owner_cannot_read(item),
    })
}

/// A file a stream hands to a writer thread ([`crate::writers`]), as
/// [`OpenFile`] is one this thread writes. Only a file the stream begins
/// goes there; one a resumed run takes back stays with [`OpenFile`].
struct Pooled<'p> {
    item: Item,
    part: PathBuf,
    dest: PathBuf,
    written: u64,
    unread: Option<(u64, crc32fast::Hasher)>,
    handle: writers::Handle<'p>,
}

/// The file a stream is writing.
enum Open<'p> {
    Here(OpenFile),
    Pooled(Pooled<'p>),
}

impl Open<'_> {
    fn item(&self) -> &Item {
        match self {
            Open::Here(f) => &f.item,
            Open::Pooled(f) => &f.item,
        }
    }

    fn part(&self) -> &Path {
        match self {
            Open::Here(f) => &f.part,
            Open::Pooled(f) => &f.part,
        }
    }

    fn unread(&self, part: bool) -> Option<Written> {
        match self {
            Open::Here(f) => f.unread(part),
            Open::Pooled(f) => unread_of(&f.item, f.written, f.unread.as_ref(), part),
        }
    }

    /// Starts the stretch the next resume point reads back.
    fn claimed(&mut self) {
        let (written, unread) = match self {
            Open::Here(f) => {
                if let Some(image) = &mut f.image {
                    image.claimed();
                }
                (f.written, &mut f.unread)
            }
            Open::Pooled(f) => (f.written, &mut f.unread),
        };
        if unread.is_some() {
            *unread = Some((written, crc32fast::Hasher::new()));
        }
    }
}

/// Whether two files hold the same bytes, read in chunks so a big target
/// is not held in memory: the copy fallback for hard links makes a file
/// that is the run's own without sharing its index.
pub(crate) fn same_content(a: &Path, b: &Path) -> bool {
    holds_start_of(a, b, true)
}

/// Whether the file at `a` holds the first bytes of the one at `b`, or with
/// `whole`, all of them and nothing more.
fn holds_start_of(a: &Path, b: &Path, whole: bool) -> bool {
    use std::io::Read;

    let (mut fa, mut fb) = match (fs::File::open(a), fs::File::open(b)) {
        (Ok(a), Ok(b)) => (a, b),
        _ => return false,
    };
    let (la, lb) = match (fa.metadata(), fb.metadata()) {
        (Ok(a), Ok(b)) => (a.len(), b.len()),
        _ => return false,
    };
    if la > lb || (whole && la != lb) {
        return false;
    }
    // A short read is not a difference: both buffers are filled before
    // they are compared.
    fn fill(f: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            match f.read(&mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
    let (mut ba, mut bb) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let Ok(na) = fill(&mut fa, &mut ba) else {
            return false;
        };
        // As much of `b` as `a` gave, so `b` may go on past `a`'s end.
        let Ok(nb) = fill(&mut fb, &mut bb[..na]) else {
            return false;
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return !whole || fill(&mut fb, &mut bb[..1]).is_ok_and(|n| n == 0);
        }
    }
}

/// Copies in 1 MiB reads: `io::copy` reads 8 KiB at a time on some systems,
/// slow for a large file on the FAT32 and exFAT drives that need the copy.
fn copy_in_chunks(from: &mut File, to: &mut File) -> io::Result<()> {
    let mut buf = vec![0; 1 << 20];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The output just before `written`, which a deflate stream may refer back
/// to. It is on disk, flushed before the point was journaled, so the
/// journal doesn't have to carry it.
fn read_window(file: &mut File, written: u64) -> Result<Vec<u8>> {
    let n = written.min(resumable::WINDOW as u64);
    let mut window = vec![0; n as usize];
    file.seek(SeekFrom::Start(written - n))?;
    file.read_exact(&mut window)?;
    file.seek(SeekFrom::Start(written))?;
    Ok(window)
}

/// The operation in progress, even when no decoded bytes are arriving.
/// Decoders and writers can run concurrently within a batch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    #[default]
    Preparing,
    CheckingStream,
    DecodingAndWriting,
    Flushing,
    CheckingFiles,
    ReadingBack,
    SavingProgress,
    RollingBack,
    FreeingSpace,
    MakingLinks,
    SettingFolders,
    Finishing,
}

/// Only the coordinator changes this, at batch and resume boundaries. A
/// slow display must never hold the lock while drawing or writing to a pipe.
#[derive(Clone, Default)]
pub struct ActivityMonitor(Arc<Mutex<Activity>>);

impl ActivityMonitor {
    pub fn current(&self) -> Activity {
        *self.0.lock().unwrap()
    }

    fn set(&self, activity: Activity) {
        *self.0.lock().unwrap() = activity;
    }
}

pub struct Progress {
    pub on_bytes: Box<dyn Fn(u64) + Sync>,
    pub on_commit: Box<dyn Fn(u64) + Sync>,
}

pub enum Outcome {
    Finished(Finished),
    Paused,
}

/// A symbolic link whose verbatim target refers to a path that was renamed
/// during extraction, so the link may no longer resolve to its intended entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamedSymlink {
    /// Path of the extracted symbolic link, relative to the output folder.
    pub path: PathBuf,
    /// The verbatim target written into the symbolic link.
    pub target: PathBuf,
}

/// How a completed extraction ended.
pub struct Finished {
    /// Files left at archive volume paths because they no longer matched.
    pub volumes_left: Vec<PathBuf>,
    /// For the person, if the folders could not be set.
    pub warning: Option<String>,
    /// The entries that were damaged in the archive, which runs allowed to
    /// ([`crate::session::skip_damaged`]) saved as far as they decoded
    /// instead of stopping. Their archive bytes went with the rest, so an
    /// extraction with any did not give back everything the archive listed.
    pub damaged: Vec<DamagedEntry>,
    /// Where the list of them was left, in the output folder
    /// ([`DAMAGED_LIST`]). `None` with entries in `damaged` means it could
    /// not be written, which `warning` then says.
    pub list: Option<PathBuf>,
    /// The archive's copies that were renamed to sit beside a file of the
    /// person's at their path ("Keep both").
    pub beside: Vec<replace::Beside>,
    /// Symbolic links whose verbatim target still refers to a path that was
    /// renamed during extraction.
    pub renamed_symlinks: Vec<RenamedSymlink>,
}

/// Resolves a relative symlink `target` from `dir` (both relative to the
/// archive root) lexically, returning `None` for absolute targets, targets
/// that escape above the archive root, or targets resolving to the root.
fn resolve_rel_target(dir: &Path, target: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut parts: Vec<std::ffi::OsString> = dir
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    for c in target.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_os_string()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.into_iter().collect())
}

/// Symbolic links in `journal` whose verbatim target refers to a path that was
/// renamed (including through a renamed ancestor folder), so the link on disk
/// no longer resolves to where that entry was extracted.
fn renamed_symlinks(journal: &Journal) -> Vec<RenamedSymlink> {
    if journal.renamed.is_empty() {
        return Vec::new();
    }
    let Ok(renames) = Renames::recorded(&journal.renamed) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for l in as_made(&journal.links) {
        if l.kind != LinkKind::Symbolic {
            continue;
        }
        if journal
            .replace
            .as_ref()
            .is_some_and(|r| r.keep.iter().any(|p| p == &l.path))
        {
            continue;
        }
        let orig_link = renames.original(&l.path);
        let orig_dir = orig_link.parent().unwrap_or(Path::new(""));
        let new_dir = l.path.parent().unwrap_or(Path::new(""));
        let Some(orig_resolved) = resolve_rel_target(orig_dir, &l.target) else {
            continue;
        };
        let expected = renames.path(&orig_resolved);
        let Some(actual) = resolve_rel_target(new_dir, &l.target) else {
            continue;
        };
        if actual.as_path() != expected.as_ref() {
            found.push(RenamedSymlink {
                path: l.path,
                target: l.target,
            });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.target.cmp(&b.target)));
    found
}

impl Finished {
    /// Adds that these volumes were not the run's to delete.
    fn leave(&mut self, volumes: Vec<PathBuf>) {
        self.volumes_left = volumes;
        let left = archive::rar_volumes::left_in_place(&self.volumes_left);
        self.warning = download_mark::join(self.warning.take(), left);
    }

    /// Called once everything else is done and before the journal goes, so
    /// a run stopped in between writes the list again.
    fn of(
        journal: &Journal,
        warning: Option<String>,
        out: &Path,
        beside: Vec<replace::Beside>,
        renamed_symlinks: Vec<RenamedSymlink>,
    ) -> Self {
        let (list, failed) = match write_damaged_list(journal, out) {
            Ok(list) => (list, None),
            // Every file is safe by now, so this stops nothing.
            Err(e) => (
                None,
                Some(format!(
                    "the list of the damaged entries could not be saved in the output folder: {e:#}"
                )),
            ),
        };
        let warning = match (warning, failed) {
            (Some(a), Some(b)) => Some(format!("{a}. Also, {b}")),
            (a, b) => a.or(b),
        };
        Self {
            volumes_left: Vec::new(),
            warning,
            damaged: journal.damaged.clone(),
            list,
            beside,
            renamed_symlinks,
        }
    }

    /// Everything here as one text, for a front end that shows a warning
    /// and nothing more specific. One that lists the damaged entries itself
    /// shows `warning` instead.
    pub fn notice(&self) -> Option<String> {
        let Some(one) = self.damaged.first() else {
            return self.warning.clone();
        };
        let path = one.path.display();
        let saved = self.damaged.iter().filter(|d| d.saved > 0).count();
        let mut text = match (self.damaged.len(), saved) {
            (1, 0) => format!(
                "'{path}' is damaged in the archive and was not extracted: nothing of it could \
                 be decoded"
            ),
            (1, _) => format!(
                "'{path}' is damaged in the archive and was not extracted whole: what decoded of \
                 it is saved as '{}'",
                damaged_path(&one.path).display()
            ),
            (n, 0) => format!(
                "{n} entries are damaged in the archive and were not extracted, '{path}' among \
                 them: nothing of them could be decoded"
            ),
            (n, saved) => format!(
                "{n} entries are damaged in the archive and were not extracted whole, '{path}' \
                 among them: what decoded of {saved} of them is saved under the entry's name \
                 plus {DAMAGED_SUFFIX}"
            ),
        };
        if let Some(w) = &self.warning {
            text.push_str(". ");
            text.push_str(w);
        }
        Some(text)
    }
}

pub struct Run<'a> {
    pub job: Job,
    pub journal: Journal,
    pub paths: Paths,
    pub stop: &'a AtomicBool,
    pub progress: Progress,
    /// Free space the run must never eat into.
    pub keep_free: u64,
}

/// The part of a streamed file written since its last resume point, which
/// is all of it the archive still holds: where it begins, the file's length
/// now, the CRC-32 of the bytes between, and of the bytes before.
#[derive(Default)]
struct Stretch {
    from: u64,
    len: u64,
    crc: crc32fast::Hasher,
    head: u32,
}

impl Stretch {
    fn after(point: &Resume) -> Self {
        Self {
            from: point.written,
            len: point.written,
            crc: crc32fast::Hasher::new(),
            head: point.crc,
        }
    }

    /// What is to be read back of it, at `at`.
    fn written(&self, item: &Item, at: At, unreadable: bool) -> Written {
        Written {
            path: item.path.clone(),
            at,
            from: self.from,
            len: self.len,
            crc: self.crc.clone().finalize(),
            head: (self.from > 0).then_some(self.head),
            unreadable,
        }
    }
}

impl Run<'_> {
    pub fn execute(mut self) -> Result<Outcome> {
        if self.job.storage.selected_volumes() != self.journal.selected_volumes()
            || (!self.journal.keep
                && self.job.storage.volume_bindings() != self.journal.volume_bindings()?.as_deref())
        {
            bail!("The selected volumes do not match this extraction. Nothing was modified");
        }
        self.job.refresh_rar_ids(&mut self.journal);
        if let Some(before) = self.journal.rar_point()
            && let Some(solid) = self.job.solid_of(0)
        {
            solid.finish_punches(before)?;
        }
        let out = self.journal.output.clone();
        let created: Vec<PathBuf> = out
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty() && fs::symlink_metadata(dir).is_err())
            .map(Path::to_path_buf)
            .collect();
        fs::create_dir_all(&out)
            .with_context(|| format!("creating output folder {}", out.display()))?;
        if let Err(err) = flush_created_folders(&created) {
            for dir in &created {
                let _ = fs::remove_dir(dir);
            }
            return Err(err);
        }
        // On one NTFS or ReFS volume the journal save that follows each
        // rename flushes the same log; anywhere else each rename is flushed.
        let flush_names = names_need_flush(&self.paths, &out);

        // Keeping the archive frees nothing, which is exactly the case of an
        // output on another disk: nothing is streamed or punched.
        if self.job.only.is_some() && !self.journal.keep {
            bail!(
                "only some entries are selected, which are extracted only while the archive is \
                 kept. Nothing was modified"
            );
        }
        // A selected set commits whole units across drives. The first
        // volume's punching support says nothing about the others.
        let reclaims = !self.journal.keep
            && !self.job.storage.selected_volumes()
            && self.job.storage.on_filesystem_of(&out);
        if self.journal.keep {
            self.job.storage.protect();
        }
        if let Some(r) = self.journal.replace.as_mut()
            && !r.moved
        {
            // Cache the temporary journal reservation while the collisions
            // are still visible, even when the caller skipped the space plan.
            self.job.journal_bound(&out);
            replace::set_aside(&self.job, &out, flush_names, r.merge.then_some(&r.both))?;
            r.moved = true;
            self.journal.save(&self.paths)?;
            self.job.started = true;
            crash_point("after-set-aside");
        }
        // Use the shared writer for every merge, including streamed and
        // pooled files. Its exclusive rename also prevents a full-disk retry
        // from taking back names that someone else may now own.
        if self.journal.replace.as_ref().is_some_and(|r| r.merge) {
            self.job.share();
            self.job.plan_merge();
            self.journal.staging.clear();
        }
        let mut next = 0;
        let mut one_at_a_time = false;
        while next < self.job.units.len() {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(Outcome::Paused);
            }
            self.job.activity.set(Activity::Preparing);
            self.job.mark_gaps();
            if let Some(solid) = self.solid_now(next, reclaims, &out)? {
                let what = describe(std::slice::from_ref(&self.job.units[next]));
                let from = self.job.resumed(next);
                // A run that frees the archive may walk the stream with
                // another decoder, whose state can be saved where the
                // other's cannot (inside a zstd frame), in both passes.
                let freeing = reclaims && self.job.punch_support().is_some();
                let walk_of = |from| match freeing {
                    true => solid.walk_freeing(from),
                    false => solid.walk(from),
                };
                let verified = match freeing {
                    true => solid.verified_freeing(),
                    false => solid.verified(),
                };
                // Before the first byte of it is freed, every checksum the
                // walk will meet has to pass. Damage stops the run here,
                // with this unit still whole from its point on.
                if !verified {
                    self.job.activity.set(Activity::CheckingStream);
                    let checked = walk_of(from).and_then(|w| self.verify_stream(w));
                    let checked = checked.map_err(|e| {
                        let e = self.job.locate_damage(&self.job.units[next], e);
                        self.not_written(self.unskipped(next, e), &what)
                    });
                    if !checked? {
                        return Ok(Outcome::Paused);
                    }
                }
                self.job.activity.set(Activity::DecodingAndWriting);
                let walk = walk_of(from)?;
                // The writers count progress, and the stream needs `self`
                // whole: the counter is lent to both for the stream.
                let on_bytes = std::mem::replace(&mut self.progress.on_bytes, Box::new(|_| {}));
                let width = self.stream_writers(next, &out);
                let extracted = match width {
                    0 => self.stream_solid(next, walk, reclaims, &out, None, &*on_bytes),
                    _ => writers::run(
                        width,
                        self.job.unflushed(),
                        self.job.mark(),
                        &*on_bytes,
                        |pool| {
                            self.stream_solid(next, walk, reclaims, &out, Some(pool), &*on_bytes)
                        },
                    ),
                };
                self.progress.on_bytes = on_bytes;
                let extracted = extracted.map_err(|e| {
                    let e = self.job.locate_damage(&self.job.units[next], e);
                    self.not_written(self.unskipped(next, e), &what)
                });
                let Some(extracted) = extracted? else {
                    return Ok(Outcome::Paused);
                };
                if !self.commit(next, next + 1, extracted, true, &out)? {
                    return Ok(Outcome::Paused);
                }
                next += 1;
                continue;
            }
            if let Some(stream) = self.stream_now(next, reclaims, &out)? {
                let what = describe(std::slice::from_ref(&self.job.units[next]));
                self.job.activity.set(Activity::DecodingAndWriting);
                let extracted = self
                    .stream_unit(next, &stream, &out)
                    .map_err(|e| self.job.locate_damage(&self.job.units[next], e));
                let Some(extracted) = extracted.map_err(|e| self.not_written(e, &what))? else {
                    return Ok(Outcome::Paused);
                };
                if !self.commit(next, next + 1, extracted, false, &out)? {
                    return Ok(Outcome::Paused);
                }
                next += 1;
                continue;
            }
            let end = self
                .next_batch(next, &out, reclaims)
                .map_err(|e| self.say_shared(e))?;
            // The space check plans one unit at a time. A disk can give
            // writes less room than it reports free (APFS holds some back),
            // so after a batch of several fills it the run goes on as
            // planned instead of stopping at the same batch on every run.
            let end = if one_at_a_time { next + 1 } else { end };
            if self.job.merging {
                let files = self.job.units[next..end]
                    .iter()
                    .flat_map(|u| &u.items)
                    .filter(|i| {
                        i.kind == Kind::File
                            && self.job.selection().is_none_or(|only| picks(only, &i.path))
                    })
                    .map(|i| (i.path.clone(), i.size))
                    .collect::<Vec<_>>();
                self.prepare_merge(files.into_iter())?;
            }
            let batch = &self.job.units[next..end];
            let what = describe(batch);

            // In a shared folder only the part files are known to be the
            // run's, so a batch there is never taken back: it stops as any
            // full disk does.
            let retry = end - next > 1 && !self.job.shared;
            let lowest = batch.last().expect("batches are never empty").start;
            self.job.activity.set(Activity::DecodingAndWriting);
            self.job
                .storage
                .read_ahead(lowest, self.journal.committed_len);
            let extracted = match self.extract_batch(batch, &out) {
                Err(e) if retry && is_disk_full(&e) && self.drop_batch(next, end, &out) => {
                    one_at_a_time = true;
                    continue;
                }
                extracted => extracted,
            };
            let Some(extracted) = extracted.map_err(|e| self.not_written(e, &what))? else {
                return Ok(Outcome::Paused);
            };
            match self.commit(next, end, extracted, false, &out) {
                Ok(true) => {}
                Ok(false) => return Ok(Outcome::Paused),
                // Nothing of the batch is claimed and the archive is whole:
                // its files go, to make room for the journal.
                Err(e) if retry && journal_full(&e) && self.drop_batch(next, end, &out) => {
                    one_at_a_time = true;
                    continue;
                }
                Err(e) => return Err(e),
            }
            next = end;
        }

        Ok(Outcome::Finished(self.finish(&out)?))
    }

    /// Decodes `unit` into `sink`. In a run that may, an entry whose data is
    /// damaged does not fail the batch: the sink saved what decoded of it
    /// (see [`DiskSink::past`]). After an entry that only fails its
    /// checksum the unit is decoded on, and every later entry is judged by
    /// its own checksum. After one the decoder failed at nothing more comes
    /// out of the unit, and what it holds after that entry is noted as lost.
    ///
    /// Before any of that stands, the unit is decoded a second time, writing
    /// nothing, and has to fail at the same entries, in the same way, after
    /// the same bytes. That catches a fault that does not repeat on a second
    /// read, including one the system's cache kept: the second pass reads
    /// from the disk ([`Reads::from_disk`]), and where some of it could not
    /// ([`Reads::cache_answered`]) the entry is not taken for damaged. It
    /// does not catch a drive that returns the same wrong bytes every time.
    fn extract_unit(
        &self,
        worker: &mut dyn Worker,
        unit: &Unit,
        sink: &mut DiskSink,
    ) -> Result<()> {
        let whole = self.job.decodable(unit);
        let proof = self.job.format.damage_proof(unit);
        sink.watch.begin(proof, worker.decodes_ahead(whole));
        let ended = match worker.extract(whole, sink) {
            Ok(()) => false,
            Err(e) if is_skipped(&e) => true,
            Err(e) => {
                // Whatever was saved of this unit's entries before the
                // failure goes with the batch, which is not committed.
                self.job.forget_damaged(whole, sink.out);
                return Err(e);
            }
        };
        if sink.watch.found.is_empty() {
            return Ok(());
        }
        let mut again = VerifySink {
            on_bytes: &|_| {},
            stop: Some(self.stop),
            buf: vec![0; BUF_SIZE],
            proof,
            handed: 0,
            found: Some(Vec::new()),
            ahead: worker.decodes_ahead(whole),
        };
        let what = match whole.items.as_slice() {
            [one] => format!("'{}'", one.path.display()),
            items => format!("a block of {} entries", items.len()),
        };
        // From the disk: a bad read the system's cache kept would answer
        // a second read through it with the same wrong bytes.
        let reads = self.job.storage.reads();
        let answered = reads.cache_answered();
        let disk = reads.from_disk();
        let second = worker.extract(whole, &mut again);
        drop(disk);
        let cached = reads.cache_answered() != answered;
        let confirmed = match second {
            Err(e) if !is_skipped(&e) => Err(e),
            _ if !sink.watch.trusted() => Err(unreliable(anyhow!("{what} failed to decode"))),
            _ => {
                let seen: Vec<Found> = again.found.into_iter().flatten().map(|f| f.0).collect();
                match (seen == sink.watch.found, cached) {
                    (true, false) => Ok(()),
                    (true, true) => Err(not_past_the_cache(&what)),
                    (false, _) => Err(not_the_same(&what, seen.is_empty())),
                }
            }
        };
        if let Err(e) = confirmed {
            self.job.forget_damaged(whole, sink.out);
            return Err(e);
        }
        if !ended {
            return Ok(());
        }
        let selected = |i: &&Item| self.job.selection().is_none_or(|o| picks(o, &i.path));
        let after = whole.items.iter().enumerate().skip(sink.watch.handed);
        for (index, item) in after.filter(|(_, i)| selected(i)) {
            match (&item.kind, item.size) {
                // Folders and empty files have no data to lose.
                (Kind::Dir, _) | (Kind::File, 0) => sink
                    .write(index, item, &mut io::empty())
                    .with_context(|| format!("extracting '{}'", item.path.display()))?,
                _ => self.job.note_damaged(item, 0, Damage::AfterDamage, 0),
            }
        }
        Ok(())
    }

    /// How many threads a worker may decode one unit of a batch of `units`
    /// on. A run that goes past damage decodes each unit on one: a decoder
    /// spread over several reports a failure as soon as any of them meets
    /// it, which can be before the entries in front of the damage are out,
    /// and not at the same byte twice.
    fn threads(&self, units: usize) -> u32 {
        match self.job.skip {
            true => 1,
            false => threads_per_unit(units),
        }
    }

    /// The free space on the output's disk the run may fill: what is free,
    /// less `--keep-free`, and less the room the next journal save's
    /// temporary copy takes beside the journal, which the plan counted
    /// ([`Job::side_files`]). A unit that took that room would leave the
    /// batch unclaimed for want of a journal.
    fn room(&self, out: &Path) -> Result<u64> {
        Ok(fsutil::available_space(out)?
            .saturating_sub(self.keep_free)
            .saturating_sub(self.journal_room(out)))
    }

    /// See [`Run::room`].
    fn journal_room(&self, out: &Path) -> u64 {
        let alloc = Alloc::of(out);
        alloc
            .file(self.job.journal_bound(out).max(1))
            .saturating_add(ENTRY_RECORD)
    }

    /// Whether the files this run writes are read back before the archive
    /// bytes they came from are freed. A kept archive frees nothing, so it
    /// still holds whatever a file turns out not to.
    fn reads_back(&self) -> bool {
        !self.journal.keep && !no_read_back()
    }

    /// What a read back is told besides the file it reads.
    fn checking<'a>(&'a self, out: &'a Path) -> Checking<'a> {
        Checking {
            out,
            stop: self.stop,
            restorable: self.journal.resume.is_none(),
        }
    }

    /// An error from extracting `what`, before any commit: says so when the
    /// disk filled up or antivirus software refused a file.
    fn not_written(&self, e: anyhow::Error, what: &str) -> anyhow::Error {
        if !self.journal.shared
            && let Some(InTheWay(path)) = e.downcast_ref::<InTheWay>()
        {
            return anyhow!(
                "{} appeared during extraction and was left in place. Move it away and resume extraction",
                path.display()
            );
        }
        let e = self.say_shared(out_of_space(e, what));
        blocked(e, what, self.journal.resume.is_none())
    }

    /// A stop for want of space says so when a copy or a snapshot shares the
    /// archive's data: what the run freed is then still in use.
    fn say_shared(&self, mut e: anyhow::Error) -> anyhow::Error {
        if !self.journal.keep
            && let Some(stop) = e.downcast_mut::<NoRoom>()
        {
            stop.shared = self.job.storage.shared_with_others(&self.journal.output);
            if stop.shared.lasting > 0 {
                stop.message.push_str(
                    "\nA copy of the archive or a snapshot shares its data, so removing the \
                     archive does not free all of its space. Deleting the copy or the snapshot \
                     does.",
                );
            } else if stop.shared.snapshot > 0 {
                stop.message.push_str(
                    "\nA snapshot still holds the archive's data. The system normally deletes it \
                     by itself, and then its space is free.",
                );
            }
        }
        e
    }

    /// Commits `units[start..end]`, all extracted, and truncates the archive
    /// behind them. Returns `false` if a stop request interrupted the read
    /// back: nothing is claimed then, and the next run does the batch again.
    /// `streamed` says the batch is one unit extracted as a stream.
    fn commit(
        &mut self,
        start: usize,
        end: usize,
        extracted: Extracted,
        streamed: bool,
        out: &Path,
    ) -> Result<bool> {
        self.job.check_gaps()?;
        let Extracted {
            links,
            written,
            folders,
        } = extracted;
        let batch = &self.job.units[start..end];
        let damaged = self.job.take_found();
        // The journal must never claim a file that a power cut could still
        // take back, since its archive bytes are about to be truncated.
        self.job.activity.set(Activity::Flushing);
        self.job
            .flush_finished(out, self.journal.resume.is_none())?;
        if platform::SYNC_EACH_FILE {
            // Links are only recorded here and made at the end, so their
            // folders may not exist yet. A folder the batch created through
            // its files' paths was itself made inside another one, whose
            // entry for it must reach the disk too: a power cut would
            // otherwise lose the folder with every file the journal is
            // about to claim. Walk up to the output folder, as the
            // streaming points already do.
            let mut dirs: HashSet<PathBuf> = HashSet::new();
            // An entry lost to damage wrote nothing, so the folder it would
            // have gone into may not be there.
            let lost = |it: &&Item| damaged.iter().any(|d| d.saved == 0 && d.path == it.path);
            for it in batch
                .iter()
                .flat_map(|u| &u.items)
                .filter(|it| matches!(it.kind, Kind::File | Kind::Dir))
                // An entry for the output folder itself, as `bsdtar` writes
                // for `.`: walking up from it starts above that folder and
                // would go on to the root.
                .filter(|it| !it.path.as_os_str().is_empty())
                .filter(|it| !lost(it))
            {
                for parent in out.join(&it.path).ancestors().skip(1) {
                    dirs.insert(parent.to_path_buf());
                    if parent == out {
                        break;
                    }
                }
            }
            for d in &dirs {
                fsutil::stage_dir(d, out)?;
            }
        }
        // Last: where files and folders are only staged as they are
        // finished, this is what makes them durable.
        // A stream's resume points flushed what came before the last one.
        // A folder entry counts as well as its parent: one that is a mount
        // point gets its attributes on the mounted file system.
        let folders: Vec<PathBuf> = folders.unwrap_or_else(|| {
            let lost = |it: &&Item| damaged.iter().any(|d| d.saved == 0 && d.path == it.path);
            let all: BTreeSet<PathBuf> = batch
                .iter()
                .flat_map(|u| &u.items)
                .filter(|it| !lost(it))
                .filter_map(|it| {
                    let at = out.join(&it.path);
                    match it.kind {
                        Kind::File => Some(at.parent()?.to_path_buf()),
                        Kind::Dir => Some(at),
                        _ => None,
                    }
                })
                .filter(|dir| dir.starts_with(out))
                .collect();
            all.into_iter().collect()
        });
        // Where the journal's own full flush, after its new contents are
        // written and before its rename, drains the drive for the output
        // as well, the batch's would only come right before it: everything
        // above was staged, and the read back between looks at what the
        // system holds, which no flush changes. What the journal is about
        // to claim is still on the medium before the claim is. See
        // "Flushing a batch on macOS" in docs/how-it-works.md.
        let journal_dir = self.paths.journal.parent().unwrap_or(Path::new("."));
        if platform::full_flush_covers(journal_dir, out) {
            fsutil::stage_dir(out, out)?;
        } else {
            sync_written(out, folders.iter().map(PathBuf::as_path))?;
        }
        crash_point("after-extract");

        // Other programs on the computer, antivirus software above all, can
        // remove a file after it is written. Claiming one in the journal
        // would shorten the archive behind the only copy left.
        meddle_written(out, &written);
        // A damaged entry nothing was saved of left no file to look at.
        let lost: HashSet<&Path> = damaged
            .iter()
            .filter(|d| d.saved == 0)
            .map(|d| d.path.as_path())
            .collect();
        let files = || {
            let items = batch.iter().flat_map(|u| &u.items);
            items.filter(|i| i.kind == Kind::File && !lost.contains(i.path.as_path()))
        };
        // The read back below looks at every file it reads, so the batch is
        // only gone through here when it leaves one out: a kept archive is
        // not read back at all. A streamed unit with a resume point is
        // skipped: some of its archive is already freed, so some of its
        // output may have no other copy, and a rerun resumes past it.
        if self.journal.resume.is_none() && written.len() != files().count() {
            self.job.activity.set(Activity::CheckingFiles);
            // There the knob goes by the batch. Never both: twice would
            // undo a replacement.
            if written.is_empty() {
                for item in files() {
                    let saved = damaged.iter().any(|d| d.path == item.path);
                    match saved {
                        true => meddle(out, &damaged_path(&item.path)),
                        false => meddle(out, &item.path),
                    }
                }
            }
            verify_batch(batch, out, &damaged)?;
        }
        if self.journal.damaged.len() + damaged.len() > MAX_DAMAGED {
            bail!(
                "more than {MAX_DAMAGED} entries of this archive are damaged, more than HatchZip \
                 keeps track of, so the extraction stops here. Run `hatchzip restore` to get \
                 what is left back as an archive"
            );
        }
        // What this run wrote and has not read back yet: every file of an
        // ordinary batch, and of a streamed unit whatever came after its
        // last resume point, which is all of it the archive still holds.
        // This is the last step before the journal claims the batch and the
        // archive is cut behind it. Files that several threads wrote are
        // read by as many; a stream, or a format decoded on one thread,
        // wrote one file after the other and is read back the same way, so
        // that a disk is never asked for more files at once than it was
        // given.
        let together = !self.job.format.serial() && !streamed;
        if !written.is_empty() {
            self.job.activity.set(Activity::ReadingBack);
        }
        match read_back(&written, self.checking(out), together) {
            Err(e) if is_interrupt(&e) => return Ok(false),
            done => done?,
        }

        if self.job.merging {
            for item in files() {
                self.job.check_created(item, &out.join(&item.path))?;
            }
        }
        // A resume can happen between any two batches. Never learn the
        // identity of an earlier batch from what is at its names now.
        if puts_files_back(&self.journal) {
            let keep: HashSet<_> = self.journal.replace.as_ref().unwrap().keep.iter().collect();
            for item in files().filter(|item| {
                keep.contains(&item.path) && !damaged.iter().any(|d| d.path == item.path)
            }) {
                let path = out.join(&item.path);
                let record = replace::SkipOutput::record(&path, None)
                    .with_context(|| format!("recording the extracted file {}", path.display()))?;
                self.journal.skip_outputs.insert(item.path.clone(), record);
            }
        }
        // The reverse walk has already seen every reference to this
        // batch. Bind each one to the verified file before freeing it.
        let mut hashes = HashMap::new();
        if self.job.format_name == archive::RAR
            && (!self.journal.links.is_empty() || !links.is_empty())
        {
            let targets: HashSet<_> = self
                .journal
                .links
                .iter()
                .chain(&links)
                .filter(|l| l.kind != LinkKind::Symbolic && l.target_hash.is_none())
                .map(|l| l.target.as_path())
                .collect();
            for item in files() {
                if targets.contains(item.path.as_path())
                    && !damaged.iter().any(|d| d.path == item.path)
                {
                    hashes.insert(item.path.as_path(), reference_hash(out, &item.path)?);
                }
            }
        }
        self.job.activity.set(Activity::SavingProgress);
        // Record a solid RAR even when it fits in one pass. After a crash
        // the locked handle is gone and the name alone proves nothing.
        let volumes_out = if self.journal.keep {
            None
        } else {
            self.job
                .solid_of(start)
                .and_then(|solid| solid.rar_volumes())
                .map(|volumes| {
                    volumes.for_cleanup(&self.job.storage, self.journal.rar_checkpoint())
                })
                .transpose()?
        };
        let before = Before {
            committed_len: self.journal.committed_len,
            links: self.journal.links.len(),
            damaged: self.journal.damaged.len(),
            rar_initial: self.journal.rar_initial.take(),
            volumes_out: self.journal.volumes_out.clone(),
            resume: self.journal.resume.clone(),
            done: self.journal.done,
            job_resume: self.job.resume.clone(),
        };
        let new_len = batch.last().expect("batches are never empty").start;
        self.journal.committed_len = new_len;
        self.journal.links.extend(links);
        if !hashes.is_empty() {
            for link in &mut self.journal.links {
                if link.kind != LinkKind::Symbolic
                    && let Some(hash) = hashes.get(link.target.as_path())
                {
                    link.target_hash = Some(*hash);
                }
            }
        }
        // Claimed with the batch, in the same write: from here on the
        // journal is the only record that these entries did not come out.
        self.journal.damaged.extend(damaged);
        // A streamed unit's point is spent once the unit itself is claimed;
        // both change in the same atomic write.
        self.journal.volumes_out = volumes_out;
        self.journal.resume = None;
        self.journal.done = end == self.job.units.len();
        // The marker rules out a restored original, but the person can
        // still replace a target between the final commit and link creation.
        let pending = self.journal.done && puts_files_back(&self.journal);
        if pending {
            self.journal.links_retired_before_settle = true;
            for link in as_made(&self.journal.links)
                .into_iter()
                .filter(|l| l.kind != LinkKind::Symbolic)
            {
                let path = out.join(&link.target);
                let id = platform::path_identity(&path)
                    .with_context(|| format!("checking hard link target {}", path.display()))?;
                self.journal
                    .owned
                    .insert(link.target, crate::ownership::Created::finished(id));
            }
        }
        self.job.resume = None;
        // Lets the test suite fill the disk before the journal of a batch
        // of more units than `HATCHZIP_JOURNAL_FULL_ABOVE` is saved, while
        // the temporary file is created with `HATCHZIP_JOURNAL_FULL_AT`
        // set to `create`, otherwise at the rename. With it set to `held`,
        // only the record of an archive handed over open fails.
        let full_at = std::env::var("HATCHZIP_JOURNAL_FULL_AT").unwrap_or_default();
        if test_knob("HATCHZIP_JOURNAL_FULL_ABOVE").is_some_and(|n| end - start > n as usize) {
            fsutil::fail_next_replace_for_test(full_at == "create");
        }
        // The record of an archive handed over open is written the same
        // way, on the same disk, so it is undone with the journal.
        let saved = self
            .journal
            .note_input(&self.paths, &self.job.storage)
            .and_then(|()| {
                if full_at == "held" {
                    fsutil::clear_fail_for_test();
                }
                self.journal.save(&self.paths)
            });
        if let Err(e) = saved {
            if !journal_full(&e) {
                return Err(e);
            }
            // The journal on disk is the one before, so this one goes back
            // to it: a run that goes on must not claim the batch later.
            let more = serde_json::to_vec(&self.journal).map_or(4096, |b| b.len() as u64);
            self.journal.committed_len = before.committed_len;
            self.journal.links.truncate(before.links);
            for item in batch.iter().flat_map(|unit| &unit.items) {
                self.journal.skip_outputs.remove(&item.path);
            }
            for link in &mut self.journal.links {
                if hashes.contains_key(link.target.as_path()) {
                    link.target_hash = None;
                }
            }
            self.journal.damaged.truncate(before.damaged);
            self.journal.resume = before.resume;
            self.journal.rar_initial = before.rar_initial;
            self.journal.volumes_out = before.volumes_out;
            self.journal.done = before.done;
            if pending {
                self.journal.owned.clear();
            }
            self.job.resume = before.job_resume;
            let what = describe(batch);
            let more = more.checked_next_multiple_of(4096).unwrap_or(u64::MAX);
            crash_point("journal-not-saved");
            return Err(self.say_shared(e.context(NoRoom {
                message: format!(
                    "not enough disk space to continue: {what} was written, but the disk has no \
                     room left to save the progress file.\nAt least {} more is required. Progress \
                     is saved; free up space and resume the extraction",
                    human(more)
                ),
                more: Some(more),
                shared: Shared::default(),
            })));
        }
        crash_point("after-journal");

        if self.journal.keep {
            return Ok(true);
        }
        self.job.activity.set(Activity::FreeingSpace);
        let storage = &self.job.storage;
        if let Some(volumes) = &self.journal.volumes_out {
            // The first goes last, once the links are made.
            volumes.remove(&storage.record(), archive::rar_volumes::Removal::Later)?;
            crash_point("rar-volumes-out");
        } else {
            storage.set_len(new_len).context("shrinking the archive")?;
        }
        fsutil::log_step("cut", Path::new(&new_len.to_string()));
        (self.progress.on_commit)(new_len);
        Ok(true)
    }

    /// The stream `units[i]` is extracted as now, if any: a compressed tar
    /// always, a half streamed unit always, and any other unit the format
    /// can stream when its output wouldn't fit whole in the space there is
    /// right now. When it fits, the ordinary path is faster: sevenz-rust2
    /// decodes a block on several threads, and units go in parallel.
    fn solid_now(&self, i: usize, reclaims: bool, out: &Path) -> Result<Option<&dyn SolidStream>> {
        let Some(solid) = self.job.streams_solid(i, reclaims) else {
            return Ok(None);
        };
        if self.job.is_stream() || self.job.resumed(i).is_some() || always_stream() {
            return Ok(Some(solid));
        }
        let avail = self.room(out)?;
        let need = on_disk(&self.job.units[i], Alloc::of(out));
        Ok((need > avail).then_some(solid))
    }

    /// Walks a stream to its end writing nothing, so that every checksum in
    /// it is checked before any of its bytes are freed. Returns `false` if a
    /// stop request interrupted it; nothing was touched then.
    /// A link target the extraction would refuse is refused here too, so
    /// it stops the run before anything is freed, not after.
    fn verify_stream(&self, mut walk: Box<dyn SolidWalker>) -> Result<bool> {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            match walk.next(BUF_SIZE)? {
                Event::End => {
                    crash_point("stream-verified");
                    return Ok(true);
                }
                Event::Entry { item, link, .. } if item.kind == Kind::Symlink => {
                    link_target(link)
                        .with_context(|| format!("extracting '{}'", item.path.display()))?;
                }
                _ => {}
            }
        }
    }

    /// Damage that stops a streamed unit, `units[i]`, in a run allowed to go
    /// past damage says that it does not go past it there. Only damage: a
    /// checksum that fails, the decoder failing on data the format vouches
    /// is damaged when it does ([`Format::damage_proof`]), or the archive
    /// reading differently in the two passes. A full disk or a refused
    /// file is no damage and is left as it is.
    fn unskipped(&self, i: usize, e: anyhow::Error) -> anyhow::Error {
        let proof = self.job.format.damage_proof(&self.job.units[i]);
        let damage = e.chain().any(|c| {
            c.is::<archive::WrongChecksum>()
                || c.is::<archive::ReadChanged>()
                || c.is::<archive::WrongLength>()
                || c.downcast_ref::<io::Error>()
                    .zip(proof)
                    .is_some_and(|(io, proof)| archive::read_fault(io, proof).is_some())
        });
        if !self.job.skip || !damage {
            return e;
        }
        e.context(
            "--skip-damaged does not go past damage inside a block extracted as a stream, \
             which frees the archive's bytes as it goes",
        )
    }

    /// Whether `units[i]` is extracted by streaming: always if it is half
    /// streamed already, otherwise if it can be and its output wouldn't fit
    /// whole in the space there is right now. When it fits, the ordinary
    /// path is faster, since it extracts many units in parallel.
    fn stream_now(&self, i: usize, reclaims: bool, out: &Path) -> Result<Option<Stream>> {
        if self.job.resumed(i).is_some() {
            return match self.job.stream_of(i) {
                Some(s) => Ok(Some(s)),
                None => bail!(
                    "the journal records '{}' as partially extracted, but it cannot be resumed",
                    self.job.units[i].items[0].path.display()
                ),
            };
        }
        let Some(stream) = self.job.streams(i, reclaims) else {
            return Ok(None);
        };
        if always_stream() {
            return Ok(Some(stream));
        }
        let avail = self.room(out)?;
        let need = on_disk(&self.job.units[i], Alloc::of(out));
        Ok((need > avail).then_some(stream))
    }

    /// Extracts the one file of `units[i]` while freeing the archive bytes
    /// behind it. Returns `None` if a stop request interrupted it; the last
    /// resume point stays in the journal and the next run continues there.
    ///
    /// The order at every point is what makes a crash harmless: the output
    /// up to the point is flushed and read back, then the point is
    /// journaled, and only then is the archive punched, never past the byte
    /// the point restarts in. A crash before the journal write leaves the
    /// previous point in force, and everything it needs is still in the
    /// archive.
    fn stream_unit(&mut self, i: usize, stream: &Stream, out: &Path) -> Result<Option<Extracted>> {
        let gaps = self.job.gaps();
        let mut stretch = Stretch::default();
        let e = match self.stream_once(i, stream, out, &mut stretch, false) {
            Err(e) if is_damage(&e) => e,
            done => return done,
        };
        if self.job.gaps() != gaps {
            return Err(unreliable(e));
        }
        // Only in a run that may, and for a unit whose format vouches that
        // such a failure is damage.
        let vouched = self.job.format.damage_proof(&self.job.units[i]).is_some();
        let (true, true, Some(fault)) = (self.job.skip, vouched, fault_of(&e)) else {
            return Err(e);
        };
        // Data that reads as damaged is decoded once more before the entry
        // is given up on, from the last resume point, since nothing before
        // it is left in the archive. It has to fail the same way after the
        // same bytes (see [`Run::extract_unit`] for what that does and does
        // not rule out). If it decodes this time, it is extracted like any
        // other entry.
        let failed = (stretch.len, stretch.crc.clone().finalize());
        let item = self.job.units[i].items[0].clone();
        let reads = self.job.storage.reads();
        let answered = reads.cache_answered();
        let disk = reads.from_disk();
        let again = self.stream_once(i, stream, out, &mut stretch, true);
        drop(disk);
        let cached = reads.cache_answered() != answered;
        let again = match again {
            Err(e) if is_damage(&e) => e,
            done => return done,
        };
        let what = || format!("extracting '{}'", item.path.display());
        let dest = out.join(&item.path);
        let part = part_path(&dest);
        let same = fault_of(&again) == Some(fault)
            && failed == (stretch.len, stretch.crc.clone().finalize());
        if self.job.gaps() != gaps || !same || cached {
            if self.journal.resume.is_none() {
                // Nothing was punched yet, so the next run starts this file
                // over.
                let _ = fs::remove_file(&part);
            }
            let name = format!("'{}'", item.path.display());
            return Err(match (same, self.job.gaps() != gaps) {
                (false, _) => not_the_same(&name, false),
                (true, true) => unreliable(again),
                (true, false) => not_past_the_cache(&name),
            });
        }
        // What decoded is in the part file, and the bytes it came from may
        // already be freed. It is kept, never under the entry's name, and
        // the unit commits like any other.
        let saved =
            keep_damaged(&self.job, &item, &part, &dest, fault, stretch.from).with_context(what)?;
        // The read back holds the file against what was counted and summed
        // as it was written.
        let written =
            (self.reads_back() && saved > 0).then(|| stretch.written(&item, At::Damaged, false));
        Ok(Some(Extracted {
            links: Vec::new(),
            written: written.into_iter().collect(),

            folders: None,
        }))
    }

    /// [`stream_unit`](Self::stream_unit), from the unit's last resume point.
    /// `stretch` is left as the output stood when this returned. With
    /// `keep`, the part file of an entry that fails as damaged is left
    /// where it is even if nothing of the entry was freed yet: it is what
    /// there is to save.
    fn stream_once(
        &mut self,
        i: usize,
        stream: &Stream,
        out: &Path,
        stretch: &mut Stretch,
        keep: bool,
    ) -> Result<Option<Extracted>> {
        let unit_start = self.job.units[i].start;
        let item = self.job.units[i].items[0].clone();
        let dest = out.join(&item.path);
        let part = part_path(&dest);
        let at = self.job.resumed(i).cloned().unwrap_or(Resume {
            unit: unit_start,
            written: 0,
            bit: stream.data_start * 8,
            crc: 0,
            stream: None,
        });
        let started_here = at.written == 0;
        let what = || format!("extracting '{}'", item.path.display());
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(what)?;
        }
        if self.job.skipped && !started_here {
            take_back_damaged(&dest, &part).with_context(what)?;
        }
        // Opened before anything below may delete it: if something is in the
        // way of a new part file, it is not ours to remove.
        if self.job.merging && started_here {
            self.prepare_merge(std::iter::once((item.path.clone(), item.size)))?;
        }
        let taken = Taken {
            owned: self.job.created(&item.path)?,
            written: at.written,
            resumed: at.written > 0,
            // A shared folder's file is always compared: nothing else tells
            // the run's own file from one the person put there.
            head: (self.reads_back() || self.job.shared).then_some(at.crc),
            size: item.size,
            crc: stream.crc,
            shared: self.job.shared,
            stop: self.stop,
        };
        let file = match open_part(&dest, &part, &taken) {
            Ok(file) => file,
            Err(e) if is_interrupt(&e) => return Ok(None),
            Err(e) => return Err(e).with_context(what),
        };
        let result = self
            .stream_file(&item, stream, at, file, &dest, &part, out, stretch)
            .with_context(what);
        let kept = keep && result.as_ref().is_err_and(is_damage);
        if !self.job.merging
            && result.is_err()
            && started_here
            && self.journal.resume.is_none()
            && !kept
        {
            // Nothing was punched yet, so the next run starts this file over.
            let _ = fs::remove_file(&part);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_file(
        &mut self,
        item: &Item,
        stream: &Stream,
        at: Resume,
        mut file: File,
        dest: &Path,
        part: &Path,
        out: &Path,
        stretch: &mut Stretch,
    ) -> Result<Option<Extracted>> {
        let reads_back = self.reads_back();
        let flush_names = names_need_flush(&self.paths, out);
        *stretch = Stretch::after(&at);
        let window = match stream.codec {
            Codec::Stored => Vec::new(),
            Codec::Deflate => read_window(&mut file, at.written)?,
        };
        let mut decoder = Decoder::new(self.job.storage.reader(None), stream, at.bit, &window)?;
        let mut crc = crc32fast::Hasher::new_with_initial(at.crc);
        let mut written = at.written;
        let mut since_point = 0;
        let step = stream_step();
        let mut punching = self.job.punch_support();
        let what = format!("'{}'", item.path.display());
        let left = item.size.checked_sub(written).ok_or_else(|| {
            anyhow!(
                "the journal records more of '{}' written than the archive holds. The archive \
                 will not be modified",
                item.path.display()
            )
        })?;
        self.ensure_room(out, &what, left, punching.map(|p| 2 * p.margin), 0)?;

        let mut buf = vec![0; BUF_SIZE];
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let n = decoder.read(&mut buf)?;
            if n == 0 {
                break;
            }
            // What fits in the size the archive records is written before
            // a longer entry is refused, so nothing that decoded within it
            // is left out of what is saved.
            let fits = (item.size - written).min(n as u64) as usize;
            file.write_all(&buf[..fits])?;
            slow_disk_for_test(fits);
            crc.update(&buf[..fits]);
            stretch.crc.update(&buf[..fits]);
            written += fits as u64;
            stretch.len = written;
            (self.progress.on_bytes)(fits as u64);
            since_point += fits as u64;
            if fits < n {
                return Err(DamagedData::because(
                    "it is larger than the archive records",
                ));
            }

            if since_point < step || written == item.size {
                continue;
            }
            match decoder.restart_point() {
                Some(bit) => {
                    let point = Resume {
                        unit: at.unit,
                        written,
                        bit,
                        crc: crc.clone().finalize(),
                        stream: None,
                    };
                    let since = std::mem::replace(stretch, Stretch::after(&point));
                    let since = reads_back.then(|| since.written(item, At::Part, false));
                    self.checkpoint_merge(&item.path, part, &file, written)?;
                    punching =
                        match self.save_point(&file, part, out, point, stream, punching, since) {
                            Ok(punching) => punching,
                            // A stop request during the read back: the point
                            // before this one stays in force.
                            Err(e) if is_interrupt(&e) => return Ok(None),
                            Err(e) => return Err(e),
                        };
                    self.job.activity.set(Activity::DecodingAndWriting);
                    since_point = 0;
                    self.ensure_room(
                        out,
                        &what,
                        item.size - written,
                        punching.map(|p| 2 * p.margin),
                        0,
                    )?;
                }
                // A deflate block runs as long as its encoder likes; zlib-ng
                // and zlib-rs write level 1 as a single block. Until it ends
                // there is nowhere to resume from, so nothing can be freed,
                // and the run has to stop before the disk fills.
                None => {
                    let avail = self.room(out)?;
                    if avail < STREAM_HEADROOM {
                        return Err(NoRoom {
                            message: format!(
                                "not enough disk space to continue: the compressed data of this entry has \
                                 no resume point in the last {}, so its archive space cannot be \
                                 released yet. {} more is required (the remainder of this file). \
                                 Progress is saved; free up space and resume the extraction.",
                                human(since_point),
                                human(item.size - written),
                            ),
                            more: Some(item.size - written),
                            shared: Shared::default(),
                        }
                        .into());
                    }
                }
            }
        }
        if written != item.size {
            return Err(DamagedData::because(
                "it is smaller than the archive records",
            ));
        }
        if let Some(expected) = stream.crc
            && crc.finalize() != expected
        {
            return Err(DamagedData::checksum(
                "its data does not match its checksum (CRC mismatch)",
            ));
        }
        platform::give_back_ahead(&file)?;
        self.job.mark.give(&file, part);
        if let Some(t) = item.mtime {
            file.set_modified(t)?;
        }
        platform::apply_mode(&file, item.mode)?;
        self.job.activity.set(Activity::Flushing);
        file.sync_all()?;
        drop(file);
        // From here a crash leaves the finished file under its real name
        // while the journal still holds the last point; `open_part` takes it
        // back as the part file.
        self.job.check_created(item, part)?;
        place(part, dest, self.job.shared, flush_names)?;
        let written = reads_back.then(|| stretch.written(item, At::Final, owner_cannot_read(item)));
        Ok(Some(Extracted {
            links: Vec::new(),
            written: written.into_iter().collect(),

            folders: None,
        }))
    }

    /// Makes `point` the one a crash resumes from, then frees the archive
    /// bytes it no longer needs. Returns whether to keep punching. `stretch`
    /// is the output written since the last point, which those bytes decode
    /// to: it is read back before the point claims it.
    #[allow(clippy::too_many_arguments)]
    fn save_point(
        &mut self,
        file: &File,
        part: &Path,
        out: &Path,
        point: Resume,
        stream: &Stream,
        punching: Option<Punch>,
        stretch: Option<Written>,
    ) -> Result<Option<Punch>> {
        self.job.activity.set(Activity::Flushing);
        flush_so_far(file).context("flushing the extracted file to disk")?;
        // The part file and the folders above it may be new; a point that
        // outlives its file would resume into nothing.
        let mut dir = part.parent();
        while let Some(d) = dir {
            fsutil::sync_dir(d)?;
            if d == out {
                break;
            }
            dir = d.parent();
        }
        crash_point("stream-after-sync");

        if let Some(w) = &stretch {
            meddle_written(out, std::slice::from_ref(w));
            self.job.activity.set(Activity::ReadingBack);
            w.read_back(&self.checking(out), &mut vec![0; BUF_SIZE])?;
        }

        self.job.check_gaps()?;
        self.job.activity.set(Activity::SavingProgress);
        let prev = self.journal.resume.replace(point.clone());
        if let Err(e) = self
            .journal
            .note_input(&self.paths, &self.job.storage)
            .and_then(|()| self.journal.save(&self.paths))
        {
            restore_resume_if_not_replaced(&mut self.journal.resume, prev, &e);
            return Err(e);
        }
        self.job.resume = Some(point.clone());
        crash_point("stream-after-journal");

        // Decoding restarts inside the byte holding `point.bit`, so that byte
        // and everything after it must stay.
        if punching.is_some() {
            self.job.activity.set(Activity::FreeingSpace);
            if !self
                .job
                .storage
                .punch(stream.data_start, point.bit / 8)
                .context("freeing extracted archive bytes")?
            {
                // The probe said this works; if the filesystem disagrees after
                // all, the run continues without freeing anything mid-file.
                return Ok(None);
            }
        }
        crash_point("stream-after-punch");
        Ok(punching)
    }

    /// How many writer threads the stream of `units[i]` gets: as for a
    /// batch ([`Run::writers_for`]), when it holds 2 files or more of
    /// [`writers::MIN_SIZE`].
    fn stream_writers(&self, i: usize, out: &Path) -> usize {
        let width = self.job.writers.width(out);
        let large = self.job.units[i]
            .items
            .iter()
            .filter(|i| i.kind == Kind::File && i.size >= writers::MIN_SIZE)
            .count();
        if width >= 2 && large >= 2 { width } else { 0 }
    }

    /// Extracts a compressed tar, `units[i]`, front to back from `walk`,
    /// freeing the compressed bytes behind the decoder. Returns the links
    /// found since the last resume point, for the commit, or `None` if a
    /// stop request interrupted it; the last point stays in the journal and
    /// the next run continues there.
    ///
    /// Each point follows the order of [`stream_unit`](Self::stream_unit):
    /// every file written before it is flushed, then the point is journaled,
    /// with the links found so far, and only then is the archive punched up
    /// to the byte it restarts in. Files finished after the last point are
    /// written again on resume, the half-written one is cut back to the
    /// point.
    ///
    /// Files of [`writers::MIN_SIZE`] or more that it begins go to `pool`
    /// when there is one. Every point first waits for those writers: the
    /// file they have open is written and flushed up to the point, and
    /// every file finished before it is named, before the point is flushed,
    /// read back and journaled.
    #[allow(clippy::too_many_arguments)]
    fn stream_solid(
        &mut self,
        i: usize,
        mut walk: Box<dyn SolidWalker>,
        reclaims: bool,
        out: &Path,
        pool: Option<&Pool>,
        on_bytes: &(dyn Fn(u64) + Sync),
    ) -> Result<Option<Extracted>> {
        let unit = self.job.units[i].start;
        let end = self.job.unit_end(i);
        let reads_back = self.reads_back();
        let flush_names = names_need_flush(&self.paths, out);
        // Files finished since the last point, to read back at the next.
        let mut written = Vec::new();
        // With the output on another disk, freeing the archive's space
        // doesn't help it, and the space check didn't count on it.
        let mut punching = self.job.punch_support().filter(|_| reclaims);
        let (profile, floor, step, heads) = match self.job.solid_of(i) {
            Some(s) => (
                s.profile().clone(),
                s.punch_floor().unwrap_or(unit).max(unit),
                step_of(s),
                s.heads().to_vec(),
            ),
            None => bail!("the archive is not a compressed stream"),
        };
        let mut left = match self.job.only {
            Some(_) => on_disk(&self.job.units[i], Alloc::of(out)),
            None => profile.files,
        };
        // A file left out of the selection is read past, not written.
        let mut skipping = false;
        // The walk said it takes no more points.
        let mut gave_up = false;
        // This run hasn't punched anything yet. Its first punch starts at the
        // unit's start (0 for a compressed tar, which is the whole archive),
        // in case the last run stopped between journaling a point and
        // punching up to it; or further in, where the stream says what lies
        // before is freed only when the unit commits.
        let mut punched = floor;
        let mut since_point = 0u64;
        let mut checked = 0u64;
        let mut open: Option<Open> = None;
        // Files handed to writers whole since the last point.
        let mut pending: Vec<writers::Finished> = Vec::new();
        let mut links = Vec::new();
        let mut dirs = HashSet::new();
        // The part file of the file a resumed run continues still holds
        // what the crashed run wrote past the point. It is cut back before
        // anything is written, and the space check counted it as free.
        let stale = self.job.past_resume_point(out);
        // The file the point this run resumes from lies inside, if one: the
        // walk hands it over first, with how much of it the point covers,
        // which can be none of it.
        let mut inside = self
            .job
            .resume
            .as_ref()
            .and_then(|r| r.stream.as_ref())
            .and_then(|s| match &s.at {
                TarAt::File { path, .. } => Some(path.clone()),
                _ => None,
            });
        self.ensure_room(
            out,
            "the archive",
            left,
            self.job.punch_kept(i, punching),
            stale,
        )?;

        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match walk.next(BUF_SIZE)? {
                Event::Entry { item, link, done } => {
                    // The point names the entry as the archive does.
                    let resumed = inside.take().is_some_and(|p| p == item.path) || done > 0;
                    let item = renamed_item(&self.job.renamed, &item).into_owned();
                    if self.job.selection().is_some_and(|o| !picks(o, &item.path)) {
                        skipping = item.kind == Kind::File;
                        continue;
                    }
                    let dest = out.join(&item.path);
                    let what = || format!("extracting '{}'", item.path.display());
                    match &item.kind {
                        Kind::Dir => {
                            fs::create_dir_all(&dest).with_context(what)?;
                            dirs.insert(dest);
                        }
                        Kind::Symlink => {
                            let target = link_target(link).with_context(what)?;
                            links.push(Link {
                                path: item.path.clone(),
                                target,
                                kind: LinkKind::Symbolic,
                                target_hash: None,
                                copy_mode: None,
                                copy_mtime: None,
                            });
                        }
                        Kind::HardLink(target) | Kind::FileCopy(target) => {
                            links.push(Link::reference(&item, target))
                        }
                        Kind::File => {
                            if let Some(parent) = dest.parent() {
                                fs::create_dir_all(parent).with_context(what)?;
                            }
                            let part = part_path(&dest);
                            // The file the resume point lies inside is taken
                            // back here, by `open_part`, even with none of it
                            // written: its part file is this extraction's.
                            if let Some(pool) = pool
                                && !self.job.merging
                                && !resumed
                                && item.size >= writers::MIN_SIZE
                            {
                                // Nothing of it is written: the writer
                                // creates its part file where nothing is,
                                // as `open_part` does here.
                                let handle = pool
                                    .start(
                                        &item,
                                        &dest,
                                        &part,
                                        out,
                                        self.job.shared,
                                        flush_names,
                                        true,
                                    )
                                    .with_context(what)?;
                                open = Some(Open::Pooled(Pooled {
                                    item,
                                    part,
                                    dest,
                                    written: 0,
                                    unread: reads_back.then(|| (0, crc32fast::Hasher::new())),
                                    handle,
                                }));
                                continue;
                            }
                            // A 7z point holds the CRC-32 of what the open
                            // file has so far, and the part file has to
                            // match it before anything after it is cut off
                            // or written: its archive bytes are freed, so
                            // nothing could write them again. A tar's point
                            // holds no checksum of the open file, so in a
                            // shared folder a finished one is never taken
                            // back. As for a streamed ZIP entry, turning
                            // read back off turns this off too.
                            let head = self
                                .job
                                .resume
                                .as_ref()
                                .filter(|r| {
                                    done > 0
                                        && (reads_back || self.job.shared)
                                        && r.stream.as_ref().is_some_and(|s| {
                                            s.kind == archive::targz::CodecKind::SevenZ
                                        })
                                })
                                .map(|r| r.crc);
                            if self.job.merging && !resumed {
                                self.prepare_merge(std::iter::once((
                                    item.path.clone(),
                                    item.size,
                                )))?;
                            }
                            let taken = Taken {
                                owned: self.job.created(&item.path)?,
                                written: done,
                                resumed,
                                head,
                                size: item.size,
                                crc: None,
                                shared: self.job.shared,
                                stop: self.stop,
                            };
                            let file = match open_part(&dest, &part, &taken) {
                                Ok(file) => file,
                                // A stop request while the start of the
                                // file was read: nothing was cut yet.
                                Err(e) if is_interrupt(&e) => return Ok(None),
                                Err(e) => return Err(e).with_context(what),
                            };
                            // A single compressed file never goes to the writer
                            // pool. Its part file is flushed at every point.
                            let image = match part.parent() {
                                Some(dir) if archive::extracts_one_file(self.job.format_name) => {
                                    crate::sparse::Image::new(dir, &file, done)
                                        .with_context(what)?
                                }
                                _ => None,
                            };
                            open = Some(Open::Here(OpenFile {
                                item,
                                dest,
                                part,
                                file,
                                image,
                                written: done,
                                unread: reads_back.then(|| (done, crc32fast::Hasher::new())),
                            }));
                        }
                    }
                }
                Event::Data(_) if skipping => {}
                Event::Data(bytes) => {
                    let f = open
                        .as_mut()
                        .ok_or_else(|| anyhow!("the tar stream holds data outside a file"))?;
                    let what = format!("extracting '{}'", f.item().path.display());
                    let n = bytes.len() as u64;
                    let (written, unread) = match f {
                        Open::Here(f) => {
                            match &mut f.image {
                                Some(image) => image.write(&mut f.file, f.written, bytes),
                                None => f.file.write_all(bytes),
                            }
                            .context(what)?;
                            slow_disk_for_test(bytes.len());
                            on_bytes(n);
                            (&mut f.written, &mut f.unread)
                        }
                        // The writer counts the progress as it writes.
                        Open::Pooled(f) => {
                            f.handle.send(bytes.to_vec()).context(what)?;
                            (&mut f.written, &mut f.unread)
                        }
                    };
                    if let Some((_, crc)) = unread {
                        crc.update(bytes);
                    }
                    *written += n;
                    since_point += n;
                    left = left.saturating_sub(n);
                    // A deflate block runs as long as its encoder likes, and
                    // until it ends there is nowhere to resume from, so nothing
                    // can be freed: stop before the disk fills.
                    if punching.is_some()
                        && since_point >= step
                        && since_point - checked >= BUF_SIZE as u64
                    {
                        checked = since_point;
                        // Bytes still with the writers are not on disk yet,
                        // so the space they will take still shows as free.
                        let queued = pool.map_or(0, Pool::in_flight);
                        let avail = self.room(out)?.saturating_sub(queued);
                        if avail < STREAM_HEADROOM {
                            return Err(NoRoom {
                                message: format!(
                                    "not enough disk space to continue: the compressed data has no \
                                     resume point in the last {}, so its space cannot be released \
                                     yet. {} more is required (the remainder of the archive). \
                                     Progress is saved; free up space and resume the extraction.",
                                    human(since_point),
                                    human(left),
                                ),
                                more: Some(left),
                                shared: Shared::default(),
                            }
                            .into());
                        }
                    }
                }
                Event::FileEnd if skipping => {
                    skipping = false;
                    // Inside the stream, past a file left out.
                    crash_point("stream-skipped");
                }
                Event::FileEnd => {
                    let f = open
                        .take()
                        .ok_or_else(|| anyhow!("the tar stream ends a file it never began"))?;
                    let item = f.item();
                    let pad = item.size.checked_next_multiple_of(4096).ok_or_else(|| {
                        anyhow!("'{}' has a size HatchZip cannot pad", item.path.display())
                    })? - item.size;
                    let path = item.path.clone();
                    let whole = f.unread(false);
                    let what = || format!("extracting '{}'", path.display());
                    let parent = match f {
                        Open::Here(f) => {
                            let parent = f.dest.parent().map(Path::to_path_buf);
                            f.finish(&self.job, out, flush_names).with_context(what)?;
                            parent
                        }
                        Open::Pooled(f) => {
                            if f.written != f.item.size {
                                return Err(anyhow!("it is smaller than the archive records"))
                                    .with_context(what);
                            }
                            // Named by its writer, which the next point or
                            // the end waits for.
                            pending.push(f.handle.done().with_context(what)?);
                            f.dest.parent().map(Path::to_path_buf)
                        }
                    };
                    written.extend(whole);
                    dirs.extend(parent);
                    since_point += pad;
                    left = left.saturating_sub(pad);
                }
                Event::Point => {
                    // A selection is extracted while the archive is kept, so
                    // nothing is freed at a point, and a crash starts the
                    // stream over: a point inside a file left out would name
                    // a file the run never writes.
                    if since_point < step || self.job.only.is_some() {
                        continue;
                    }
                    // A point inside an xz block needs its decoder state on
                    // the disk first, in the snapshot file the journal does
                    // not name, so the point in force keeps its own.
                    let in_force = self
                        .journal
                        .resume
                        .as_ref()
                        .and_then(|r| r.stream.as_deref())
                        .and_then(|s| s.inside.as_ref())
                        .map(|p| p.slot);
                    // Only while the archive is freed: a run that frees
                    // nothing restarts from what the archive still holds,
                    // with no state file the space plan did not count. Nor
                    // with volumes picked by hand, whose journal version
                    // records where they are and has no room for the
                    // point's.
                    let mut write = StateFile {
                        paths: &self.paths,
                        in_force,
                    };
                    let keep: archive::Keep<'_> = (punching.is_some()
                        && !self.journal.selected_volumes())
                    .then_some(&mut write);
                    if !walk.keep_state(keep)? {
                        // With no more points, nothing more is freed: the
                        // run stops here, at the last one, unless the rest
                        // fits as things are.
                        if punching.is_some() && walk.frees_no_more() && !gave_up {
                            gave_up = true;
                            self.ensure_room(out, "the archive", left, None, 0)?;
                        }
                        continue;
                    }
                    let mut point = walk.point()?;
                    point.unit = unit;
                    let new_slot = point
                        .stream
                        .as_deref()
                        .and_then(|s| s.inside.as_ref())
                        .map(|p| p.slot);
                    written.extend(open.as_ref().and_then(|f| f.unread(true)));
                    self.job.activity.set(Activity::Flushing);
                    // The point claims what the writers have: the file they
                    // have open, up to here, written and flushed, and every
                    // one finished before it named.
                    if let Some(Open::Pooled(f)) = &mut open {
                        f.handle
                            .sync()
                            .with_context(|| format!("extracting '{}'", f.item.path.display()))?;
                    }
                    if let Some(pool) = pool {
                        pending.drain(..).for_each(writers::Finished::wait);
                        pool.check()?;
                    }
                    if let Some(f) = &open {
                        dirs.extend(f.part().parent().map(Path::to_path_buf));
                    }
                    let here = match &open {
                        Some(Open::Here(f)) => Some(f),
                        _ => None,
                    };
                    punching = match self.solid_point(
                        point,
                        here,
                        &mut links,
                        &mut dirs,
                        out,
                        punching,
                        (&mut punched, floor),
                        &written,
                        end,
                    ) {
                        Ok(punching) => punching,
                        // A stop request during the read back: the point
                        // before this one stays in force.
                        Err(e) if is_interrupt(&e) => return Ok(None),
                        Err(e) => return Err(e),
                    };
                    self.job.activity.set(Activity::DecodingAndWriting);
                    // The journal names the new snapshot now; the one it
                    // named before is no longer needed. Left behind, it is
                    // only space, and the commit deletes it anyway.
                    let spent = new_slot.map(|slot| 1 - slot).or(in_force);
                    if let Some(slot) = spent {
                        let _ = fs::remove_file(&self.paths.state[usize::from(slot)]);
                    }
                    // The point claims all of it, and the archive bytes
                    // behind it are gone.
                    written.clear();
                    if let Some(f) = &mut open {
                        f.claimed();
                    }
                    since_point = 0;
                    checked = 0;
                    // The next point inside an xz block writes one more
                    // snapshot file before the one in force goes: half of
                    // the two the space plan counts.
                    // A RAR's points may need none for a while, then one.
                    let next_state = match new_slot.is_some() || !heads.is_empty() {
                        true => profile.side / 2,
                        false => 0,
                    }
                    .saturating_add(step - stream_step());
                    self.ensure_room(
                        out,
                        "the archive",
                        left,
                        self.job
                            .punch_kept(i, punching)
                            .map(|k| k.saturating_add(next_state)),
                        0,
                    )?;
                }
                Event::End => break,
            }
        }
        if open.is_some() {
            bail!("the tar stream ended inside a file");
        }
        // The commit claims every file: their writers are done first.
        if let Some(pool) = pool {
            pending.drain(..).for_each(writers::Finished::wait);
            pool.check()?;
        }
        Ok(Some(Extracted {
            links,
            written,
            folders: Some(dirs.into_iter().collect()),
        }))
    }

    /// Makes `point` the one a crash resumes from, then frees the archive
    /// bytes before it. Returns whether to keep punching. `written` is what
    /// those bytes decode to, the output since the last point, which is read
    /// back before the point claims it.
    #[allow(clippy::too_many_arguments)]
    fn solid_point(
        &mut self,
        point: Resume,
        open: Option<&OpenFile>,
        links: &mut Vec<Link>,
        dirs: &mut HashSet<PathBuf>,
        out: &Path,
        punching: Option<Punch>,
        (punched, floor): (&mut u64, u64),
        written: &[Written],
        unit_end: u64,
    ) -> Result<Option<Punch>> {
        if let Some(f) = open {
            self.checkpoint_merge(&f.item.path, &f.part, &f.file, f.written)?;
            flush_so_far(&f.file).context("flushing the extracted file to disk")?;
            dirs.extend(f.part.parent().map(Path::to_path_buf));
        }
        self.job
            .flush_finished(out, self.journal.resume.is_none())?;
        if platform::SYNC_EACH_FILE {
            // Files are flushed or staged by now; their names live in the
            // folders, which may be new themselves.
            let mut done = HashSet::new();
            for d in dirs.drain() {
                let mut dir = Some(d.as_path());
                while let Some(d) = dir {
                    if !done.insert(d.to_path_buf()) {
                        break;
                    }
                    fsutil::stage_dir(d, out)?;
                    if d == out {
                        break;
                    }
                    dir = d.parent();
                }
            }
        }
        // After the folders, as in `commit`.
        sync_written(out, dirs.iter().map(PathBuf::as_path))?;
        dirs.clear();
        crash_point("stream-after-sync");

        meddle_written(out, written);
        // One thread wrote these files, one after the other.
        if !written.is_empty() {
            self.job.activity.set(Activity::ReadingBack);
        }
        read_back(written, self.checking(out), false)?;
        if self.job.merging {
            for w in written {
                if let Some(record) = self.job.created(&w.path)? {
                    record.at(&w.at(out))?;
                }
            }
        }

        self.job.activity.set(Activity::SavingProgress);
        let byte = point.bit / 8;
        // Where the unit's punches may start: its start, or further in.
        let start = floor;
        self.job.check_gaps()?;
        // A solid RAR's point also records what is about to be freed, and
        // that is all that is: each volume's first headers stay.
        let mut point = point;
        let mut pieces = None;
        if let Some(volumes) = point.stream.as_mut().and_then(|s| s.rar.as_mut())
            && let Some(punch) = punching
        {
            let storage = &self.job.storage;
            if let Some(before) = self.journal.rar_point() {
                volumes.advance(storage, before, *punched == start)?;
            }
            let free = volumes.add_freed(storage, byte, punch.overlap)?;
            volumes.record_consumed(storage, byte, self.journal.rar_checkpoint())?;
            pieces = Some(free);
        }
        self.journal.links.append(links);
        self.journal.rar_initial = None;
        self.journal.resume = Some(point.clone());
        self.journal.note_input(&self.paths, &self.job.storage)?;
        self.journal.save(&self.paths)?;
        self.job.resume = Some(point);
        crash_point("stream-after-journal");

        if let Some(punch) = punching {
            self.job.activity.set(Activity::FreeingSpace);
            let storage = &self.job.storage;
            let freed = match (&pieces, self.journal.rar_point()) {
                (Some(pieces), Some(volumes)) => volumes.free(storage, pieces),
                _ => storage.punch(*punched, byte),
            };
            if !freed.context("freeing extracted archive bytes")? {
                return Ok(None);
            }
            // A filesystem that rounds a punch inwards keeps the block
            // holding `byte` allocated. Starting the next punch one overlap
            // earlier covers it; it still never reaches `byte`, the point a
            // resume parses. Nor before the unit's start: what lies there is
            // another unit, still to be extracted, or the archive's headers.
            *punched = byte.saturating_sub(punch.overlap).max(start);
            // What is left of the archive: the unit's end less what was
            // freed inside it, which is `top - byte` for a whole archive.
            (self.progress.on_commit)(unit_end - (byte - start));
        }
        crash_point("stream-after-punch");
        Ok(punching)
    }

    /// Stops a stream at a resume point, before it writes what doesn't fit.
    /// `left` is the output still to write. `credit` is space about to be
    /// given back before anything is written: a resumed file's bytes past
    /// its point, which the space check counted as free.
    fn ensure_room(
        &self,
        out: &Path,
        what: &str,
        left: u64,
        kept: Option<u64>,
        credit: u64,
    ) -> Result<()> {
        let avail = fsutil::available_space(out)?
            .saturating_add(credit)
            .saturating_sub(self.keep_free)
            .saturating_sub(self.journal_room(out));
        let left = left
            .checked_next_multiple_of(fsutil::allocation_unit(out))
            .unwrap_or(u64::MAX);
        // `kept` is what a punch may leave allocated, `None` when nothing
        // is punched.
        let need = match kept {
            Some(kept) => (stream_step() + BUF_SIZE as u64)
                .saturating_add(kept)
                .min(left),
            None => left,
        };
        if need > avail {
            return Err(NoRoom {
                message: format!(
                    "not enough disk space to continue: the next part of {} requires {} and {} \
                     is available ({} reserved).\n{} more is required. Progress is saved; free \
                     up space and resume the extraction.",
                    what,
                    human(need),
                    human(avail),
                    human(self.keep_free),
                    human(need - avail),
                ),
                more: Some(need - avail),
                shared: Shared::default(),
            }
            .into());
        }
        Ok(())
    }

    /// Pick units starting at `start` whose output fits in the space there is
    /// right now. Always takes at least one, or explains why it can't.
    fn next_batch(&self, start: usize, out: &Path, reclaims: bool) -> Result<usize> {
        let avail = self.room(out)?;
        let units = &self.job.units;
        let alloc = Alloc::of(out);
        let block = alloc.block;
        let need = |u: &Unit| on_disk(u, alloc);
        let first = need(&units[start]);
        if first > avail {
            // The upfront check makes this rare: it takes something else on
            // the machine filling the disk while we run.
            let what = describe(std::slice::from_ref(&units[start]));
            return Err(NoRoom {
                message: format!(
                    "not enough disk space to continue: {what} requires {} and {} is available \
                     ({} reserved).\n{} more is required. Progress is saved; free up space and \
                     resume the extraction.",
                    human(first),
                    human(avail),
                    human(self.keep_free),
                    human(first - avail),
                ),
                more: Some(first - avail),
                shared: Shared::default(),
            }
            .into());
        }
        // Units after the first only fill what the disk is sure to give.
        let room = batch_room(avail, fsutil::total_space(out));
        let budget = room.max(first).min(BATCH_MAX_BYTES.max(first));
        let max_units = test_knob("HATCHZIP_BATCH_ENTRIES").map_or(BATCH_MAX_UNITS, |n| n as usize);
        // The folders the units after the first create take a block each,
        // as in the plan. Those of the first are left out of its check
        // above: some may be there already, and the plan counted them.
        let folders = new_folders(&units[start..units.len().min(start + max_units)]);
        let mut used = 0u64;
        let mut end = start;
        while end < units.len() && end - start < max_units {
            let mut size = need(&units[end]);
            if end > start {
                size = size.saturating_add(folders[end - start].saturating_mul(block));
            }
            if end > start && used.saturating_add(size) > budget {
                break;
            }
            if end > start
                && always_stream()
                && (self.job.streams(end, reclaims).is_some()
                    || self.job.streams_solid(end, reclaims).is_some())
            {
                break;
            }
            used += size;
            end += 1;
        }
        Ok(end)
    }

    /// Removes what the batch `units[start..end]` wrote, which nothing
    /// claims: the archive still holds all of it. The same files a resume
    /// removes before its space check ([`Job::uncommitted`]), which is
    /// never in a shared folder: nothing was at their paths when the run
    /// began. Returns whether they are all gone; a file left would be in
    /// the way of the unit's next try.
    fn drop_batch(&self, start: usize, end: usize, out: &Path) -> bool {
        debug_assert!(!self.job.shared);
        self.job.activity.set(Activity::RollingBack);
        self.job
            .unflushed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut gone = true;
        for unit in &self.job.units[start..end] {
            self.job.forget_damaged(unit, out);
            for item in unit.items.iter().filter(|i| i.kind == Kind::File) {
                let dest = out.join(&item.path);
                // What a batch saved of a damaged entry goes with it; the
                // commit took the batch's damage before its journal failed.
                let damaged = self.job.skipped.then(|| damaged_path(&dest));
                for p in [part_path(&dest), dest.clone()].into_iter().chain(damaged) {
                    if !fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
                        continue;
                    }
                    if let Err(e) = fs::remove_file(&p) {
                        eprintln!("hatchzip: could not remove {}: {e}", p.display());
                        gone = false;
                    }
                }
            }
        }
        crash_point("batch-dropped");
        gone
    }

    /// Returns `None` if a stop request interrupted the batch. Nothing in the
    /// archive has been touched at that point, so the batch simply reruns.
    fn extract_batch(&self, batch: &[Unit], out: &Path) -> Result<Option<Extracted>> {
        let width = self.writers_for(batch, out);
        let done = if width < 2 {
            self.extract_with(batch, out, None)
        } else {
            let on_bytes = &*self.progress.on_bytes;
            writers::run(
                width,
                self.job.unflushed(),
                self.job.mark(),
                on_bytes,
                |pool| self.extract_with(batch, out, Some(pool)),
            )
        };
        // Lets the test suite fill the disk after a batch of more units
        // than `HATCHZIP_FULL_ABOVE` has written its files, as APFS does
        // when it gives writes less room than it reports free.
        if done.is_ok()
            && test_knob("HATCHZIP_FULL_ABOVE").is_some_and(|n| batch.len() > n as usize)
        {
            return Err(io::Error::from(io::ErrorKind::StorageFull)).context("extracting a batch");
        }
        done
    }

    /// How many writer threads `batch` gets ([`crate::writers`]): none
    /// unless files of 1 MiB or more come out of one decoder in turn,
    /// which they do in a format decoded on one thread and in a unit
    /// holding several, such as a solid 7z block. A batch of several units
    /// is decoded on as many threads, each writing its own files, so it
    /// only gets writers while fewer of its units than writers hold large
    /// files.
    fn writers_for(&self, batch: &[Unit], out: &Path) -> usize {
        // The pool owns its own creation and cleanup. Merges use the
        // recorded handles on the decoder threads instead.
        if self.job.merging {
            return 0;
        }
        let width = self.job.writers.width(out);
        if width < 2 {
            return 0;
        }
        let large = |u: &Unit| {
            u.items
                .iter()
                .filter(|i| i.kind == Kind::File && i.size >= writers::MIN_SIZE)
                .count()
        };
        let worth = match self.job.format.serial() {
            true => batch.iter().map(large).sum::<usize>() >= 2,
            false => {
                let heavy = batch.iter().filter(|u| large(u) > 0).count();
                heavy < width && batch.iter().any(|u| large(u) >= 2)
            }
        };
        if worth { width } else { 0 }
    }

    fn extract_with(
        &self,
        batch: &[Unit],
        out: &Path,
        pool: Option<&Pool>,
    ) -> Result<Option<Extracted>> {
        let on_bytes = &*self.progress.on_bytes;
        let reads_back = self.reads_back();
        let flush_names = names_need_flush(&self.paths, out);
        if self.job.format.serial() {
            let mut sink = DiskSink {
                out,
                stop: self.stop,
                on_bytes,
                buf: vec![0; GATHER + BUF_SIZE],
                links: Vec::new(),
                written: reads_back.then(Vec::new),
                only: self.job.selection(),
                shared: self.job.shared,
                flush_names,
                watch: Watch::over(&self.job),
                pool,
            };
            let mut worker = self
                .job
                .format
                .worker(1)
                .map_err(|e| anyhow!("opening the archive: {e:#}"))?;
            // Lowest first, so the worker reads the archive front to back.
            for unit in batch.iter().rev() {
                match self
                    .extract_unit(&mut *worker, unit, &mut sink)
                    .map_err(|e| self.job.locate_damage(unit, e))
                {
                    Ok(()) => {}
                    Err(e) if is_interrupt(&e) => return Ok(None),
                    Err(e) => return Err(e),
                }
            }
            return Ok(Some(Extracted {
                links: sink.links,
                written: sink.written.unwrap_or_default(),

                folders: None,
            }));
        }
        let threads = self.threads(batch.len());
        let results: Vec<Result<Extracted>> = batch
            .par_iter()
            .map_init(
                || {
                    let sink = DiskSink {
                        out,
                        stop: self.stop,
                        on_bytes,
                        buf: vec![0; GATHER + BUF_SIZE],
                        links: Vec::new(),
                        written: reads_back.then(Vec::new),
                        only: self.job.selection(),
                        shared: self.job.shared,
                        flush_names,
                        watch: Watch::over(&self.job),
                        pool,
                    };
                    (self.job.format.worker(threads), sink)
                },
                |(worker, sink), unit| {
                    let w = worker
                        .as_mut()
                        .map_err(|e| anyhow!("opening the archive: {e:#}"))?;
                    self.extract_unit(&mut **w, unit, sink)
                        .map_err(|e| self.job.locate_damage(unit, e))?;
                    Ok(Extracted {
                        links: std::mem::take(&mut sink.links),
                        written: sink
                            .written
                            .as_mut()
                            .map(std::mem::take)
                            .unwrap_or_default(),
                        folders: None,
                    })
                },
            )
            .collect();

        let mut all = Extracted::default();
        let mut interrupted = false;
        let mut failed: Option<anyhow::Error> = None;
        for r in results {
            match r {
                Ok(e) => {
                    all.links.extend(e.links);
                    all.written.extend(e.written);
                }
                Err(e) if is_interrupt(&e) => interrupted = true,
                // Units decoded side by side can each meet a writer's
                // failure: the one whose file it was gets the failure
                // itself, the others only stand-ins for it. The failure is
                // what the batch stops with, whatever the units' order.
                Err(e) => writers::keep_failure(&mut failed, e),
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        Ok((!interrupted).then_some(all))
    }

    fn finish(mut self, out: &Path) -> Result<Finished> {
        let activity = &self.job.activity;
        // Settlement retires the links from the journal. Keep the report in memory.
        let renamed = renamed_symlinks(&self.journal);
        let (beside, link_warning) =
            make_links_and_settle(&mut self.journal, &self.paths, out, activity)?;
        // Last, since every file, link and put-back file changes its
        // folder's time.
        if self.journal.folders.is_some() {
            activity.set(Activity::SettingFolders);
        }
        let warning =
            download_mark::join(set_folders(&self.journal, &self.paths, out)?, link_warning);
        activity.set(Activity::Finishing);
        let warning = download_mark::join(warning, self.job.mark.warning());
        let done = Finished::of(&self.journal, warning, out, beside, renamed);
        if self.journal.keep {
            // The archive stays as it was; only the progress files go.
            self.paths.remove()?;
            return Ok(done);
        }
        let Self {
            job,
            paths,
            mut journal,
            ..
        } = self;
        let Job {
            storage, format, ..
        } = job;
        // The format holds its own handle on the storage; it has to go first.
        drop(format);
        let storage = Arc::try_unwrap(storage)
            .map_err(|_| anyhow!("archive still in use at the end of extraction"))?;
        if journal.leave_archive {
            // A name given to it during the run is not the archive's to
            // lose: emptying the file would empty it there too. Asked of the
            // handle the run holds, before anything is cut.
            if let Some(path) = storage.hard_linked() {
                bail!(
                    "every entry is extracted, but {} has another hard link now, which emptying \
                     it would empty as well. Remove the other name, then continue the extraction",
                    path.display()
                );
            }
            // The front end deletes it; what is left of it goes now, and is
            // flushed, so the journal's word that it holds nothing is true.
            // It is one file (see `Journal::create`), cut and flushed through
            // the handle the run holds: the last commit may have cut it to
            // nothing already without a flush, and a front end holding only
            // a descriptor has no name to open it by again.
            storage.cut_to(0).context("emptying the archive")?;
            storage.sync_first().context("emptying the archive")?;
            drop(storage);
            // Every unit is committed by now; an archive with none never
            // commits, so nothing said so yet.
            journal.done = true;
            return mark_emptied(&mut journal, &paths).map(|()| done);
        }
        // What is left is at most a self-extractor stub in front of the
        // first entry. The saved index goes with it.
        journal.check_merge_input()?;
        let mut done = done;
        if let Some(volumes) = &journal.volumes_out {
            let parts = storage.record();
            let first = storage
                .volume_for_reading(0)
                .with_context(|| format!("opening {}", storage.primary().display()))?;
            drop(storage);
            done.leave(volumes.remove(&parts, archive::rar_volumes::Removal::Finish(first))?);
        } else {
            storage.remove()?;
        }
        paths.remove()?;
        Ok(done)
    }
}

/// Cuts a run's archive, which is one file (see `Journal::create`), to
/// nothing and flushes that, through `file`, the archive as its front end
/// holds it open. Not a file with another name, which an archive never has
/// here (see `Job::in_place_refusal`): cutting it would cut that other file
/// too.
fn empty_archive(journal: &Journal, file: &File) -> Result<()> {
    let part = &journal.parts[0].0;
    if platform::file_link_count(file).is_ok_and(|n| n > 1) {
        bail!(
            "{} has another name now, so it is not the archive this extraction emptied. Nothing \
             was modified",
            part.display()
        );
    }
    platform::set_len_now(file, 0)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("emptying {}", part.display()))
}

/// Journals that every entry is out and the archive holds nothing, which
/// ends a run left to its front end; see [`finish_emptied`].
fn mark_emptied(journal: &mut Journal, paths: &Paths) -> Result<()> {
    // Only a run with every entry out is complete; its callers make sure,
    // and this is the last line.
    if !journal.done {
        bail!("the extraction has entries left to extract, so it is not emptied");
    }
    journal.emptied = true;
    journal.save(paths)?;
    crash_point("after-emptied");
    Ok(())
}

/// Ends a run that stopped at [`Journal::emptied`], once its front end has
/// deleted the archive: removes the journal and the other progress files,
/// in the same order as any other run. An archive still at its name may be
/// left, but only with nothing in it.
pub fn finish_emptied(paths: &Paths) -> Result<()> {
    let journal = load_emptied(paths)?;
    // Gone, or an empty file of its own at its name; anything else, or a
    // name that can't be looked at, is not the front end's deletion.
    for (part, _) in journal.active_parts() {
        match fs::symlink_metadata(part) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(m) if m.is_file() && m.len() == 0 => {}
            Ok(_) => bail!(
                "{} is still there. Delete it, then finish the extraction. Nothing was modified",
                part.display()
            ),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "checking that {} was deleted. Nothing was modified",
                        part.display()
                    )
                });
            }
        }
    }
    paths.remove()
}

/// [`finish_emptied`] for a front end that holds the archive open, as an
/// app holding only a descriptor does: `archive` is that file, and it must
/// hold nothing. Its name is not looked at, since it may be another file by
/// now.
pub fn finish_emptied_held(paths: &Paths, archive: &File) -> Result<()> {
    let journal = load_emptied(paths)?;
    let len = archive
        .metadata()
        .context("checking the archive held open. Nothing was modified")?
        .len();
    if len > 0 {
        bail!(
            "{} still holds {len} bytes. Nothing was modified",
            journal.active_parts()[0].0.display()
        );
    }
    paths.remove()
}

fn load_emptied(paths: &Paths) -> Result<Journal> {
    let (journal, _) = Journal::load(paths)?;
    if !journal.emptied {
        bail!(
            "the extraction of {} is not emptied, so it is not finished this way. Nothing was \
             modified",
            paths.archive.display()
        );
    }
    Ok(journal)
}

/// Checks that every file `batch` extracted is whole on disk under its final
/// name. The journal is about to claim them and free the archive bytes
/// behind them, so a file that another program removed or changed has to
/// stop the run here: its unit keeps its place in the journal and the
/// archive still holds it, and a rerun extracts it again.
///
/// Links are made at the very end, once the archive is gone, so link
/// entries have nothing on disk yet.
fn verify_extracted(batch: &[Unit], out: &Path) -> Result<()> {
    for item in batch.iter().flat_map(|u| &u.items) {
        if item.kind != Kind::File {
            continue;
        }
        // Only gone through with no resume point in force, which is also
        // when `restore` takes the archive.
        let file = OnDisk {
            name: &item.path,
            at: &out.join(&item.path),
            from: 0,
            len: item.size,
            part: false,
            restorable: true,
        };
        file.check()?;
    }
    Ok(())
}

/// [`verify_extracted`] for a batch that went past the entries in `damaged`.
/// Those have no file under their own name. What was saved of each is
/// checked the same way: once the batch commits there is no other copy of
/// that either.
fn verify_batch(batch: &[Unit], out: &Path, damaged: &[DamagedEntry]) -> Result<()> {
    if damaged.is_empty() {
        return verify_extracted(batch, out);
    }
    let passed: HashSet<&Path> = damaged.iter().map(|d| d.path.as_path()).collect();
    let whole: Vec<Unit> = batch
        .iter()
        .map(|u| {
            let mut u = u.clone();
            u.items.retain(|i| !passed.contains(i.path.as_path()));
            u
        })
        .collect();
    verify_extracted(&whole, out)?;
    for d in damaged.iter().filter(|d| d.saved > 0) {
        let kept = damaged_path(&out.join(&d.path));
        if !fs::symlink_metadata(&kept).is_ok_and(|m| m.is_file() && m.len() == d.saved) {
            bail!(
                "'{}' is damaged in the archive and what decoded of it was saved as {}, but that \
                 file disappeared or changed before it was recorded. Antivirus software \
                 sometimes removes files as they are written. The archive still holds the \
                 entry, so running the same command again saves it again",
                d.path.display(),
                kept.display()
            );
        }
    }
    Ok(())
}

/// What a read back is told besides the file it reads.
#[derive(Clone, Copy)]
struct Checking<'a> {
    out: &'a Path,
    /// A stop request ends a long read early, with an error that
    /// [`is_interrupt`] knows.
    stop: &'a AtomicBool,
    /// Whether `restore` takes the archive as it is now. It refuses one
    /// with a resume point in force, so a message names it only when not.
    restorable: bool,
}

/// What a run wrote for an entry, as it should be on disk when the archive
/// bytes it came from are about to be freed.
struct OnDisk<'a> {
    /// The entry, as the archive names it.
    name: &'a Path,
    at: &'a Path,
    /// Where the part of it the archive still holds begins, so 0 for a file
    /// a rerun extracts whole. What came before was freed at an earlier
    /// resume point: a rerun can only continue the file, and only if it is
    /// in place.
    from: u64,
    len: u64,
    /// Whether it is under another name than its own: still being written,
    /// or what decoded of a damaged entry. `len` is then what was written,
    /// not what the archive records.
    part: bool,
    restorable: bool,
}

/// What to do about a file antivirus software took or refused. Never to
/// switch the protection off, and never only to look away: someone who does
/// not trust the archive needs a way back as well.
fn if_trusted(restorable: bool) -> String {
    let mut advice = "If you trust this archive, allow the file or exclude the output folder in \
                      your antivirus software, then run the same command again"
        .to_string();
    if restorable {
        advice.push_str(
            ". If you do not, `hatchzip restore` makes what is left a normal archive again",
        );
    }
    advice
}

/// The way out when a file fails its read back run after run: the archive
/// becomes a normal one again, and a kept archive is never cut, so nothing
/// depends on reading its files back.
fn if_it_persists(restorable: bool) -> &'static str {
    match restorable {
        true => {
            ". If it keeps happening, `hatchzip restore` makes what is left a normal archive \
             again, which `--keep-archive` then extracts without cutting anything"
        }
        false => "",
    }
}

impl OnDisk<'_> {
    /// What the archive still holds of it, for a message.
    fn held(&self) -> String {
        match (self.from, self.part) {
            (0, true) => "The archive still holds it".to_string(),
            (0, false) => format!("The archive still holds it ({} bytes)", self.len),
            (from, _) => format!("The archive still holds everything past byte {from} of it"),
        }
    }

    /// For a file with freed bytes behind it that is gone or unusable.
    fn released(&self) -> String {
        format!(
            "The archive data behind the {} bytes at its start is already released, so it \
             cannot be extracted again from there. Put the file back as it was at {}, then run \
             the same command again",
            self.from,
            self.at.display()
        )
    }

    /// The file is not there. Nothing here knows who took it, so the
    /// message says what usually does.
    fn gone(&self) -> anyhow::Error {
        let name = self.name.display();
        let cause = "Antivirus software sometimes removes or quarantines files as they are \
                     written";
        if self.from > 0 {
            return anyhow!(
                "'{name}' disappeared while it was extracted, and nothing more was cut. {cause}, \
                 and a quarantine can give it back. {}",
                self.released()
            );
        }
        anyhow!(
            "'{name}' disappeared while it was extracted. {cause}. {}, and nothing more was \
             cut. {}",
            self.held(),
            if_trusted(self.restorable)
        )
    }

    /// The file could not be looked at, opened or read.
    fn unread(&self, e: io::Error) -> anyhow::Error {
        self.report(platform::unread_cause(&e), e)
    }

    /// What to say about `e`, which the system gave for `cause`.
    fn report(&self, cause: platform::Unread, e: io::Error) -> anyhow::Error {
        let name = self.name.display();
        let again = match self.from {
            0 => "Run the same command again to extract it again".to_string(),
            from => format!("Run the same command again to go on from byte {from} of it"),
        };
        let report = match cause {
            platform::Unread::Removed => return self.gone(),
            platform::Unread::Blocked if self.from > 0 => format!(
                "'{name}' was blocked by antivirus software while it was extracted, so it could \
                 not be read back, and nothing more was cut. The archive data behind the {} \
                 bytes at its start is already released, so the file at {} is the only copy of \
                 them. {}",
                self.from,
                self.at.display(),
                if_trusted(false)
            ),
            platform::Unread::Blocked => format!(
                "'{name}' was blocked by antivirus software after it was extracted, so it could \
                 not be read back. {}, and nothing more was cut. {}",
                self.held(),
                if_trusted(self.restorable)
            ),
            platform::Unread::Held => format!(
                "'{name}' could not be read back after it was extracted, because another \
                 program has the file open. Nothing more was cut from the archive. {again}{}",
                if_it_persists(self.restorable)
            ),
            platform::Unread::Other => format!(
                "'{name}' could not be read back after it was extracted, so nothing more was \
                 cut from the archive. {again}{}",
                if_it_persists(self.restorable)
            ),
        };
        anyhow::Error::new(e).context(Explained(report))
    }

    /// The file could not be opened or flushed before its batch was
    /// claimed. Only a whole file is ever waiting for its flush.
    fn unflushed(&self, e: io::Error) -> anyhow::Error {
        self.unflushed_as(platform::unread_cause(&e), e)
    }

    /// What to say about a flush that failed with `e`, which the system
    /// gave for `cause`.
    fn unflushed_as(&self, cause: platform::Unread, e: io::Error) -> anyhow::Error {
        let name = self.name.display();
        let again = "Run the same command again to extract it again";
        let persists = if_it_persists(self.restorable);
        let report = match cause {
            platform::Unread::Removed => return self.gone(),
            platform::Unread::Blocked => {
                let what = format!("'{name}'");
                return blocked_if(|_| true, anyhow::Error::new(e), &what, self.restorable);
            }
            platform::Unread::Held => format!(
                "'{name}' could not be flushed to disk after it was extracted, because another \
                 program has the file open. Nothing more was cut from the archive. \
                 {again}{persists}"
            ),
            platform::Unread::Other => format!(
                "'{name}' could not be flushed to disk after it was extracted, so nothing more \
                 was cut from the archive. {again}{persists}"
            ),
        };
        anyhow::Error::new(e).context(Explained(report))
    }

    /// Checks that what is at the path is what the run wrote: there, a file
    /// and not a link, and `len` bytes long.
    fn check(&self) -> Result<()> {
        let name = self.name.display();
        let (from, len) = (self.from, self.len);
        // Never follows a link: what matters is what sits at the name.
        let meta = match fs::symlink_metadata(self.at) {
            Ok(meta) => meta,
            Err(e) => return Err(self.unread(e)),
        };
        if !meta.is_file() {
            let what = format!("'{name}' is no longer a file after it was extracted");
            if from > 0 {
                bail!("{what}. {}", self.released());
            }
            bail!(
                "{what}, but the archive has a file there. The archive still holds it, so move \
                 what is in its place away and run the same command again"
            );
        }
        if meta.len() != len {
            let what = match self.part {
                true => format!("{len} bytes of it were written"),
                false => format!("the archive records {len} bytes"),
            };
            let what = format!(
                "'{name}' changed while it was extracted: {what}, but the file has {}",
                meta.len()
            );
            if from == 0 {
                bail!(
                    "{what}. The archive still holds it, so move it away and run the same \
                     command again"
                );
            }
            if meta.len() < from {
                bail!("{what}. {}", self.released());
            }
            bail!(
                "{what}. The archive still holds everything past byte {from} of it, so run the \
                 same command again to extract that part again"
            );
        }
        Ok(())
    }
}

/// The report of a file that could not be read back or written, put in
/// front of the system's own error, so that nothing further up explains the
/// same failure a second time.
#[derive(Debug)]
struct Explained(String);

impl std::fmt::Display for Explained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// An error from writing `what` that antivirus software caused, which
/// Windows reports with codes of its own: Microsoft Defender gave one while
/// a file was being finished, when it was tried. Nothing of the batch is
/// claimed, so the archive still holds it.
fn blocked(e: anyhow::Error, what: &str, restorable: bool) -> anyhow::Error {
    let refused = |io: &io::Error| platform::unread_cause(io) == platform::Unread::Blocked;
    blocked_if(refused, e, what, restorable)
}

/// [`blocked`], with `refused` telling which errors are a scanner's.
fn blocked_if(
    refused: impl Fn(&io::Error) -> bool,
    e: anyhow::Error,
    what: &str,
    restorable: bool,
) -> anyhow::Error {
    let by_antivirus = e
        .chain()
        .filter_map(|c| c.downcast_ref::<io::Error>())
        .any(refused);
    if !by_antivirus || e.downcast_ref::<Explained>().is_some() {
        return e;
    }
    e.context(Explained(format!(
        "antivirus software stopped {what} from being extracted, and nothing more was cut from \
         the archive. {}",
        if_trusted(restorable)
    )))
}

/// The name a file a run wrote is under when it is read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    /// Its own, as the archive names it.
    Final,
    /// Its part name, as a streamed file has at a resume point.
    Part,
    /// Its name plus [`DAMAGED_SUFFIX`]: what decoded of a damaged entry,
    /// which a run that goes past damage is about to keep as the only copy.
    /// It is read back like any other file, against the bytes that were
    /// written to it.
    Damaged,
}

/// What a batch or a stream hands to its commit.
#[derive(Default)]
struct Extracted {
    links: Vec<Link>,
    /// What the run wrote and has not read back yet. Empty when it doesn't
    /// read back; see [`Run::reads_back`].
    written: Vec<Written>,
    /// For a stream, the folders it wrote into after its last resume point,
    /// which flushed the ones before. `None`: every folder of the batch.
    folders: Option<Vec<PathBuf>>,
}

/// A file as a run wrote it, or the stretch of a streamed one since its last
/// resume point: what must still be at its path when the archive bytes it
/// was decoded from are freed. The checksum is of the bytes handed to the
/// file, taken as they were written, so reading them back needs nothing from
/// the archive. CRC-32 is what the tree already has and the formats
/// themselves rely on; it tells a file that was removed, replaced or stored
/// wrongly from the one written, and is no defence against a file crafted to
/// match.
struct Written {
    /// As the archive names it, relative to the output folder.
    path: PathBuf,
    /// The name it is under right now.
    at: At,
    /// Where the bytes to read back begin. What comes before was read back
    /// at an earlier point, and its archive bytes are freed.
    from: u64,
    /// The file's length now.
    len: u64,
    /// CRC-32 of the bytes from `from` to `len`.
    crc: u32,
    /// CRC-32 of the bytes before `from`, where the resume point in force
    /// holds one: a streamed ZIP entry's does, a compressed tar's does not.
    /// They are not read back, since nothing could extract them again, but
    /// when the stretch after them does not match, this tells a file that
    /// was replaced from one that changed past the point only.
    head: Option<u32>,
    /// The archive gives the file a mode its owner can't read with, so
    /// opening it may be refused. Its length is still checked.
    unreadable: bool,
}

/// Whether the mode the archive gives `item` keeps its owner from opening
/// the file again, which only some systems apply.
fn owner_cannot_read(item: &Item) -> bool {
    platform::mode_hides(item.mode)
}

/// `HATCHZIP_NO_READ_BACK=1` switches the read back off, in release builds
/// too: files are then only checked for being there with their length, as
/// for a kept archive. It is for finding out whether the read back is what
/// stops or slows a run, not an option, so no front end offers it.
fn no_read_back() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("HATCHZIP_NO_READ_BACK").is_some_and(|v| v == "1"))
}

/// CRC-32 of `file` from its start up to byte `len`, or of all of it if it
/// is shorter, read the way a read back reads. A stop request ends it with
/// [`io::ErrorKind::Interrupted`].
fn crc_of_start(file: &mut File, len: u64, buf: &mut [u8], stop: &AtomicBool) -> io::Result<u32> {
    file.seek(SeekFrom::Start(0))?;
    let mut crc = crc32fast::Hasher::new();
    let mut left = len;
    while left > 0 {
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let want = left.min(buf.len() as u64) as usize;
        match platform::read_back_read(file, &mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => {
                crc.update(&buf[..n]);
                left -= n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(crc.finalize())
}

impl Written {
    /// Where it is right now, relative to the output folder.
    fn on_disk(&self) -> PathBuf {
        match self.at {
            At::Final => self.path.clone(),
            At::Part => part_path(&self.path),
            At::Damaged => damaged_path(&self.path),
        }
    }

    fn at(&self, out: &Path) -> PathBuf {
        out.join(self.on_disk())
    }

    /// Reads the file from its path, not through the handle that wrote it,
    /// which would still reach a file that was removed or replaced. Right
    /// after the flush these bytes usually come from the system's cache, so
    /// this shows what the system holds at that name, not what the medium
    /// would return after a restart.
    ///
    /// Another program that has the file open or locked for a moment is
    /// waited for, where a system refuses a read for that. A stop request
    /// ends the read with an error [`is_interrupt`] knows, and nothing is
    /// claimed. The bytes read are not reported as progress: the progress
    /// callback counts output towards the archive's total, which they are
    /// not.
    fn read_back(&self, checking: &Checking, buf: &mut [u8]) -> Result<()> {
        let at = self.at(checking.out);
        // A damaged entry is only ever on disk as its `.damaged` file, so
        // that is the name a person can look for.
        let shown = match self.at {
            At::Damaged => self.on_disk(),
            At::Final | At::Part => self.path.clone(),
        };
        let name = shown.display();
        let on_disk = OnDisk {
            name: &shown,
            at: &at,
            from: self.from,
            len: self.len,
            part: self.at != At::Final,
            restorable: checking.restorable,
        };
        on_disk.check()?;
        crate::fsutil::log_step("read-back", &at);
        let mut file = match platform::read_back_open(&at) {
            Ok(file) => file,
            Err(e) if self.unreadable && e.kind() == io::ErrorKind::PermissionDenied => {
                return Ok(());
            }
            Err(e) => return Err(on_disk.unread(e)),
        };
        file.seek(SeekFrom::Start(self.from))
            .map_err(|e| on_disk.unread(e))?;
        let mut crc = crc32fast::Hasher::new();
        let mut read = 0u64;
        loop {
            if checking.stop.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            match platform::read_back_read(&mut file, buf) {
                Ok(0) => break,
                Ok(n) => {
                    read += n as u64;
                    crc.update(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(on_disk.unread(e)),
            }
        }
        if read == self.len - self.from && crc.finalize() == self.crc {
            return Ok(());
        }
        let what = format!(
            "'{name}' does not read back as it was written: another program changed it, or the \
             disk did not store it correctly"
        );
        let from = self.from;
        if from == 0 {
            if self.at == At::Final {
                bail!(
                    "{what}. The archive still holds it, and nothing more was cut. If this \
                     extraction wrote it, delete or move '{name}' and start the extraction again{}",
                    if_it_persists(checking.restorable)
                );
            }
            bail!(
                "{what}. The archive still holds it, and nothing more was cut, so start the \
                 extraction again to extract it again{}",
                if_it_persists(checking.restorable)
            );
        }
        // Only the bytes past the point were compared. Whether the ones
        // before it are still what was written decides what a rerun can do,
        // so they are looked at now, where there is a checksum to go by.
        let start = match self.head {
            Some(expected) => match crc_of_start(&mut file, from, buf, checking.stop) {
                Ok(crc) => Some(crc == expected),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e.into()),
                Err(_) => None,
            },
            None => None,
        };
        match start {
            Some(true) => bail!(
                "{what}. It differs past byte {from}, which the archive still holds, and the \
                 {from} bytes before that are as they were written. Nothing more was cut, so \
                 start the extraction again to extract that part again"
            ),
            Some(false) => bail!(
                "{what}. The {from} bytes at its start differ as well, and the archive data \
                 behind them is already released, so they cannot be extracted again. Nothing \
                 more was cut. Put the file back as it was at {}, then start the extraction \
                 again",
                at.display()
            ),
            None => bail!(
                "{what}. The archive still holds everything past byte {from} of it, and the \
                 {from} bytes before that were not compared. Nothing more was cut, so start the \
                 extraction again to extract the part past byte {from} again"
            ),
        }
    }
}

/// The snapshot file the journal does not name (`in_force` is the one it
/// does), for a walk to write its decoder's state to: see
/// `SolidWalker::keep_state`.
struct StateFile<'a> {
    paths: &'a Paths,
    in_force: Option<u8>,
}

impl archive::StateFile for StateFile<'_> {
    fn keep(&mut self, state: &[u8]) -> Result<archive::Kept> {
        let (slot, path) = self.keep_from(&mut |to| Ok(to.write_all(state)?))?;
        let read_back =
            fs::read(&path).with_context(|| format!("reading back {}", path.display()))?;
        Ok(archive::Kept { slot, read_back })
    }

    fn keep_from(&mut self, write: archive::StateWriter<'_>) -> Result<(u8, PathBuf)> {
        let slot = match self.in_force {
            Some(0) => 1,
            _ => 0,
        };
        let path = &self.paths.state[usize::from(slot)];
        write_state(path, write)?;
        Ok((slot, path.clone()))
    }
}

fn write_state(path: &Path, write: archive::StateWriter<'_>) -> Result<()> {
    // Written beside and renamed over, as the journal is: whatever is at the
    // name, a link planted there included, is replaced, never written
    // through, and the file and its name are flushed.
    fsutil::write_atomic_from(path, write).map_err(|e| {
        let e = e.context(format!(
            "saving the decoder state for a resume point to {}",
            path.display()
        ));
        if is_disk_full(&e) {
            e.context(
                "there is not enough room left next to the archive for the decoder state; \
                 free some space and run the same command again",
            )
        } else {
            e
        }
    })?;
    crash_point("stream-after-state");
    // Tests: a disk that gives back other bytes than it was given, which
    // the check must catch.
    if cfg!(debug_assertions) && std::env::var_os("HATCHZIP_SPOIL_STATE").is_some() {
        let mut spoiled = fs::read(path)?;
        if std::env::var("HATCHZIP_SPOIL_STATE").as_deref() == Ok("append") {
            spoiled.push(1);
        } else if let Some(b) = spoiled.last_mut() {
            *b ^= 1;
        }
        fs::write(path, spoiled)?;
    }
    Ok(())
}

/// Reads back every file of `written`, on as many threads as wrote them
/// when `together`, otherwise one after the other. Any that fails stops the
/// run before the journal claims it.
fn read_back(written: &[Written], checking: Checking, together: bool) -> Result<()> {
    if together {
        return written
            .par_iter()
            .try_for_each_init(|| vec![0; BUF_SIZE], |buf, w| w.read_back(&checking, buf));
    }
    if written.is_empty() {
        return Ok(());
    }
    let mut buf = vec![0; BUF_SIZE];
    written
        .iter()
        .try_for_each(|w| w.read_back(&checking, &mut buf))
}

/// Hands every file of `written` to [`meddle`], in a debug build.
fn meddle_written(out: &Path, written: &[Written]) {
    if !cfg!(debug_assertions) {
        return;
    }
    for w in written {
        meddle(out, &w.on_disk());
    }
}

/// Lets the test suite remove, shorten or replace a file the run wrote,
/// between it reaching the disk and the check before the journal claims it,
/// as antivirus software or a failing disk might. The file is named as it
/// is on disk at that moment, relative to the output folder, so a streamed
/// file has its part name at a resume point and its own at the commit.
/// `HATCHZIP_CHANGE_AFTER` lets it pass that many checks before.
fn meddle(out: &Path, on_disk: &Path) {
    if !cfg!(debug_assertions) {
        return;
    }
    let at = &out.join(on_disk);
    let named = |how: &&str| {
        std::env::var_os(format!("HATCHZIP_{how}_AFTER_EXTRACT"))
            .is_some_and(|path| Path::new(&path) == on_disk)
    };
    let Some(how) = ["REMOVE", "TRUNCATE", "REPLACE"].into_iter().find(named) else {
        return;
    };
    static PASSED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if PASSED.fetch_add(1, Ordering::Relaxed) < test_knob("HATCHZIP_CHANGE_AFTER").unwrap_or(0) {
        return;
    }
    match how {
        "REMOVE" => {
            let _ = fs::remove_file(at);
        }
        "TRUNCATE" => {
            if let Ok(file) = fs::OpenOptions::new().write(true).open(at)
                && let Ok(meta) = file.metadata()
            {
                let _ = file.set_len(meta.len().saturating_sub(1));
            }
        }
        _ => {
            // Another file of the same length at the name, differing in
            // its last byte only, so nothing but its content tells them
            // apart. The run may still hold the original open, which a
            // rename gets past on every system.
            let Ok(mut data) = fs::read(at) else {
                return;
            };
            let Some(last) = data.last_mut() else {
                return;
            };
            *last = !*last;
            let aside = at.with_extension("hatchzip-test-aside");
            if fs::rename(at, &aside).is_ok() {
                let _ = fs::write(at, data);
                let _ = fs::remove_file(aside);
            }
        }
    }
}

/// A run that crashed after deleting the archive but before cleaning up only
/// has its links and side files left to deal with; `session::open` hands
/// one over only once every entry is journaled as extracted.
pub fn finish_orphaned(journal: &mut Journal, paths: &Paths) -> Result<Finished> {
    // The name proves nothing about which file is there now, so only the
    // front end that holds the archive open empties it: a held run through
    // the file it was opened with, a run by path through
    // [`finish_orphaned_leaving`].
    if journal.leave_archive && !journal.emptied && !journal.held_run {
        bail!(
            "every entry of {} is extracted, and the archive is left for the app that started \
             the extraction to empty with the file it holds open. Finish it in that app. Nothing \
             was modified",
            journal.active_parts()[0].0.display()
        );
    }
    finish_orphaned_with(journal, paths, None)
}

/// [`finish_orphaned`] for a run whose front end deletes the archive itself
/// ([`crate::session::begin_leaving_archive`]): `archive` is the archive as
/// that front end holds it open, which is what gets emptied. Nothing is
/// opened by the name in the journal, which may be another file by now.
/// Stops at [`Journal::emptied`], as the run would have.
pub fn finish_orphaned_leaving(
    journal: &mut Journal,
    paths: &Paths,
    archive: &File,
) -> Result<Finished> {
    if !journal.leave_archive {
        bail!(
            "the extraction of {} deletes its archive itself, so it is finished without one. \
             Nothing was modified",
            journal.active_parts()[0].0.display()
        );
    }
    // That one is emptied through the file it was opened with, whose
    // identity was checked; see [`finish_orphaned`].
    if journal.held_run {
        bail!(
            "the extraction of {} was handed its archive open, and is finished with the file \
             it is handed again. Nothing was modified",
            journal.active_parts()[0].0.display()
        );
    }
    // Only a run with every entry out is finished; one with entries left
    // still needs what the archive holds.
    if !journal.done {
        bail!(
            "the extraction of {} has entries left to extract, so it is resumed, not finished. \
             Nothing was modified",
            journal.active_parts()[0].0.display()
        );
    }
    finish_orphaned_with(journal, paths, Some(archive))
}

fn finish_orphaned_with(
    journal: &mut Journal,
    paths: &Paths,
    archive: Option<&File>,
) -> Result<Finished> {
    journal.check_merge_input()?;
    let volume_bindings = journal.volume_bindings()?;
    if volume_bindings.is_some() {
        crate::archive::storage::check_volume_folders(journal.active_parts())?;
    }
    let out = journal.output.clone();
    // Everything was done; only the front end's part is left, and nothing
    // here can do it or would ever clean up after it.
    if journal.emptied {
        bail!(
            "every entry of {} is extracted into {}, and the archive was left for the app that \
             started the extraction to delete. Finish it in that app, or delete {} and {}",
            journal.active_parts()[0].0.display(),
            out.display(),
            journal.active_parts()[0].0.display(),
            journal.side_files(paths)
        );
    }
    // An archive handed over open is held locked and checked once more for
    // the rest. It is never cut here unless its run leaves it to the front
    // end, which asked for it emptied: past the last commit too little of
    // it is left to tell it from another file by its bytes, and whoever
    // handed it over deletes it.
    let held = if journal.held_run {
        Some(journal.reopen_storage(true)?)
    } else {
        None
    };
    check_pending_replacements(journal, paths)?;
    let renamed = renamed_symlinks(journal);
    // After the checkpoint the individual link names are no longer available.
    let check_targets =
        journal.links.is_empty() && !journal.renamed.is_empty() && puts_files_back(journal);
    let (beside, link_warning) =
        make_links_and_settle(journal, paths, &out, &ActivityMonitor::default())?;
    let mut warning = download_mark::join(set_folders(journal, paths, &out)?, link_warning);
    if check_targets {
        warning = download_mark::join(warning, Some(
            "Some paths were renamed. Check any symbolic links to them because their targets were left unchanged".into(),
        ));
    }
    let mut done = Finished::of(journal, warning, &out, beside, renamed);
    if journal.leave_archive {
        // Every entry is out, so what the archive still holds can go; the
        // file itself is the front end's to delete.
        match (archive, &held) {
            (Some(file), _) => empty_archive(journal, file)?,
            (None, Some(storage)) => {
                if let Some(path) = storage.hard_linked() {
                    bail!(
                        "every entry is extracted, but {} has another hard link now, which \
                         emptying it would empty as well. Nothing was modified",
                        path.display()
                    );
                }
                storage.cut_to(0).context("emptying the archive")?;
                storage.sync_first().context("emptying the archive")?;
            }
            (None, None) => bail!(
                "the archive of {} is emptied only through the file the app holds open. \
                 Nothing was modified",
                journal.active_parts()[0].0.display()
            ),
        }
        drop(held);
        mark_emptied(journal, paths)?;
        return Ok(done);
    }
    // The final commit was interrupted before the archive was removed, and
    // all of it is free to go now. A kept archive stays.
    if journal.done && !journal.keep && !journal.held_run {
        journal.check_merge_input()?;
        if let Some(ids) = volume_bindings {
            crate::archive::storage::remove_bound_volumes(journal.active_parts(), &ids)?;
        } else if let Some(volumes) = &journal.volumes_out {
            done.leave(volumes.remove(&journal.parts, archive::rar_volumes::Removal::Resume)?);
        } else {
            for (part, _) in &journal.parts {
                match fs::remove_file(part) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        return Err(e).with_context(|| format!("deleting {}", part.display()));
                    }
                    _ => {}
                }
            }
        }
    }
    paths.remove()?;
    Ok(done)
}

/// `links` as they are made. A tar of a tree copied with `cp -al`, or by a
/// backup tool that links what did not change, has hard links to symbolic
/// links. Such a name is made as a symbolic link of its own to the same
/// target, which reads the same and is found again by a resumed run as
/// every other symbolic link is.
pub(crate) fn as_made(links: &[Link]) -> Vec<Link> {
    let soft: HashMap<&Path, &Path> = links
        .iter()
        .filter(|l| l.kind == LinkKind::Symbolic)
        .map(|l| (l.path.as_path(), l.target.as_path()))
        .collect();
    links
        .iter()
        .map(|l| {
            match soft
                .get(l.target.as_path())
                .filter(|_| l.kind != LinkKind::Symbolic)
            {
                Some(target) => Link {
                    path: l.path.clone(),
                    target: target.to_path_buf(),
                    kind: LinkKind::Symbolic,
                    target_hash: None,
                    copy_mode: None,
                    copy_mtime: None,
                },
                None => l.clone(),
            }
        })
        .collect()
}

fn puts_files_back(journal: &Journal) -> bool {
    !journal.shared
        && journal
            .replace
            .as_ref()
            .is_some_and(|r| !r.merge && (!r.keep.is_empty() || !r.both.is_empty()))
}

/// Only older writers can leave links listed after putting an original back.
/// There is no safe way to infer their progress from the names on disk.
pub(crate) fn check_pending_replacements(journal: &Journal, paths: &Paths) -> Result<()> {
    if journal.folders_left || !puts_files_back(journal) {
        return Ok(());
    }
    let links = as_made(&journal.links);
    let out = &journal.output;
    if journal.links_retired_before_settle {
        // RAR verifies pending references by digest and preserves published
        // ones even if their target has since been edited.
        for pending in links
            .iter()
            .filter(|l| l.kind != LinkKind::Symbolic && l.target_hash.is_none())
        {
            let path = out.join(&pending.target);
            journal
                .owned
                .get(&pending.target)
                .with_context(|| format!("Missing file record for {}", path.display()))?
                .check_finished(&path)?;
        }
        return Ok(());
    }
    let r = journal.replace.as_ref().unwrap();
    let restored: HashSet<_> = r.keep.iter().chain(&r.both).collect();
    let Some(link) = links.iter().find(|l| {
        l.kind != LinkKind::Symbolic && (restored.contains(&l.path) || restored.contains(&l.target))
    }) else {
        return Ok(());
    };
    let aside = replace::folder(out);
    let next = if journal.keep {
        format!(
            "The archive was kept. To discard progress, run hatchzip restore on {} with -o {}",
            paths.archive.display(),
            out.display()
        )
    } else {
        format!(
            "The archive {} was extracted in place and hatchzip restore cannot rebuild it. \
             Verify the output and recover any originals first. Then remove the progress files \
             and use rmdir only on the empty backup folder",
            paths.archive.display()
        )
    };
    bail!(
        "All file data has been extracted into {}, but an original may already be back in place. \
         Check the links, including {} (target {}). Preserve any originals in {}. \
         The progress files are {}. {next}",
        out.display(),
        out.join(&link.path).display(),
        link.target.display(),
        aside.display(),
        journal.side_files(paths)
    )
}

/// Makes the links and puts the replaced files back, unless an earlier run
/// got past them. With folders still to set, the journal then says only
/// they are left, so a resume never makes a link again inside a folder
/// whose mode no longer lets it.
fn make_links_and_settle(
    journal: &mut Journal,
    paths: &Paths,
    out: &Path,
    activity: &ActivityMonitor,
) -> Result<(Vec<replace::Beside>, Option<String>)> {
    activity.set(Activity::Finishing);
    if journal.folders_left {
        return Ok((
            Vec::new(),
            LinkReport::default().settled_warning(journal, out, false),
        ));
    }
    if !journal.links.is_empty() {
        activity.set(Activity::MakingLinks);
    }
    // A skipped target has no verified output. Never use a file someone
    // else may have put at its name, even on a later resume.
    let mut skipped = false;
    let report = if journal.shared {
        let links = make_way_for_links(journal, paths, out)?;
        make_final_links(&links, out, None)?
    } else {
        let mut links = as_made(&journal.links);
        skipped = skip_damaged_targets(&mut links, &journal.damaged);
        if journal.replace.as_ref().is_some_and(|r| r.merge) {
            // A missing backup can mean the user moved it. Only the saved
            // transition to settlement proves all links were published.
            if journal.settling.is_empty() {
                let report = make_recorded_links(&links, journal, paths, out)
                    .context("finishing links. Check the destination and resume extraction")?;
                // Every link is durable now. Once settlement starts its target
                // may be back under the original name, so never redo links.
                journal.link_stages.clear();
                for rel in &journal.replace.as_ref().unwrap().both {
                    let from = replace::folder(out).join(rel);
                    journal
                        .settling
                        .insert(rel.clone(), crate::ownership::reserve(&from)?);
                }
                journal.save(paths)?;
                report
            } else {
                LinkReport::default()
            }
        } else {
            let report = make_final_links(&links, out, Some((journal, paths)))?;
            // Only plain Replace authorized discarding every original.
            // A legacy choice journal cannot identify a renamed backup.
            if !journal.links_retired_before_settle
                && journal.discard_backups.is_empty()
                && journal
                    .replace
                    .as_ref()
                    .is_some_and(|r| r.keep.is_empty() && r.both.is_empty())
            {
                replace::remove_legacy_backups(out, &links)?;
            }
            if !links.is_empty() && puts_files_back(journal) {
                // The links and their folders are durable. Once settlement
                // begins a target's old name can hold the person's file.
                journal.links.clear();
                journal.owned.clear();
                journal.save(paths)?;
            }
            if puts_files_back(journal) {
                crash_point("before-settle");
            }
            report
        }
    };
    activity.set(Activity::Finishing);
    // Before the journal goes, so a crash in between deletes the rest on
    // resume rather than leaving it.
    let mut beside = Vec::new();
    if let Some(r) = &journal.replace
        && !(r.merge && r.both.is_empty())
    {
        let choices = r.without_skipped(&journal.skipped_references);
        let kept = replace::return_skipped(out, &journal.skipped_references)?;
        beside = replace::settle(
            out,
            &choices,
            journal.shared,
            &journal.owned,
            &journal.settling,
            &journal.skip_outputs,
        )?;
        if !kept {
            replace::remove_recorded(out, &journal.discard_backups)?;
            replace::remove_emptied(out)?;
        }
    }
    if journal.folders.is_some() {
        journal.folders_left = true;
        journal.save(paths)?;
    }
    Ok((beside, report.settled_warning(journal, out, skipped)))
}

pub(crate) fn skip_damaged_targets(links: &mut Vec<Link>, damaged: &[DamagedEntry]) -> bool {
    let before = links.len();
    let damaged: HashSet<_> = damaged.iter().map(|d| d.path.as_path()).collect();
    links.retain(|l| l.kind == LinkKind::Symbolic || !damaged.contains(l.target.as_path()));
    links.len() != before
}

#[derive(Default, Debug)]
pub(crate) struct LinkReport {
    copied: bool,
    changed: BTreeSet<PathBuf>,
}

impl LinkReport {
    fn settled_warning(mut self, journal: &Journal, out: &Path, skipped: bool) -> Option<String> {
        self.changed
            .extend(journal.skipped_references.iter().cloned());
        let kept = journal.replace.is_some()
            && self
                .changed
                .iter()
                .any(|p| replace::set_aside_holds(out, p));
        download_mark::join(
            self.warning(skipped),
            kept.then(|| {
                format!(
                    "some names are already in use. The original files are in {}",
                    replace::FOLDER
                )
            }),
        )
    }

    pub(crate) fn warning(self, skipped: bool) -> Option<String> {
        let warning = self.copied.then(|| {
            "The destination could not create hard links, so HatchZip made independent copies \
             instead"
                .to_owned()
        });
        let skipped = skipped.then(|| "Links and copies of damaged files were skipped".to_owned());
        let changed = (!self.changed.is_empty()).then(|| {
            let names = self
                .changed
                .iter()
                .map(|p| format!("'{}'", one_line(p)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Skipped {names} because the extracted target changed")
        });
        download_mark::join(download_mark::join(warning, skipped), changed)
    }
}

/// Sets the saved folders' permissions and times. The journal stays until
/// they are set, so a crash before the end sets them again on resume. Every
/// file is safe by now, so a list that can't be read doesn't stop the run: it
/// gets a warning, which can only count the folders, since only the list names
/// them.
fn set_folders(journal: &Journal, paths: &Paths, out: &Path) -> Result<Option<String>> {
    let Some(saved) = journal.folders else {
        return Ok(None);
    };
    crash_point("before-folders");
    let list = match folders::load(&paths.folders, saved) {
        Ok(list) => list,
        Err(e) => {
            let folders = match saved.count {
                1 => "1 folder".to_string(),
                n => format!("{n} folders"),
            };
            return Ok(Some(format!(
                "{e:#}, so {folders} in {} kept the default permissions and modified times",
                out.display()
            )));
        }
    };
    let kept = folders::apply(&list, out)?;
    crash_point("after-folders");
    Ok(folders::refused_warning(&kept, out))
}

/// The last step of a run, when every file is extracted and the archive is
/// gone: links still need to be made and flushed. The journal keeps the
/// links so a resumed run can finish them.
fn make_final_links(
    links: &[Link],
    out: &Path,
    progress: Option<(&mut Journal, &Paths)>,
) -> Result<LinkReport> {
    let made = if let Some((journal, paths)) = progress {
        make_recorded_links(links, journal, paths, out)
    } else {
        make_each(links, out, |link| {
            make_new_link(link, out).map(|()| Some(false))
        })
    };
    made.map_err(|e| {
        anyhow!(
            "every file is extracted, but {e:#}\nThe links are kept. Resolve the problem shown for \
             each one, for example by moving or renaming a folder that is in the way, then \
             resume the extraction"
        )
    })
}

/// Makes and flushes `links` for a stream without a journal. A symbolic link
/// that was made is made again on retry. A hard link already in place is
/// flushed again without replacing it.
pub(crate) fn make_links(links: &[Link], out: &Path) -> Result<bool> {
    make_each(links, out, |link| make_link(link, out, None).map(Some)).map(|report| report.copied)
}

/// In a shared folder, what is at a link's path belongs to the folder's
/// person unless it is that very link. Whatever else is there is moved
/// aside to be kept next to the link, journaled before it moves, as
/// [`crate::session::reconcile`] does for files. Returns the links still to
/// make: not one a run before this already made and settled.
fn make_way_for_links(journal: &mut Journal, paths: &Paths, out: &Path) -> Result<Vec<Link>> {
    let aside = replace::folder(out);
    let mut todo = Vec::new();
    let mut newcomers = Vec::new();
    for link in as_made(&journal.links) {
        let path = out.join(&link.path);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            todo.push(link.clone());
            continue;
        };
        if link.kind == LinkKind::Symbolic && platform::symlink_is_ours(&path, &link.target) {
            continue;
        }
        let listed = journal
            .replace
            .as_ref()
            .is_some_and(|r| r.keep.iter().chain(&r.both).any(|p| *p == link.path));
        // Settled by a run that stopped after it: the person's file is
        // back at the path and the link next to it.
        if listed && fs::symlink_metadata(aside.join(&link.path)).is_err() {
            continue;
        }
        if meta.is_dir() {
            bail!(
                "every file is extracted, but a folder is at {}, where the archive has a link. \
                 Move the folder, then run the same command again",
                path.display()
            );
        }
        newcomers.push(link.path.clone());
        todo.push(link.clone());
    }
    if !newcomers.is_empty() {
        let r = journal.replace.get_or_insert(crate::journal::Replace {
            merge: false,
            moved: true,
            keep: Vec::new(),
            both: Vec::new(),
        });
        for rel in &newcomers {
            r.keep.retain(|p| p != rel);
            if !r.both.contains(rel) {
                r.both.push(rel.clone());
            }
        }
        journal.save(paths)?;
        replace::move_aside(out, &newcomers)?;
    }
    Ok(todo)
}

/// A retry may find a finished link or a copy that stopped before publication.
/// Neither a matching target nor a matching prefix identifies its creator.
pub(crate) fn make_recorded_links(
    links: &[Link],
    journal: &mut Journal,
    paths: &Paths,
    out: &Path,
) -> Result<LinkReport> {
    let merging = journal.replace.as_ref().is_some_and(|r| r.merge);
    let report = make_each(links, out, |link| {
        // A Skip record is saved only after publication and flush. Recreating
        // a symbolic link here would invalidate its recorded file number.
        if journal.skip_outputs.contains_key(&link.path) {
            return Ok(Some(false));
        }
        // Only a pending reference needs its source. An edit after a crash
        // must not prevent the remaining archive entries from coming out.
        if let Some(expected) = link.target_hash {
            if journal.skipped_references.contains(&link.path) {
                return Ok(None);
            }
            if let Some(fallback) = published_reference(link, journal, out)? {
                return Ok(Some(fallback));
            }
            if reference_hash(out, &link.target)? != expected {
                return Ok(None);
            }
        }
        // Ordinary copies need the same reservation as merge copies.
        // Their final mode may require unlocking them on retry.
        if !merging && link.kind != LinkKind::Copy {
            let fallback = (journal.format == archive::RAR && link.kind == LinkKind::Hard)
                .then_some((&mut *journal, paths));
            return make_link(link, out, fallback).map(Some);
        }
        make_recorded_link(link, journal, paths, out)?;
        Ok(Some(
            link.kind == LinkKind::Hard
                && !platform::same_file(&out.join(&link.path), &out.join(&link.target)),
        ))
    })?;
    for path in &report.changed {
        remove_reference_parts(journal, out, path)?;
    }
    for link in links.iter().filter(|l| {
        restricted_copy(l)
            && journal.link_stages.contains_key(&l.path)
            && !report.changed.contains(&l.path)
    }) {
        let file = checked_copy(link, out, journal)?;
        platform::apply_mode(&file, link.copy_mode)
            .and_then(|()| platform::flush_link_copy(&file))
            .with_context(|| format!("setting permissions on {}", link.path.display()))?;
    }
    // Until publication is durable a part can have been moved by hand.
    // Keep its reservation until the final name and permissions are flushed.
    let mut changed = false;
    for link in links {
        if link.target_hash.is_some() {
            changed |= journal.link_stages.remove(&link.path).is_some();
        }
    }
    for path in &report.changed {
        changed |= journal.skipped_references.insert(path.clone());
    }
    if puts_files_back(journal) {
        let keep: HashSet<_> = journal.replace.as_ref().unwrap().keep.iter().collect();
        for link in links {
            if keep.contains(&link.path)
                && !journal.skipped_references.contains(&link.path)
                && !journal.skip_outputs.contains_key(&link.path)
            {
                let path = out.join(&link.path);
                let record = replace::SkipOutput::record(&path, link.target_hash)
                    .with_context(|| format!("recording the extracted link {}", path.display()))?;
                journal.skip_outputs.insert(link.path.clone(), record);
                changed = true;
            }
        }
    }
    if changed {
        journal.save(paths)?;
    }
    if !links.is_empty() {
        crash_point("after-final-links");
    }
    Ok(report)
}

fn remove_reference_parts(journal: &Journal, out: &Path, rel: &Path) -> Result<()> {
    let (Some(record), Some(&nonce)) = (journal.owned.get(rel), journal.link_stages.get(rel))
    else {
        return Ok(());
    };
    if link_on_the_way(out, rel).is_some() {
        bail!("cannot clean up {} through a link", rel.display());
    }
    let path = out.join(rel);
    for temp in [part_path(&path), crate::ownership::stage_path(&path, nonce)] {
        match fs::symlink_metadata(&temp) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("checking {}", temp.display())),
            Ok(meta) if !meta.is_file() => continue,
            Ok(_) => {}
        }
        let id = record.at(&temp)?;
        if !crate::session::removed_if_same(out, temp.strip_prefix(out)?, &id)
            .with_context(|| format!("removing {}", temp.display()))?
        {
            bail!(
                "{} changed during cleanup. Check it and resume extraction",
                temp.display()
            );
        }
        fsutil::sync_dir(temp.parent().unwrap())?;
    }
    Ok(())
}

fn make_recorded_link(link: &Link, journal: &mut Journal, paths: &Paths, out: &Path) -> Result<()> {
    use crate::ownership::Created;
    let merging = journal.replace.as_ref().is_some_and(|r| r.merge);
    let path = out.join(&link.path);
    let conflict = || {
        anyhow!(
            "{} or its part name is in use. Move the other file away and resume extraction",
            path.display()
        )
    };
    if link_on_the_way(out, &link.path).is_some()
        || (link.kind != LinkKind::Symbolic && link_on_the_way(out, &link.target).is_some())
    {
        return Err(conflict());
    }
    let part = part_path(&path);
    let recorded = journal.owned.get(&link.path).copied();
    let pending = fs::symlink_metadata(&part).is_ok();
    let target = out.join(&link.target);
    if fs::symlink_metadata(&path).is_ok() {
        if link.kind == LinkKind::Copy {
            check_copy_identity(journal, link, &path)?;
        } else {
            recorded.ok_or_else(conflict)?.at(&path)?;
        }
        let matches = if restricted_copy(link) {
            // Checked on the handle that gets the final mode after flushing.
            true
        } else if link.kind != LinkKind::Symbolic {
            platform::same_file(&path, &target) || same_content(&path, &target)
        } else {
            platform::symlink_is_ours(&path, &link.target)
        };
        if pending || !matches {
            return Err(conflict());
        }
        return Ok(());
    }
    if pending && recorded.is_none() {
        return Err(conflict());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }

    // The link target is already in journal.links. Reserve a private name
    // before creating anything, so the public name is never visible until
    // its identity is durable. A fallback copy uses the same reservation.
    let text = link.kind == LinkKind::Symbolic && platform::TEXT_LINKS;
    let stage = if !pending {
        let nonce = match journal.link_stages.get(&link.path) {
            Some(&nonce) => nonce,
            None => {
                let nonce = crate::ownership::reserve(&path)?;
                journal.link_stages.insert(link.path.clone(), nonce);
                journal.save(paths)?;
                nonce
            }
        };
        let stage = crate::ownership::stage_path(&path, nonce);
        let exists = fs::symlink_metadata(&stage).is_ok();
        if exists && let Some(record) = recorded {
            record.at(&stage)?;
        }
        // An ordinary RAR hard link only reaches this path after the
        // destination refused a native link.
        let native = if link.kind == LinkKind::Copy || !merging {
            false
        } else if link.kind == LinkKind::Hard {
            let source = journal
                .owned
                .get(&link.target)
                .context("hard link target was not recorded")?;
            source.at(&target)?;
            if exists {
                let native = platform::same_file(&stage, &target);
                if native {
                    source.at(&stage)?;
                }
                native
            } else {
                let staged = Link {
                    path: link.path.with_file_name(stage.file_name().unwrap()),
                    ..link.clone()
                };
                match hard_link(out, &staged) {
                    Ok(()) => {
                        source.at(&stage)?;
                        true
                    }
                    Err(e)
                        if platform::no_hard_links(&e)
                            || test_knob("HATCHZIP_NO_HARD_LINKS").is_some() =>
                    {
                        false
                    }
                    Err(e) => return Err(e).context("creating a hard link"),
                }
            }
        } else if !text {
            if exists {
                if !platform::symlink_is_ours(&stage, &link.target) {
                    return Err(conflict());
                }
            } else {
                platform::create_symlink_new(&stage, &link.target)?;
            }
            true
        } else {
            false
        };
        if native {
            crash_point("merge-link-created");
            let id = platform::path_identity(&stage)?;
            let record = Created::new(id, id.size);
            journal.owned.insert(link.path.clone(), record);
            journal.save(paths)?;
            record.at(&stage)?;
            platform::rename_no_replace(&stage, &path)?;
            record.at(&path)?;
            return Ok(());
        }
        Some((stage, exists))
    } else {
        None
    };
    let mut source = if link.kind != LinkKind::Symbolic {
        let file = platform::open_read_no_follow(&target)?;
        if merging {
            journal
                .owned
                .get(&link.target)
                .context("hard link target was not recorded")?
                .check(&target, &platform::file_identity(&file)?)?;
        }
        Some(file)
    } else {
        if !text {
            return Err(conflict());
        }
        None
    };
    let bytes = link.target.to_string_lossy();
    let size = match &source {
        Some(file) => file.metadata()?.len(),
        None => bytes.len() as u64,
    };
    let (mut file, record) = if pending {
        let record = recorded.ok_or_else(conflict)?;
        // A finished copy may already have inherited a read-only mode.
        // Never change its permissions to reopen it. Check the same identity,
        // single name and bytes as for a writable part before publishing.
        let (mut file, read_only) = match platform::open_existing_no_follow(&part) {
            Ok(file) => (file, false),
            Err(e)
                if link.kind != LinkKind::Symbolic
                    && e.kind() == io::ErrorKind::PermissionDenied =>
            {
                (platform::open_read_no_follow(&part)?, true)
            }
            Err(e) => return Err(e.into()),
        };
        let id = platform::file_identity(&file)?;
        record.check(&part, &id)?;
        // A native hard link moved to the part name must never become a
        // writable copy of its own target. Resume only a private prefix.
        if platform::names(&part, &file.metadata()?)? != 1 || id.size > size {
            return Err(conflict());
        }
        if let Some(from) = &mut source {
            if platform::same_file(&part, &target) || !holds_start_of(&part, &target, false) {
                return Err(conflict());
            }
            if read_only {
                if id.size != size {
                    return Err(conflict());
                }
                // The copy was flushed before applying its final mode.
                source = None;
            } else {
                from.seek(SeekFrom::Start(id.size))?;
            }
        } else {
            let mut prefix = vec![0; id.size as usize];
            file.read_exact(&mut prefix)?;
            if !bytes.as_bytes().starts_with(&prefix) {
                return Err(conflict());
            }
        }
        file.seek(SeekFrom::Start(id.size))?;
        (file, record)
    } else {
        let (stage, exists) = stage.context("missing link reservation")?;
        let file = if exists {
            // The reservation protects the name, not the file at it. A kill
            // before the identity was saved leaves no proof it is ours.
            let record = recorded.with_context(|| {
                format!(
                    "{} is not recorded by this extraction. Move it away and resume extraction",
                    stage.display()
                )
            })?;
            let file = platform::open_existing_no_follow(&stage)?;
            record.check(&stage, &platform::file_identity(&file)?)?;
            let meta = file.metadata()?;
            if meta.len() != 0 || platform::names(&stage, &meta)? != 1 {
                return Err(conflict());
            }
            file
        } else {
            create_part(&stage)?
        };
        crash_point("merge-link-unrecorded");
        let record = Created::new(platform::file_identity(&file)?, size);
        journal.owned.insert(link.path.clone(), record);
        journal.save(paths)?;
        crash_point("merge-link-created");
        if record.at(&stage)?.size != 0 {
            return Err(conflict());
        }
        platform::rename_no_replace(&stage, &part)?;
        (file, record)
    };
    let mut refresh = |record: Created, file: &File, name: &Path| -> Result<Created> {
        if let Some(updated) = record.after_copy_step(file, name)? {
            journal.owned.insert(link.path.clone(), updated);
            journal.save(paths)?;
            return Ok(updated);
        }
        Ok(record)
    };
    let mut record = refresh(record, &file, &part)?;
    crash_point("merge-link-part");
    if let Some(from) = &mut source {
        // exFAT can switch from a directory entry number to a cluster
        // number as soon as the empty part gets data. Record that change
        // before copying the rest, so an interrupted copy can resume.
        if size != 0 && file.stream_position()? == 0 {
            io::copy(&mut from.take(64 * 1024), &mut file)?;
            record = refresh(record, &file, &part)?;
            crash_point("merge-link-first-write");
        }
        copy_in_chunks(from, &mut file)?;
        let permissions = from.metadata()?.permissions();
        // Group or other write bits do not mean the owner can reopen it.
        platform::flush_link_copy(&file)?;
        if link.kind == LinkKind::Copy {
            copy_metadata(link, &file)?;
        } else {
            file.set_permissions(permissions)?;
        }
        platform::flush_link_copy(&file)?;
    } else if text {
        let offset = file.stream_position()? as usize;
        file.write_all(&bytes.as_bytes()[offset..])?;
        platform::flush_link_copy(&file)?;
    }
    crash_point("merge-link-copy");
    if record.at(&part)?.size != size {
        return Err(conflict());
    }
    platform::rename_no_replace(&part, &path)?;
    refresh(record, &file, &path)?;
    Ok(())
}

fn reference_hash(out: &Path, target: &Path) -> Result<[u8; 32]> {
    if let Some(via) = link_on_the_way(out, target) {
        bail!(
            "cannot read '{}' through the link '{}'",
            target.display(),
            via.display()
        );
    }
    let path = out.join(target);
    let mut file = platform::open_read_no_follow(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            anyhow!("the extracted target '{}' is missing. Put back the original file and resume extraction", target.display())
        } else {
            anyhow!(e).context(format!("opening the extracted target {}", path.display()))
        }
    })?;
    hash_file(&mut file, &path)
}

pub(crate) fn hash_file(file: &mut File, path: &Path) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut buf = vec![0; BUF_SIZE];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("checking {}", path.display()))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().into())
}

// A native hard link still shares the target's file number after an edit.
// Independent copies have a creation record of their own.
fn published_reference(link: &Link, journal: &Journal, out: &Path) -> Result<Option<bool>> {
    let path = out.join(&link.path);
    if link_on_the_way(out, &link.path).is_some()
        || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        || fs::symlink_metadata(part_path(&path)).is_ok()
    {
        return Ok(None);
    }
    if link.kind == LinkKind::Hard
        && link_on_the_way(out, &link.target).is_none()
        && fs::symlink_metadata(out.join(&link.target)).is_ok_and(|m| m.is_file())
        && platform::same_file(&path, &out.join(&link.target))
    {
        return Ok(Some(false));
    }
    if journal.owned.contains_key(&link.path) {
        if journal.link_stages.contains_key(&link.path) {
            checked_copy(link, out, journal)?;
        } else {
            check_copy_identity(journal, link, &path)?;
        }
        return Ok(Some(link.kind == LinkKind::Hard));
    }
    Ok(None)
}

fn copy_metadata(link: &Link, file: &File) -> io::Result<()> {
    if let Some(time) = link.copy_mtime {
        file.set_modified(time)?;
    }
    // A part may need to be read back after a crash in either copy path.
    // Keep it readable until every link and its folder have been flushed.
    if platform::mode_hides(link.copy_mode) {
        return Ok(());
    }
    platform::apply_mode(file, link.copy_mode)
}

fn restricted_copy(link: &Link) -> bool {
    link.kind == LinkKind::Copy && platform::mode_hides(link.copy_mode)
}

fn check_copy_identity(
    journal: &Journal,
    link: &Link,
    path: &Path,
) -> Result<crate::ownership::Created> {
    let conflict = || anyhow!("a file of yours is already there. Move it away, then run again");
    let record = journal
        .owned
        .get(&link.path)
        .copied()
        .ok_or_else(conflict)?;
    let id =
        platform::path_identity(path).with_context(|| format!("checking {}", path.display()))?;
    if !record.complete(&id) {
        return Err(conflict());
    }
    Ok(record)
}

// A previous run may already have set the final mode. As in comparison,
// reopen temporarily, but only for a single name. Verify the bytes on
// the handle that will get the final permissions.
fn checked_copy(link: &Link, out: &Path, journal: &Journal) -> Result<File> {
    let path = out.join(&link.path);
    let conflict = || {
        anyhow!(
            "{} is not the expected copy. Move it away and resume extraction",
            path.display()
        )
    };
    if link_on_the_way(out, &link.path).is_some() {
        return Err(conflict());
    }
    let meta =
        fs::symlink_metadata(&path).with_context(|| format!("checking {}", path.display()))?;
    if !meta.is_file() || platform::names(&path, &meta)? != 1 {
        return Err(conflict());
    }
    let record = check_copy_identity(journal, link, &path)?;
    let mut file = open_compared(&path, false)?.0.ok_or_else(conflict)?;
    if !record.complete(&platform::file_identity(&file)?)
        || platform::names(&path, &file.metadata()?)? != 1
        || Some(hash_file(&mut file, &path)?) != link.target_hash
    {
        return Err(conflict());
    }
    Ok(file)
}

/// A skipped reference returns None. Only published names and their
/// folders need flushing. Some(true) reports a hard link copied instead.
fn make_each(
    links: &[Link],
    out: &Path,
    mut make: impl FnMut(&Link) -> Result<Option<bool>>,
) -> Result<LinkReport> {
    let mut report = LinkReport::default();
    let mut made = Vec::new();
    let failed: Vec<(&Link, anyhow::Error)> = links
        .iter()
        .filter_map(|link| {
            make(link)
                .and_then(|outcome| {
                    if let Some(fallback) = outcome {
                        report.copied |= fallback;
                        made.push(link);
                        flush_link(&out.join(&link.path))?;
                    } else {
                        report.changed.insert(link.path.clone());
                    }
                    Ok(())
                })
                .err()
                .map(|e| (link, e))
        })
        .collect();
    if failed.is_empty() {
        flush_link_folders(&made, out)?;
        return Ok(report);
    }
    let mut msg = match failed.len() {
        1 => "1 link could not be created or flushed:".to_string(),
        n => format!("{n} links could not be created or flushed:"),
    };
    for (link, e) in failed.iter().take(10) {
        let kind = match link.kind {
            LinkKind::Hard => "hard link",
            LinkKind::Copy => "file copy",
            LinkKind::Symbolic => "symbolic link",
        };
        msg.push_str(&format!(
            "\n  '{}' ({kind} to '{}'): {e:#}",
            link.path.display(),
            link.target.display()
        ));
    }
    if failed.len() > 10 {
        msg.push_str(&format!("\n  and {} more", failed.len() - 10));
    }
    Err(anyhow!(msg))
}

fn flush_link(path: &Path) -> Result<()> {
    // The journal may be on another volume and cannot flush this name.
    let result = if test_knob("HATCHZIP_FAIL_LINK_FLUSH").is_some() {
        Err(io::Error::other("simulated link flush failure"))
    } else {
        platform::flush_renamed(path)
    };
    result.with_context(|| format!("flushing {}", path.display()))
}

/// On Linux and macOS a link's name is durable once its folder is flushed,
/// and so is a folder made for it. The journal may be on another volume,
/// so its removal orders neither. One `syncfs` on Linux, each folder on
/// macOS; Windows flushed each name in [`flush_link`].
fn flush_link_folders(links: &[&Link], out: &Path) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    if test_knob("HATCHZIP_FAIL_LINK_FOLDER_FLUSH").is_some() {
        bail!("simulated link folder flush failure");
    }
    platform::sync_batch(out).with_context(|| format!("flushing {}", out.display()))?;
    let dirs: BTreeSet<PathBuf> = links
        .iter()
        .flat_map(|link| link.path.ancestors().skip(1))
        .map(|dir| out.join(dir))
        .collect();
    // A folder on another mount below `out`, where a hard link falls back
    // to a copy with `EXDEV`, is not reached by `sync_batch(out)`. Flushed
    // here rather than as the link is made, so a resume that finds the
    // link already in place flushes its name as well.
    let (elsewhere, here): (Vec<_>, Vec<_>) = dirs.into_iter().partition(|dir| {
        test_knob("HATCHZIP_LINKS_ON_OTHER_FS").is_some() || !fsutil::same_filesystem(dir, out)
    });
    for dir in &elsewhere {
        flush_folder_elsewhere(dir)?;
    }
    if !platform::SYNC_EACH_FILE {
        return Ok(());
    }
    for dir in &here {
        fsutil::sync_dir(dir)?;
    }
    Ok(())
}

/// Flushes a link's folder that is on another file system than the
/// output. A debug build can be told to fail it, so the tests see it run.
fn flush_folder_elsewhere(dir: &Path) -> Result<()> {
    if test_knob("HATCHZIP_FAIL_OTHER_FS_FLUSH").is_some() {
        bail!("simulated flush failure of {}", dir.display());
    }
    fsutil::sync_dir(dir)
}

/// Makes what a batch or resume point wrote durable: `platform::sync_batch`
/// on the output, and where that is one `syncfs` for the output's whole
/// file system, once more for each other file system one of `dirs`, the
/// folders the files went into, is on. A bind mount or another file system
/// mounted below the output is not reached by the first, nor is a folder
/// reached through a symbolic link already in the output. Where each file
/// and folder is flushed on its own, the first call is all there is.
///
/// The cost on Linux: one `lstat` for each path component of the folders a
/// batch or resume point wrote to that the call has not looked at yet, and
/// one read of the mount table. Only folders reached through a link, or
/// all of them when the table can't be read, are compared by `stat`.
fn sync_written<'a>(out: &Path, dirs: impl IntoIterator<Item = &'a Path>) -> Result<()> {
    platform::sync_batch(out).context("flushing extracted files to disk")?;
    fsutil::log_step("full-flush", out);
    if platform::SYNC_EACH_FILE {
        return Ok(());
    }
    let mounts = platform::mounts_below(out).ok().map(|mut mounts| {
        mounts.extend(test_mounts_below().into_iter().map(|at| out.join(at)));
        mounts
    });
    let linked_elsewhere = test_knob("HATCHZIP_FILES_ON_OTHER_FS").is_some();
    for dir in other_filesystems(out, dirs, mounts, linked_elsewhere) {
        sync_other_filesystem(&dir)?;
    }
    Ok(())
}

/// One folder for each file system other than the output's that one of
/// `dirs` is on, for [`sync_written`]. `mounts` are the mount points below
/// `out`, `None` when the mount table can't be read, and then every folder's
/// file system is compared with the output's. A folder reached through a
/// symbolic link always is. `linked_elsewhere` takes each of those for
/// another file system, so the tests can show that they are flushed.
fn other_filesystems<'a>(
    out: &Path,
    dirs: impl IntoIterator<Item = &'a Path>,
    mounts: Option<Vec<PathBuf>>,
    linked_elsewhere: bool,
) -> Vec<PathBuf> {
    let mut linked: HashMap<PathBuf, bool> = HashMap::new();
    let (through_link, plain): (Vec<&Path>, Vec<&Path>) = dirs
        .into_iter()
        .partition(|dir| reached_through_link(out, dir, &mut linked));
    let Some(mut mounts) = mounts else {
        let all = through_link.into_iter().chain(plain);
        return on_other_devices(out, all, linked_elsewhere);
    };
    let mut found = on_other_devices(out, through_link, linked_elsewhere);
    // The innermost mount a folder is in is the file system it is on.
    mounts.sort_by_key(|m| std::cmp::Reverse(m.components().count()));
    let mut hit: BTreeSet<&Path> = BTreeSet::new();
    for dir in plain {
        if let Some(m) = mounts.iter().find(|m| dir.starts_with(m)) {
            hit.insert(m);
        }
    }
    found.extend(hit.into_iter().map(Path::to_path_buf));
    found
}

/// Whether the folder `dir` is reached from `out` through a symbolic link,
/// or can't be shown not to be: outside `out`, or a component that can't
/// be looked at. `linked` keeps the answer for every component looked at,
/// so the folders of one call share their `lstat`s.
fn reached_through_link(out: &Path, dir: &Path, linked: &mut HashMap<PathBuf, bool>) -> bool {
    let Ok(rel) = dir.strip_prefix(out) else {
        return true;
    };
    let mut at = out.to_path_buf();
    for part in rel.components() {
        at.push(part);
        let link = match linked.get(&at) {
            Some(&link) => link,
            None => {
                let link = match part {
                    Component::Normal(_) => fs::symlink_metadata(&at)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(true),
                    _ => true,
                };
                linked.insert(at.clone(), link);
                link
            }
        };
        if link {
            return true;
        }
    }
    false
}

/// Each of `dirs` on a file system that neither the output nor a folder
/// before it is on: the folders reached through a link, or every folder
/// when the mount table can't be read. `every` takes the output's own file
/// system for another one, for the tests.
fn on_other_devices<'a>(
    out: &Path,
    dirs: impl IntoIterator<Item = &'a Path>,
    every: bool,
) -> Vec<PathBuf> {
    let mut found: Vec<&Path> = Vec::new();
    for dir in dirs {
        let seen = (!every && fsutil::same_filesystem(dir, out))
            || found.iter().any(|d| fsutil::same_filesystem(dir, d));
        if !seen {
            found.push(dir);
        }
    }
    found.into_iter().map(Path::to_path_buf).collect()
}

/// Folders, relative to the output and separated as in `PATH`, that a
/// debug build takes for mount points of other file systems, so the tests
/// see which flushes run.
fn test_mounts_below() -> Vec<PathBuf> {
    if !cfg!(debug_assertions) {
        return Vec::new();
    }
    std::env::var_os("HATCHZIP_MOUNT_BELOW")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default()
}

/// The `syncfs` of a file system below the output that the batch wrote to.
/// A debug build can be told to fail it, so the tests see it run.
fn sync_other_filesystem(dir: &Path) -> Result<()> {
    if test_knob("HATCHZIP_FAIL_OTHER_FS_SYNC").is_some() {
        bail!("simulated flush failure of {}", dir.display());
    }
    if !test_mounts_below().is_empty() {
        eprintln!("flushing the file system at {}", dir.display());
    }
    platform::sync_batch(dir)
        .with_context(|| format!("flushing extracted files in {}", dir.display()))
}

/// Returns true when a hard link had to be copied.
fn make_link(
    link: &Link,
    out: &Path,
    mut fallback: Option<(&mut Journal, &Paths)>,
) -> Result<bool> {
    debug_assert!(link.kind != LinkKind::Copy);
    // A run an older release started may hold a link inside another link.
    // Going through it would write outside the output folder.
    if let Some(via) = link_on_the_way(out, &link.path) {
        bail!(
            "'{}' is a link, and this one would be created through it",
            via.display()
        );
    }
    if link.kind != LinkKind::Symbolic {
        if let Some(via) = link_on_the_way(out, &link.target) {
            bail!(
                "'{}' is a link, and the target would be reached through it",
                via.display()
            );
        }
        if !fs::symlink_metadata(out.join(&link.target)).is_ok_and(|m| m.is_file()) {
            bail!("the extracted target is missing or is not a regular file");
        }
    }
    let path = out.join(&link.path);
    // Never infer ownership from a common prefix. A started fallback
    // stays a copy even if this drive now allows hard links.
    let existing = fs::symlink_metadata(&path);
    if let Some((journal, paths)) = fallback.as_mut()
        && ((existing.is_err() && journal.link_stages.contains_key(&link.path))
            || fs::symlink_metadata(part_path(&path)).is_ok())
    {
        make_recorded_link(link, journal, paths, out)?;
        return Ok(true);
    }
    if existing.as_ref().is_ok_and(|m| m.is_dir()) {
        bail!("a folder already exists at this location");
    }
    // Whatever is at the path now must be a link this run made on an
    // earlier attempt. Only a regular file can be a hard link, or the copy
    // FAT32 and exFAT get instead, and the platform knows what its own
    // symbolic link looks like: anything else is the person's, whatever it
    // holds. Opening it could follow a link or wait on a pipe.
    if let Ok(meta) = &existing {
        let target = out.join(&link.target);
        let target_len = fs::symlink_metadata(&target).map_or(0, |m| m.len());
        let left = link.kind != LinkKind::Symbolic
            && empty_name_left(&path, meta, target_len)
            && holds_start_of(&part_path(&path), &target, true);
        if left {
            let id = platform::meta_identity(&path, meta)?;
            let name: Vec<_> = link.path.iter().map(|c| c.to_string_lossy()).collect();
            if !platform::remove_same(out, &name.join("/"), &id)? {
                bail!("a file of yours is already there. Move it away, then run again");
            }
        } else {
            let ours = if link.kind != LinkKind::Symbolic {
                meta.is_file()
                    && if platform::same_file(&path, &target) {
                        link.kind == LinkKind::Hard
                    } else {
                        same_content(&path, &target)
                    }
            } else {
                // A symlink on Unix, a small text file on Windows: the
                // platform decides, so a run finds its own link again.
                platform::symlink_is_ours(&path, &link.target)
            };
            if !ours {
                bail!("a file of yours is already there. Move it away, then run again");
            }
            // A hard link already in place is the result wanted: re-making
            // it would change its inode, mode and modified time, and on
            // FAT32 or exFAT a copy would be repeated in full.
            if link.kind != LinkKind::Symbolic {
                return Ok(link.kind == LinkKind::Hard && !platform::same_file(&path, &target));
            }
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if link.kind != LinkKind::Symbolic {
        let target = out.join(&link.target);
        if link.kind == LinkKind::Hard {
            match hard_link(out, link) {
                Ok(()) => return Ok(false),
                // A file appeared at the path after the check above. Falling
                // back to a copy would replace it, so this is refused instead.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(e).with_context(|| {
                        format!(
                            "a file appeared at {} while the link was being made, so it was left \
                             in place. Run again",
                            path.display()
                        )
                    });
                }
                // A folder on the way that is no longer a folder, or any other
                // real failure: a copy made through the path would read
                // whatever is there now.
                Err(e)
                    if !platform::no_hard_links(&e)
                        && test_knob("HATCHZIP_NO_HARD_LINKS").is_none() =>
                {
                    return Err(e).with_context(|| {
                        format!("linking {} to {}", path.display(), target.display())
                    });
                }
                Err(_) => {}
            }
        }
        if let Some((journal, paths)) = fallback {
            make_recorded_link(link, journal, paths, out)?;
            return Ok(true);
        }
        // Publish a fallback copy with a no-replace rename.
        let part = part_path(&path);
        // A copy a crashed run left: a file of its own that holds the
        // start of the target. Anything else at the name can be a
        // file another extraction into this folder is writing, the
        // only copy of bytes it already cut from its archive, and is
        // never removed or written to.
        if let Ok(meta) = fs::symlink_metadata(&part) {
            let leftover = meta.is_file()
                && !platform::same_file(&part, &target)
                && holds_start_of(&part, &target, false);
            if !leftover {
                bail!(
                    "{} is in the way of the copy made for this hard link, and it does \
                     not hold the start of {}. Move it, then run the extraction again",
                    part.display(),
                    target.display()
                );
            }
            fs::remove_file(&part)
                .with_context(|| format!("removing the unfinished copy {}", part.display()))?;
        }
        let mut file = create_part(&part)?;
        let copied = platform::open_read_no_follow(&target)
            .and_then(|mut from| copy_in_chunks(&mut from, &mut file))
            // Flushed before it has the name, even on Linux: the
            // `syncfs` of the output does not reach a copy on
            // another mount below it, which is where a hard link
            // fails with `EXDEV`.
            .and_then(|()| platform::flush_link_copy(&file));
        drop(file);
        if let Err(e) =
            copied.with_context(|| format!("copying {} to {}", target.display(), part.display()))
        {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        if let Err(e) = platform::rename_no_replace(&part, &path) {
            let _ = fs::remove_file(&part);
            return Err(e).with_context(|| {
                format!(
                    "a file appeared at {} while the copy was being made, so it was left \
                     in place. Run again",
                    path.display()
                )
            });
        }
        // Only now: on Windows a read-only part could not have been
        // removed after a failed rename.
        if link.kind == LinkKind::Hard {
            fs::metadata(&target)
                .and_then(|m| fs::set_permissions(&path, m.permissions()))
                .with_context(|| format!("setting the permissions of {}", path.display()))?;
        }
        return Ok(link.kind == LinkKind::Hard);
    } else {
        platform::create_symlink(&path, &link.target)?;
    }
    Ok(false)
}

/// Whether the file at `path` is the empty one a rename that must not
/// replace takes the name with first on FAT and exFAT
/// ([`platform::rename_no_replace`]), left by a run that stopped before the
/// rename, at the path of an entry of `entry_len` bytes. Only with that
/// rename's source, the finished part file, still beside it: an empty file
/// alone may be one another program has just made and is writing.
pub(crate) fn empty_name_left(path: &Path, meta: &fs::Metadata, entry_len: u64) -> bool {
    entry_len > 0
        && meta.is_file()
        && meta.len() == 0
        && platform::names(path, meta).is_ok_and(|n| n <= 1)
        && fs::symlink_metadata(part_path(path)).is_ok_and(|p| p.is_file() && p.len() == entry_len)
}

/// Lets the tests take the copy that FAT32 and exFAT get instead of a hard
/// link on a drive that has them. The link is made through the folders as
/// walked from `out`, so one swapped for a link after [`link_on_the_way`]
/// looked cannot send it elsewhere.
fn hard_link(out: &Path, link: &Link) -> io::Result<()> {
    if test_knob("HATCHZIP_NO_HARD_LINKS").is_some() {
        return Err(io::Error::other("simulated: no hard links on this drive"));
    }
    platform::hard_link_beneath(out, &link.target, &link.path)
}

/// Makes a symbolic link where nothing is, and replaces nothing: the way a
/// link is made in a folder the run shares with its person.
fn make_new_link(link: &Link, out: &Path) -> Result<()> {
    if link.kind != LinkKind::Symbolic {
        bail!("a hard link is not made in a folder that is in use");
    }
    if let Some(via) = link_on_the_way(out, &link.path) {
        bail!(
            "'{}' is a link, and this one would be created through it",
            via.display()
        );
    }
    let path = out.join(&link.path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match platform::create_symlink_new(&path, &link.target) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(InTheWay(path).into()),
        done => Ok(done?),
    }
}

/// The first folder on the way to `rel` inside `out` that is really a link.
pub(crate) fn link_on_the_way(out: &Path, rel: &Path) -> Option<PathBuf> {
    let mut ancestors: Vec<&Path> = rel
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    ancestors.reverse();
    ancestors
        .into_iter()
        .find(|p| fs::symlink_metadata(out.join(p)).is_ok_and(|m| m.is_symlink()))
        .map(Path::to_path_buf)
}

struct DiskSink<'a> {
    out: &'a Path,
    stop: &'a AtomicBool,
    on_bytes: &'a (dyn Fn(u64) + Sync),
    buf: Vec<u8>,
    links: Vec<Link>,
    /// Every file written, with its checksum, when the run reads its files
    /// back before the commit.
    written: Option<Vec<Written>>,
    /// The selection, if only some entries are extracted.
    only: Option<&'a [PathBuf]>,
    /// See [`Job::shared`].
    shared: bool,
    /// Whether a finished file flushes its new name; see [`names_need_flush`].
    flush_names: bool,
    watch: Watch<'a>,
    /// Threads that write the large files, when the batch has them.
    pool: Option<&'a Pool<'a>>,
}

/// What a sink needs to tell damaged data from every other failure, and to
/// save a damaged entry and go on in a run that may.
struct Watch<'a> {
    job: &'a Job,
    /// [`Reads::gaps`] when the batch began.
    gaps: u64,
    /// What a failure to decode the unit being extracted proves, if it can
    /// only mean its data is damaged ([`Format::damage_proof`]).
    proof: Option<Proof>,
    /// How many of that unit's entries the decoder has handed over.
    handed: usize,
    /// The entries of that unit the sink went past as damaged.
    found: Vec<Found>,
    /// The worker decodes that unit ahead of the entry being read
    /// ([`read_damage`]).
    ahead: bool,
}

impl<'a> Watch<'a> {
    fn over(job: &'a Job) -> Self {
        Self {
            job,
            gaps: job.gaps(),
            proof: None,
            handed: 0,
            found: Vec::new(),
            ahead: false,
        }
    }

    /// Starts on the next unit, whose format says `proof` of it, and which
    /// the worker decodes `ahead` or not.
    fn begin(&mut self, proof: Option<Proof>, ahead: bool) {
        self.proof = proof;
        self.handed = 0;
        self.found.clear();
        self.ahead = ahead;
    }

    /// A failed read of an entry's data with `left` of its bytes still to
    /// come: see [`read_damage`].
    fn unread(&self, e: io::Error, left: u64) -> anyhow::Error {
        read_damage(e, self.proof, left, self.ahead)
    }

    /// Data that decoded to something other than the archive records.
    fn mismatch(&self, why: &'static str) -> anyhow::Error {
        if self.proof.is_some() {
            DamagedData::because(why)
        } else {
            anyhow!(why)
        }
    }

    /// How the entry is damaged, if `e` is damage this run saves and goes
    /// on from.
    fn skips(&self, e: &anyhow::Error) -> Option<Fault> {
        match self.job.skip && self.proof.is_some() {
            true => fault_of(e),
            false => None,
        }
    }

    /// Whether every read of the archive since the batch began returned
    /// what the archive holds. A volume that went missing reads as zeros,
    /// which fail a checksum exactly as damage does; cutting the archive
    /// on that would destroy data that is fine.
    fn trusted(&self) -> bool {
        self.job.gaps() == self.gaps
    }
}

impl Sink for DiskSink<'_> {
    fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()> {
        // A stream names its entries as the archive does.
        let item = &*renamed_item(&self.watch.job.renamed, item);
        let index = self.watch.handed;
        self.watch.handed += 1;
        if self.only.is_some_and(|o| !picks(o, &item.path)) {
            let mut tally = Tally::new(self.watch.job.skip);
            return match self.skip(item, data, &mut tally) {
                Ok(()) => Ok(()),
                // Nothing of an entry left out is saved or listed, but it
                // decides like any other whether the block goes on.
                Err(e) => self
                    .past(index, item, e, &tally, |_| Ok(()))
                    .with_context(|| format!("reading past '{}'", item.path.display())),
            };
        }
        self.write(index, item, data)
            .with_context(|| format!("extracting '{}'", item.path.display()))
    }
}

impl DiskSink<'_> {
    /// Reads an entry left out of the selection to its end, so the decoder
    /// still checks it and reaches the next one, and writes nothing.
    fn skip(&mut self, item: &Item, data: &mut dyn Read, tally: &mut Tally) -> Result<()> {
        let piece = self.piece();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            let read = fill(data, &mut self.buf[..BUF_SIZE], piece);
            let fits = match item.kind {
                Kind::File => (item.size - tally.bytes).min(read.len as u64) as usize,
                _ => read.len,
            };
            tally.add(&self.buf[..fits]);
            if fits < read.len {
                return Err(self.watch.mismatch("it is larger than the archive records"));
            }
            if let Some(e) = read.failed {
                let left = item.size.saturating_sub(tally.bytes);
                return Err(self.watch.unread(e, left));
            }
            if read.ended {
                if item.kind == Kind::File && tally.bytes != item.size {
                    return Err(self
                        .watch
                        .mismatch("it is smaller than the archive records"));
                }
                return Ok(());
            }
        }
    }

    /// See [`PIECE`].
    fn piece(&self) -> usize {
        match self.watch.job.skip {
            true => PIECE,
            false => BUF_SIZE,
        }
    }

    /// What to do about `e`, which stopped the data of `item`, the unit's
    /// entry `index`, after `tally`. In a run that may, damaged data is no
    /// failure: `save` keeps what there is of the entry. The unit then goes
    /// on if its decoder is whole, and ends with [`Skipped`] if not.
    fn past(
        &mut self,
        index: usize,
        item: &Item,
        e: anyhow::Error,
        tally: &Tally,
        save: impl FnOnce(Fault) -> Result<()>,
    ) -> Result<()> {
        if is_damage(&e) && !self.watch.trusted() {
            return Err(unreliable(e));
        }
        let Some(fault) = self.watch.skips(&e) else {
            return Err(e);
        };
        save(fault)?;
        self.watch.found.push(Found::of(index, item, fault, tally));
        match fault.goes_on() {
            true => Ok(()),
            false => Err(Skipped.into()),
        }
    }

    fn write(&mut self, index: usize, item: &Item, data: &mut dyn Read) -> Result<()> {
        let dest = self.out.join(&item.path);
        let job = self.watch.job;
        match &item.kind {
            Kind::Dir => {
                fs::create_dir_all(&dest)?;
                return Ok(());
            }
            Kind::Symlink => {
                let mut target = Vec::new();
                if let Err(e) = data.take(MAX_SYMLINK).read_to_end(&mut target) {
                    // A link is its target; half of one is nothing to keep.
                    let e = self.watch.unread(e, item.size);
                    return self.past(index, item, e, &Tally::default(), |fault| {
                        job.note_damaged(item, 0, fault.into(), 0);
                        Ok(())
                    });
                }
                // Refused now, as the streaming path does: the link is made
                // at the end, when the archive bytes it came from are gone.
                let target = link_target(Some(target))
                    .with_context(|| format!("'{}'", item.path.display()))?;
                self.links.push(Link {
                    path: item.path.clone(),
                    target,
                    kind: LinkKind::Symbolic,
                    target_hash: None,
                    copy_mode: None,
                    copy_mtime: None,
                });
                return Ok(());
            }
            Kind::HardLink(target) | Kind::FileCopy(target) => {
                self.links.push(Link::reference(item, target));
                return Ok(());
            }
            Kind::File => {}
        }

        let part = part_path(&dest);
        if let Some(pool) = self.pool
            && item.size >= writers::MIN_SIZE
        {
            return self.write_pooled(pool, index, item, data, &dest, &part);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // Only a part file this call created is removed on failure.
        let dst = match job.created(&item.path)? {
            Some(record) => record.open(&part)?,
            None => create_part(&part)?,
        };
        let mut tally = Tally::new(self.written.is_some() || job.skip);
        if let Err(e) = self.copy(item, data, dst, &part, &mut tally) {
            return self.failed(index, item, e, &tally, &dest, &part);
        }
        // A deferred flush reopens the file by its new name, which flushes
        // that name as well.
        let defer = platform::defers_flush(item.mode);
        let flush = self.flush_names && !defer;
        job.check_created(item, &part)?;
        if let Err(e) = place(&part, &dest, self.shared, flush) {
            if !job.merging {
                let _ = fs::remove_file(&part);
            }
            return Err(e);
        }
        if defer {
            job.defer_flush(item, &dest);
        }
        self.wrote(item, &tally);
        Ok(())
    }

    /// Writes a file of `item` through a writer thread of `pool`, which
    /// creates, flushes and names it as [`DiskSink::write`] does here. A
    /// failure inside the file is dealt with here, as one in a file written
    /// on this thread, once the writer has let go of the part file.
    fn write_pooled(
        &mut self,
        pool: &Pool,
        index: usize,
        item: &Item,
        data: &mut dyn Read,
        dest: &Path,
        part: &Path,
    ) -> Result<()> {
        let job = self.watch.job;
        let flush = self.flush_names && !platform::defers_flush(item.mode);
        let mut file = pool.start(item, dest, part, self.out, self.shared, flush, false)?;
        let mut tally = Tally::new(self.written.is_some() || job.skip);
        let sent = self.pump(item, data, &mut tally, &mut |bytes| {
            if !bytes.is_empty() {
                file.send(bytes.to_vec())?;
            }
            Ok(())
        });
        match sent {
            Ok(()) => {
                // `run` waits for every writer before the batch goes on.
                file.done()?;
                self.wrote(item, &tally);
                Ok(())
            }
            // Once the writer let go of the part file, the failure is dealt
            // with as on this thread. One of the writer's own comes first:
            // nothing of the entry is kept, and a part file it did not
            // create, one that was in the way, is not touched.
            Err(e) => match file.hold()? {
                true => self.failed(index, item, e, &tally, dest, part),
                false => Err(e),
            },
        }
    }

    /// What follows `e`, which stopped `item` after `tally` with its part
    /// file closed. Damaged data is kept as far as it decoded, as
    /// `<name>.damaged` and never as the entry itself. Any other failure
    /// leaves nothing behind.
    fn failed(
        &mut self,
        index: usize,
        item: &Item,
        e: anyhow::Error,
        tally: &Tally,
        dest: &Path,
        part: &Path,
    ) -> Result<()> {
        let job = self.watch.job;
        let mut saved = None;
        let passed = self.past(index, item, e, tally, |fault| {
            saved = Some(keep_damaged(job, item, part, dest, fault, 0)?);
            Ok(())
        });
        match (saved, &mut self.written) {
            (None, _) if !job.merging => {
                let _ = fs::remove_file(part);
            }
            // The read back holds the file against what was counted
            // and summed as it was written.
            (Some(1..), Some(written)) => written.push(Written {
                path: item.path.clone(),
                at: At::Damaged,
                from: 0,
                len: tally.bytes,
                crc: tally.sum(),
                head: None,
                unreadable: false,
            }),
            _ => {}
        }
        passed
    }

    /// Notes a finished file for the read back.
    fn wrote(&mut self, item: &Item, tally: &Tally) {
        if let Some(written) = &mut self.written {
            written.push(Written {
                path: item.path.clone(),
                at: At::Final,
                from: 0,
                len: item.size,
                crc: tally.sum(),
                head: None,
                unreadable: owner_cannot_read(item),
            });
        }
    }

    /// Writes `data` to `dst`, the part file at `part`. `tally` is left
    /// holding what was written, also when this fails, which is what is
    /// saved of a damaged entry.
    fn copy(
        &mut self,
        item: &Item,
        data: &mut dyn Read,
        mut dst: File,
        part: &Path,
        tally: &mut Tally,
    ) -> Result<()> {
        let on_bytes = self.on_bytes;
        self.pump(item, data, tally, &mut |bytes| {
            dst.write_all(bytes)?;
            slow_disk_for_test(bytes.len());
            on_bytes(bytes.len() as u64);
            Ok(())
        })?;
        platform::give_back_ahead(&dst)?;
        self.watch.job.mark.give(&dst, part);
        if let Some(t) = item.mtime {
            dst.set_modified(t)?;
        }
        platform::apply_mode(&dst, item.mode)?;
        if platform::SYNC_EACH_FILE && !platform::defers_flush(item.mode) {
            // Durable once the commit has run `platform::sync_batch`.
            platform::stage_file(&dst, self.out)?;
        }
        Ok(())
    }

    /// Reads `item`'s data to its end and hands it to `put`, checking it
    /// against the size the archive records. `tally` is left holding what
    /// `put` took, also when this fails. Progress is counted by whoever
    /// writes the bytes.
    fn pump(
        &mut self,
        item: &Item,
        data: &mut dyn Read,
        tally: &mut Tally,
        put: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let piece = self.piece();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            // Where damage is gone past, the reads have to be the ones the
            // second pass over the unit makes. Anywhere else small ones
            // are gathered, so that the file is written in few calls.
            let read = match piece < BUF_SIZE {
                true => fill(data, &mut self.buf[..BUF_SIZE], piece),
                false => gather(data, &mut self.buf, BUF_SIZE),
            };
            // What fits in the size the archive records is written before a
            // longer entry is refused, and what was read is written before
            // a failed read is reported, so nothing that decoded is left
            // out of what is saved.
            let fits = (item.size - tally.bytes).min(read.len as u64) as usize;
            put(&self.buf[..fits])?;
            tally.add(&self.buf[..fits]);
            if fits < read.len {
                return Err(self.watch.mismatch("it is larger than the archive records"));
            }
            // Decoders check their CRC when the stream ends, so a read error
            // here is how corruption surfaces.
            if let Some(e) = read.failed {
                return Err(self.watch.unread(e, item.size - tally.bytes));
            }
            if read.ended {
                break;
            }
        }
        if tally.bytes != item.size {
            return Err(self
                .watch
                .mismatch("it is smaller than the archive records"));
        }
        Ok(())
    }
}

/// Reads at most `left` bytes, then stops the decoder with [`ProbeDone`].
struct ProbeSink {
    left: u64,
    /// Stop once the first file with data has been read to its end, which
    /// is where its checksum is checked.
    first_file: bool,
    buf: Vec<u8>,
}

/// How much of a unit [`Job::check_password`] decodes when decoding
/// itself proves the password. Tests make it small with
/// `HATCHZIP_PASSWORD_SAMPLE`.
fn password_sample() -> u64 {
    test_knob("HATCHZIP_PASSWORD_SAMPLE").map_or(64 * 1024 * 1024, u64::from)
}

#[derive(Debug)]
struct ProbeDone;

impl std::fmt::Display for ProbeDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("read enough to prove the password")
    }
}

impl std::error::Error for ProbeDone {}

impl Sink for ProbeSink {
    fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()> {
        loop {
            let n = data.read(&mut self.buf)?;
            if n == 0 {
                // The read that ends a file is the one that fails when its
                // checksum does not match, so getting here proves it.
                if self.first_file && item.size > 0 {
                    return Err(ProbeDone.into());
                }
                return Ok(());
            }
            self.left = self.left.saturating_sub(n as u64);
            if self.left == 0 {
                return Err(ProbeDone.into());
            }
        }
    }
}

/// What [`Job::compare_all`] found.
#[derive(Default)]
pub(crate) struct Compared {
    /// As [`Job::compare_existing`] returns it.
    pub same: HashMap<PathBuf, platform::Identity>,
    /// The first bytes, up to 4, of every entry that was read without being
    /// compared. A folder's or a hard link's should have none.
    pub starts: HashMap<PathBuf, Vec<u8>>,
}

#[derive(Debug)]
struct AllCompared;

impl std::fmt::Display for AllCompared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("all entries compared")
    }
}

impl std::error::Error for AllCompared {}

fn is_all_compared(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<AllCompared>())
}

fn is_wrong_checksum(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<archive::WrongChecksum>()
            || c.downcast_ref::<io::Error>()
                .and_then(|io| io.get_ref())
                .is_some_and(|i| i.is::<archive::WrongChecksum>())
    })
}

/// Compares entries with what is at their paths; see
/// [`Job::compare_existing`].
struct CompareSink<'a> {
    out: &'a Path,
    renamed: &'a Renames,
    rels: &'a HashSet<PathBuf>,
    pending: Option<HashSet<PathBuf>>,
    /// See [`Job::compare_partial`].
    zeroed: bool,
    partial: bool,
    same: HashMap<PathBuf, platform::Identity>,
    unchecked: Vec<PathBuf>,
    /// With a map here, see [`Compared::starts`].
    starts: Option<HashMap<PathBuf, Vec<u8>>>,
    on_bytes: &'a (dyn Fn(u64) + Sync),
    /// As [`VerifySink::stop`].
    stop: Option<&'a AtomicBool>,
    ours: Vec<u8>,
    theirs: Vec<u8>,
}

impl CompareSink<'_> {
    /// Reads the entry to its end, so its decoder checks it, and compares
    /// it with `file` on the way.
    fn file(&mut self, data: &mut dyn Read, mut file: Option<File>) -> Result<bool> {
        let mut equal = file.is_some();
        // The file ended before the entry, which only `zeroed` allows.
        let mut ended = false;
        loop {
            if self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            let n = read_full(data, &mut self.ours)?;
            if n == 0 {
                break;
            }
            (self.on_bytes)(n as u64);
            compare_chunk(
                &mut self.theirs,
                self.zeroed,
                &self.ours[..n],
                &mut file,
                &mut equal,
                &mut ended,
            );
        }
        // The file must end where the entry does.
        if equal
            && !ended
            && let Some(f) = file.as_mut()
        {
            equal = read_full(f, &mut self.theirs[..1]).is_ok_and(|m| m == 0);
        }
        Ok(equal)
    }

    fn finish_file(&mut self, mut entry: StreamFile) -> Result<()> {
        if entry.equal
            && !entry.ended
            && let Some(f) = entry.file.as_mut()
        {
            entry.equal = read_full(f, &mut self.theirs[..1]).is_ok_and(|m| m == 0);
        }
        let after = entry.after.and_then(|f| platform::file_identity(&f).ok());
        if entry.unreadable {
            self.unchecked.push(entry.path.clone());
        } else if entry.equal
            && let (Some(before), Some(after)) = (entry.before, after)
            && before == after
        {
            self.same.insert(entry.path.clone(), before);
        }
        self.done_pending(&entry.path)
    }

    fn done_pending(&mut self, path: &Path) -> Result<()> {
        if let Some(pending) = &mut self.pending
            && pending.remove(path)
            && pending.is_empty()
        {
            return Err(AllCompared.into());
        }
        Ok(())
    }

    fn stream(&mut self, mut walk: Box<dyn SolidWalker>) -> Result<()> {
        let mut current: Option<StreamFile> = None;
        loop {
            if self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            match walk.next(BUF_SIZE)? {
                Event::Entry { item, link, done } => {
                    if self.pending.as_ref().is_some_and(HashSet::is_empty) {
                        return Err(AllCompared.into());
                    }
                    let item = &*renamed_item(self.renamed, &item);
                    if !self.rels.contains(&item.path) {
                        current = None;
                        continue;
                    }
                    match item.kind {
                        Kind::File if done == 0 => {
                            let path = self.out.join(&item.path);
                            let (file, unreadable) = open_compared(&path, self.partial)?;
                            let before = file.as_ref().and_then(identity_to_compare);
                            let after = file.as_ref().and_then(|f| f.try_clone().ok());
                            let equal = file.is_some();
                            current = Some(StreamFile {
                                path: item.path.clone(),
                                file,
                                before,
                                after,
                                unreadable,
                                equal,
                                ended: false,
                            });
                        }
                        Kind::File => {
                            current = Some(StreamFile {
                                path: item.path.clone(),
                                file: None,
                                before: None,
                                after: None,
                                unreadable: self.partial,
                                equal: false,
                                ended: false,
                            });
                        }
                        Kind::Symlink => {
                            current = None;
                            self.item(item, &mut io::Cursor::new(link.unwrap_or_default()))?;
                        }
                        _ => {
                            current = None;
                            self.done_pending(&item.path)?;
                        }
                    }
                }
                Event::Data(bytes) => {
                    (self.on_bytes)(bytes.len() as u64);
                    if let Some(entry) = &mut current {
                        for chunk in bytes.chunks(self.theirs.len()) {
                            compare_chunk(
                                &mut self.theirs,
                                self.zeroed,
                                chunk,
                                &mut entry.file,
                                &mut entry.equal,
                                &mut entry.ended,
                            );
                        }
                    }
                }
                Event::FileEnd => {
                    if let Some(entry) = current.take() {
                        self.finish_file(entry)?;
                    }
                }
                Event::Point => {}
                Event::End => {
                    if let Some(entry) = current.take()
                        && self.partial
                    {
                        self.unchecked.push(entry.path);
                    }
                    return Ok(());
                }
            }
        }
    }
}

struct StreamFile {
    path: PathBuf,
    file: Option<File>,
    before: Option<platform::Identity>,
    after: Option<File>,
    unreadable: bool,
    equal: bool,
    ended: bool,
}

/// What to hold a file to while it is compared. On Android, reading a file
/// just written can move its change time with nothing having edited it, and
/// a resume would then refuse the run's own file as changed.
fn identity_to_compare(file: &File) -> Option<platform::Identity> {
    let listed = platform::file_identity(file).ok()?;
    Some(platform::settled_identity(file, listed))
}

pub(crate) fn open_compared(path: &Path, partial: bool) -> Result<(Option<File>, bool)> {
    Ok(match platform::open_source(path) {
        Ok(file) => (Some(file), false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (None, false),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if let Ok(Some(mode)) = platform::unlock_file_no_follow(path) {
                let opened = platform::open_source(path);
                platform::set_mode_no_follow(path, mode)
                    .with_context(|| format!("restoring the permissions of {}", path.display()))?;
                return Ok(match opened {
                    Ok(file) => (Some(file), false),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (None, false),
                    Err(_) => (None, partial),
                });
            }
            (None, partial)
        }
        Err(_) => (None, partial),
    })
}

fn compare_chunk(
    theirs: &mut [u8],
    zeroed: bool,
    ours: &[u8],
    file: &mut Option<File>,
    equal: &mut bool,
    ended: &mut bool,
) {
    if *equal
        && !*ended
        && let Some(f) = file.as_mut()
    {
        let theirs = &mut theirs[..ours.len()];
        *equal = match read_full(f, theirs) {
            Ok(m) if m == ours.len() && theirs[..] == ours[..] => true,
            Ok(m) if zeroed => {
                *ended = m < ours.len();
                theirs[..m].iter().zip(ours).all(|(t, o)| t == o || *t == 0)
            }
            _ => false,
        };
    }
}

/// Reads until `buf` is full or the reader ends.
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

impl Sink for CompareSink<'_> {
    fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()> {
        if self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        if self.pending.as_ref().is_some_and(HashSet::is_empty) {
            return Err(AllCompared.into());
        }
        let item = &*renamed_item(self.renamed, item);
        let what = || format!("reading '{}' from the archive", item.path.display());
        let path = self.out.join(&item.path);
        if !self.rels.contains(&item.path) {
            if let Some(starts) = &mut self.starts {
                let mut start = [0; 4];
                let n = read_full(data, &mut start).with_context(what)?;
                starts.insert(item.path.clone(), start[..n].to_vec());
                (self.on_bytes)(n as u64);
            }
            match self.file(data, None).with_context(what) {
                Ok(_) => {}
                Err(e) if self.partial && is_wrong_checksum(&e) => {}
                Err(e) => return Err(e),
            }
            return Ok(());
        }
        match item.kind {
            Kind::File => {
                let (file, unreadable) = open_compared(&path, self.partial)?;
                let before = file.as_ref().and_then(identity_to_compare);
                let after = file.as_ref().and_then(|f| f.try_clone().ok());
                let equal = self.file(data, file).with_context(what)?;
                let after = after.and_then(|f| platform::file_identity(&f).ok());
                if unreadable {
                    self.unchecked.push(item.path.clone());
                } else if equal
                    && let (Some(before), Some(after)) = (before, after)
                    && before == after
                {
                    self.same.insert(item.path.clone(), before);
                }
            }
            Kind::Symlink => {
                let mut target = Vec::new();
                data.take(MAX_SYMLINK)
                    .read_to_end(&mut target)
                    .with_context(what)?;
                let there = fs::read_link(&path)
                    .ok()
                    .and_then(|t| platform::zip_link_target(&t));
                if there.is_some_and(|t| t.as_bytes() == target)
                    && let Ok(id) = platform::path_identity(&path)
                {
                    self.same.insert(item.path.clone(), id);
                }
            }
            _ => {
                self.file(data, None).with_context(what)?;
            }
        }
        self.done_pending(&item.path)?;
        Ok(())
    }
}

/// Reads every entry it is handed to its end and writes nothing.
struct VerifySink<'a> {
    on_bytes: &'a (dyn Fn(u64) + Sync),
    /// A stop request ends the reading with an error [`is_interrupt`] knows.
    stop: Option<&'a AtomicBool>,
    buf: Vec<u8>,
    /// As [`Watch::proof`], for the unit being verified.
    proof: Option<Proof>,
    /// As [`Watch::handed`].
    handed: usize,
    /// With a list here, damaged data does not fail the unit, as in a run
    /// that goes past damage: each such entry is added, with what to say
    /// about it, and the unit is read on wherever [`DiskSink::past`] would
    /// go on. Without one, the unit fails at the entry.
    found: Option<Vec<(Found, String)>>,
    /// As [`Watch::ahead`].
    ahead: bool,
}

impl VerifySink<'_> {
    /// As [`Watch::begin`].
    fn begin(&mut self, proof: Option<Proof>, ahead: bool) {
        self.proof = proof;
        self.ahead = ahead;
        self.handed = 0;
        if let Some(found) = &mut self.found {
            found.clear();
        }
    }

    /// Reads `data` to its end the way [`DiskSink::copy`] does, so that both
    /// stop at the same byte of an entry that does not decode.
    fn read(&mut self, item: &Item, data: &mut dyn Read, tally: &mut Tally) -> Result<()> {
        let proof = self.proof;
        let damaged = |e: anyhow::Error| match proof {
            Some(_) => DamagedData::of(e, Fault::Decode),
            None => e,
        };
        // A list is kept where the run goes past damage: see [`PIECE`].
        let piece = match self.found {
            Some(_) => PIECE,
            None => self.buf.len(),
        };
        loop {
            if self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            let read = fill(data, &mut self.buf, piece);
            let fits = match item.kind {
                Kind::File => (item.size - tally.bytes).min(read.len as u64) as usize,
                _ => read.len,
            };
            tally.add(&self.buf[..fits]);
            (self.on_bytes)(fits as u64);
            if fits < read.len {
                return Err(damaged(anyhow!("it is larger than the archive records")));
            }
            if let Some(e) = read.failed {
                let left = item.size.saturating_sub(tally.bytes);
                return Err(read_damage(e, self.proof, left, self.ahead));
            }
            if read.ended {
                break;
            }
        }
        if item.kind == Kind::File && tally.bytes != item.size {
            return Err(damaged(anyhow!("it is shorter than the archive records")));
        }
        Ok(())
    }
}

impl Sink for VerifySink<'_> {
    fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()> {
        let index = self.handed;
        self.handed += 1;
        let mut tally = Tally::new(self.found.is_some());
        let Err(e) = self.read(item, data, &mut tally) else {
            return Ok(());
        };
        let e = e.context(format!("'{}'", item.path.display()));
        let (Some(found), Some(fault)) = (&mut self.found, fault_of(&e)) else {
            return Err(e);
        };
        found.push((Found::of(index, item, fault, &tally), format!("{e:#}")));
        match fault.goes_on() {
            true => Ok(()),
            false => Err(Skipped.into()),
        }
    }
}

/// `item` under the path it is extracted at, and a hard link with its
/// target under the one that is, which may be renamed when the link is not.
fn renamed_item<'a>(renamed: &Renames, item: &'a Item) -> Cow<'a, Item> {
    let path = renamed.path(&item.path);
    let target = match &item.kind {
        Kind::HardLink(target) | Kind::FileCopy(target) => match renamed.path(target) {
            Cow::Owned(t) => Some(t),
            Cow::Borrowed(_) => None,
        },
        _ => None,
    };
    if matches!(path, Cow::Borrowed(_)) && target.is_none() {
        return Cow::Borrowed(item);
    }
    Cow::Owned(Item {
        path: path.into_owned(),
        kind: match target {
            Some(t) if matches!(item.kind, Kind::FileCopy(_)) => Kind::FileCopy(t),
            Some(t) => Kind::HardLink(t),
            None => item.kind.clone(),
        },
        ..item.clone()
    })
}

pub(crate) fn is_interrupt(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<io::Error>())
        .any(|io| io.kind() == io::ErrorKind::Interrupted)
}

/// The target of a symlink a stream hands over as its data, refused here
/// if making the link at the end would refuse it: by then the archive
/// bytes it came from are gone. A symlink cannot point at an empty path or
/// one with a NUL byte in it on any system that has them, nor at one longer
/// than the system's own limit ([`platform::MAX_LINK_TARGET`]).
pub(crate) fn link_target(link: Option<Vec<u8>>) -> Result<PathBuf> {
    let target = String::from_utf8(link.unwrap_or_default())
        .map_err(|_| anyhow!("the link target is not valid UTF-8"))?;
    if target.is_empty() {
        bail!("the link has an empty target");
    }
    if target.contains('\0') {
        bail!("the link target contains a NUL byte");
    }
    check_link_target_len(target.len() as u64)?;
    Ok(PathBuf::from(target))
}

pub(crate) fn check_link_target_len(len: u64) -> Result<()> {
    if len > platform::MAX_LINK_TARGET as u64 {
        bail!(
            "the link target is {len} bytes long, and links on this system take at most {}",
            platform::MAX_LINK_TARGET
        );
    }
    Ok(())
}

/// A write error that means the volume ran out of room, however deep the
/// decoder wrapped it. The next batch's pre-check can only see the space
/// there was when it started, so a program filling the disk in between shows
/// up here instead. Matched by kind, which std maps from `ENOSPC`,
/// `ERROR_DISK_FULL` and `ERROR_HANDLE_DISK_FULL`; the raw numbers for those
/// differ per system and clash with unrelated errors elsewhere.
fn is_disk_full(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<io::Error>())
        .any(|io| {
            matches!(
                io.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            )
        })
}

/// What a batch may fill of the `avail` bytes free past `--keep-free` on a
/// disk of `total` bytes once its first unit is taken. The space check
/// ([`replay`]) counts one unit at a time, which is what a run needs at
/// least; a run takes more units at once only within this, so it never
/// needs more than the check reports. Disks give writes less room than
/// they report free: APFS images of 20 MB, 50 MB, 100 MB, 200 MB, 1 GB and
/// 4 GB, filled with `dd`, stopped 1124, 1540, 2504, 4584, 21444 and
/// 32844 KiB short of what `statfs` reported. A sixteenth of the disk,
/// from 1 MiB to 64 MiB, is left over all of them; a disk that holds back
/// more is met by taking the batch back and going one unit at a time.
pub(crate) fn batch_room(avail: u64, total: u64) -> u64 {
    avail.saturating_sub((total / 16).clamp(1 << 20, 64 << 20))
}

/// Roll back the resume point only if the old journal is still in place.
/// A folder flush can fail after the new journal has replaced it.
fn restore_resume_if_not_replaced(
    resume: &mut Option<Resume>,
    prev: Option<Resume>,
    err: &anyhow::Error,
) {
    if err.downcast_ref::<fsutil::NotReplaced>().is_some() {
        *resume = prev;
    }
}

/// A journal save that failed for want of space before the new journal
/// took the old one's place, which is still in force.
fn journal_full(e: &anyhow::Error) -> bool {
    is_disk_full(e) && e.downcast_ref::<fsutil::NotReplaced>().is_some()
}

/// The journal's fields a commit changes, as they were before it.
struct Before {
    committed_len: u64,
    links: usize,
    damaged: usize,
    rar_initial: Option<archive::rar_volumes::Volumes>,
    volumes_out: Option<archive::rar_volumes::Volumes>,
    resume: Option<Resume>,
    done: bool,
    job_resume: Option<Resume>,
}

/// The batch never reached a commit, so its units are still whole in the
/// archive and a rerun picks them up where this one stopped.
fn out_of_space(e: anyhow::Error, what: &str) -> anyhow::Error {
    if !is_disk_full(&e) {
        return e;
    }
    e.context(NoRoom {
        message: format!(
            "not enough disk space to continue: {what} could not be written because the disk \
             filled up.\nProgress is saved; free up space and resume the extraction"
        ),
        more: None,
        shared: Shared::default(),
    })
}

/// The run stopped at a resume point because the disk is too full to go on.
/// Front ends look for it to offer waiting for space. `more` is how much
/// is missing, when the stop knows.
#[derive(Debug)]
pub struct NoRoom {
    message: String,
    pub more: Option<u64>,
    /// What of the archive something else held at the stop.
    shared: Shared,
}

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NoRoom {}

/// How much more space the stop `e` needs, if it is a stop for want of
/// space (`Some(None)` when the amount is not known).
pub fn no_room(e: &anyhow::Error) -> Option<Option<u64>> {
    e.downcast_ref::<NoRoom>().map(|n| n.more)
}

/// Whether the space the stop `e` lacks may come back by itself, because only
/// a snapshot the system deletes held the archive's data: at the stop, or by
/// the plan the run started with ([`crate::session::SpacePlan::snapshot_only`]).
/// The space can come back some seconds after the snapshot is gone.
pub fn snapshot_may_free(e: &anyhow::Error, at_start: bool) -> bool {
    e.downcast_ref::<NoRoom>()
        .is_some_and(|n| n.shared.lasting == 0 && (at_start || n.shared.snapshot > 0))
}

fn describe(units: &[Unit]) -> String {
    let items: usize = units.iter().map(|u| u.items.len()).sum();
    match units {
        [one] if one.items.len() == 1 => format!("'{}'", one.items[0].path.display()),
        _ => format!("the next block of {items} files"),
    }
}

/// Flushes the entry of each folder made for the output in the folder above
/// it, from the topmost down. A batch flushes its folders up to the output
/// folder only, so without this a power cut could lose the output folder,
/// and every file in it, after the archive is cut. On Linux the batch's
/// `syncfs` covers these entries too; on Windows a folder cannot be
/// flushed (see `platform::sync_dir`).
fn flush_created_folders(created: &[PathBuf]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    if test_knob("HATCHZIP_FAIL_OUTPUT_FOLDER_FLUSH").is_some() {
        bail!("simulated output folder flush failure");
    }
    if !platform::SYNC_EACH_FILE {
        return Ok(());
    }
    for dir in created.iter().rev() {
        fsutil::sync_dir(dir.parent().unwrap_or(Path::new(".")))?;
    }
    Ok(())
}

/// Flushes a file that a resume point lies in. The room left is checked
/// right after the point, so what the file system took ahead of the file is
/// given back first, or a run on a slow disk would stop short of its plan.
pub(crate) fn flush_so_far(file: &File) -> io::Result<()> {
    platform::give_back_ahead(file)?;
    file.sync_all()
}

/// Settings only the test suite uses. Release builds ignore them.
pub(crate) fn test_knob(name: &str) -> Option<u32> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(name).ok()?.parse().ok()
}

/// Lets the test suite write as slowly as to a busy disk, so that a file's
/// data reaches the disk while the file still grows:
/// `HATCHZIP_SLOW_DISK=<milliseconds>` for each MiB written.
pub(crate) fn slow_disk_for_test(written: usize) {
    if let Some(ms) = test_knob("HATCHZIP_SLOW_DISK") {
        let us = u64::from(ms) * 1000 * written as u64 / BUF_SIZE as u64;
        std::thread::sleep(std::time::Duration::from_micros(us));
    }
}

/// Lets the test suite remove a finished file before its batch or resume
/// point is flushed, as antivirus software might:
/// `HATCHZIP_REMOVE_BEFORE_FLUSH=<path>`, relative to the output folder.
fn remove_before_flush(out: &Path) {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(path) = std::env::var_os("HATCHZIP_REMOVE_BEFORE_FLUSH") {
        let _ = fs::remove_file(out.join(path));
    }
}

/// Lets the test suite kill the process at the two moments that matter for
/// crash safety: after a batch is on disk, and after it is journaled.
pub(crate) fn crash_point(name: &str) {
    // Let a test change a file while the run still holds its handles.
    if cfg!(debug_assertions) && std::env::var("HATCHZIP_PAUSE_AT").as_deref() == Ok(name) {
        eprintln!("PAUSED {name}");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    if crash_due(name) {
        std::process::abort();
    }
}

/// Whether [`crash_point`] would stop the run at `name`, for a point that
/// has something to do before it stops.
pub(crate) fn crash_due(name: &str) -> bool {
    if !cfg!(debug_assertions) || std::env::var("HATCHZIP_CRASH_AT").map_or(true, |v| v != name) {
        return false;
    }
    static PASSED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    PASSED.fetch_add(1, Ordering::Relaxed) >= test_knob("HATCHZIP_CRASH_AFTER").unwrap_or(0)
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    // Step up from 999.95, not 1000: the value is printed with one decimal,
    // so anything from there would show as "1000.0" of the smaller unit.
    while v >= 999.95 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{Opened, Worker};

    /// Stands in for a format: these tests only plan, they never decode.
    struct NoFormat;

    impl Format for NoFormat {
        fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
            bail!("nothing is decoded in these tests")
        }
    }

    /// A size that rounds up to 1000 of a unit is shown as 1 of the next one.
    #[test]
    fn human_rounds_into_the_next_unit() {
        for (bytes, shown) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 KB"),
            (999_949, "999.9 KB"),
            (999_950, "1.0 MB"),
            (999_999, "1.0 MB"),
            (1_000_000, "1.0 MB"),
            (999_960_000, "1.0 GB"),
            (1_500_000_000_000, "1.5 TB"),
            (2_000_000_000_000_000, "2000.0 TB"),
        ] {
            assert_eq!(human(bytes), shown, "{bytes} bytes");
        }
    }

    /// A decoder that fails inside a read returns nothing of that read, so
    /// where damage is gone past it is asked for a little at a time: what
    /// came before the failing read is kept, and reported with the failure.
    #[test]
    fn small_reads_keep_what_came_before_a_failed_one() {
        /// Hands out up to 10 bytes a read, and fails any read that would
        /// reach byte `fails_at`, as a decoder does.
        struct Decoder {
            at: usize,
            fails_at: usize,
            reads: Vec<usize>,
        }
        impl Read for Decoder {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads.push(buf.len());
                let n = buf.len().min(10).min(50 - self.at);
                if self.at + n > self.fails_at {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "damaged"));
                }
                buf[..n].fill(7);
                self.at += n;
                Ok(n)
            }
        }
        let decoder = |fails_at| Decoder {
            at: 0,
            fails_at,
            reads: Vec::new(),
        };

        // One read as long as the buffer: nothing of it comes out.
        let mut d = decoder(8);
        let mut buf = [0u8; 32];
        let read = fill(&mut d, &mut buf, 32);
        assert_eq!((read.len, read.ended), (0, false));
        assert!(read.failed.is_some());
        assert_eq!(d.reads, [32]);

        // Reads of 4: the 4 bytes before the failing read are kept.
        let mut d = decoder(6);
        let read = fill(&mut d, &mut buf, 4);
        assert_eq!((read.len, read.ended), (4, false));
        assert!(read.failed.is_some());
        assert_eq!(d.reads, [4, 4]);
        assert_eq!(buf[..4], [7; 4]);

        // Without a failure the buffer is filled, in reads of that size,
        // and the end of the data is reported once it is reached.
        let mut d = decoder(usize::MAX);
        let read = fill(&mut d, &mut buf, 4);
        assert_eq!((read.len, read.ended), (32, false));
        assert!(read.failed.is_none());
        assert_eq!(d.reads, [4; 8]);
        let read = fill(&mut d, &mut buf, 4);
        assert_eq!((read.len, read.ended), (18, true));
        assert!(read.failed.is_none());

        // The ordinary way: one read, however much it returns.
        let mut d = decoder(usize::MAX);
        let read = fill(&mut d, &mut buf, 32);
        assert_eq!((read.len, read.ended), (10, false));
        assert_eq!(d.reads, [32]);
    }

    /// A sink that writes gathers what a decoder returns in small reads, so
    /// that a file is not written a few kilobytes at a time. The decoder
    /// cannot tell: it is asked for the same reads in the same order as
    /// when each one is written before the next, the same bytes come out,
    /// and what came before a failed read is handed on with the failure.
    #[test]
    fn gathered_reads_are_the_reads_of_one_at_a_time() {
        const ROOM: usize = 1 << 20;
        /// Hands out up to `step` bytes a read, and fails any read that
        /// would reach byte `fails_at`, as a decoder does.
        struct Decoder {
            at: usize,
            len: usize,
            step: usize,
            fails_at: usize,
            reads: Vec<usize>,
        }
        impl Read for Decoder {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads.push(buf.len());
                let n = buf.len().min(self.step).min(self.len - self.at);
                if self.at + n > self.fails_at {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "damaged"));
                }
                for (i, b) in buf[..n].iter_mut().enumerate() {
                    *b = ((self.at + i) % 251) as u8;
                }
                self.at += n;
                Ok(n)
            }
        }
        struct Drained {
            bytes: Vec<u8>,
            failed: bool,
            /// What each read was offered.
            reads: Vec<usize>,
            /// How much a sink would have written each time.
            writes: Vec<usize>,
        }
        fn drain(mut d: Decoder, next: fn(&mut dyn Read, &mut [u8]) -> Filled) -> Drained {
            let mut buf = vec![0; GATHER + ROOM];
            let (mut bytes, mut writes) = (Vec::new(), Vec::new());
            loop {
                let read = next(&mut d, &mut buf);
                bytes.extend_from_slice(&buf[..read.len]);
                writes.push(read.len);
                if read.ended || read.failed.is_some() {
                    return Drained {
                        bytes,
                        failed: read.failed.is_some(),
                        reads: d.reads,
                        writes,
                    };
                }
            }
        }
        let len = 2 * ROOM + 5000;
        for (step, fails_at) in [
            (8192, usize::MAX),
            (8192, 0),
            (8192, GATHER + 100),
            (8192, len - 1),
            (1000, usize::MAX),
            (1000, 2 * GATHER),
            // A decoder that fills what it is offered: one read a write.
            (ROOM, usize::MAX),
            (ROOM, ROOM + 1),
        ] {
            let decoder = || Decoder {
                at: 0,
                len,
                step,
                fails_at,
                reads: Vec::new(),
            };
            let one = drain(decoder(), |d, buf| fill(d, &mut buf[..ROOM], ROOM));
            let many = drain(decoder(), |d, buf| gather(d, buf, ROOM));
            let case = format!("reads of {step}, failing at {fails_at}");
            assert_eq!(many.reads, one.reads, "{case}");
            assert!(many.reads.iter().all(|&offered| offered == ROOM), "{case}");
            assert!(many.bytes == one.bytes, "{case}");
            assert_eq!(many.failed, one.failed, "{case}");
            assert_eq!(many.failed, fails_at < len, "{case}");
            let before_failure = match fails_at < len {
                true => fails_at / step * step,
                false => len,
            };
            assert_eq!(many.bytes.len(), before_failure, "{case}");
            // Every write but the last holds at least GATHER, and less than
            // one read more.
            let (_, full) = many.writes.split_last().unwrap();
            assert!(
                full.iter().all(|&w| w >= GATHER && w < GATHER + step),
                "{case}: {:?}",
                many.writes
            );
            if step == ROOM {
                assert!(full.iter().all(|&w| w == ROOM), "{case}");
            }
        }
    }

    /// The list of damaged entries is left in the output folder under its
    /// name, is the extraction's own when it is there word for word, and
    /// never goes over anything else.
    #[test]
    fn the_list_of_damaged_entries_replaces_nothing() {
        let out = scratch("damaged-list");
        let journal = |keep: bool, damaged: &str| -> Journal {
            serde_json::from_str(&format!(
                r#"{{"version":{version},"format":"zip","parts":[["game.zip",9]],"tail_start":0,
                    "tail_crc":0,"output":"out","total_size":0,"committed_len":0,"links":[],
                    "keep":{keep},"skip_damaged":true,"damaged":[{damaged}]}}"#,
                version = crate::journal::DAMAGED_VERSION,
            ))
            .unwrap()
        };
        let saved = r#"{"path":"a/b.bin","size":9,"saved":9,"why":"checksum"}"#;
        let lost = r#"{"path":"a/c.bin","size":5,"saved":0,"why":"after_damage"}"#;
        let streamed = r#"{"path":"d.bin","size":9,"saved":6,"why":"decode","reread_from":4}"#;

        // Nothing damaged, nothing written.
        assert_eq!(write_damaged_list(&journal(false, ""), &out).unwrap(), None);
        assert!(!out.join(DAMAGED_LIST).exists());

        let both = journal(false, &format!("{saved},{lost},{streamed}"));
        let list = write_damaged_list(&both, &out).unwrap().unwrap();
        assert_eq!(list, out.join(DAMAGED_LIST));
        let text = fs::read_to_string(&list).unwrap().replace('\\', "/");
        assert!(text.starts_with("Entries of game.zip that HatchZip did not extract whole"));
        assert!(
            text.contains("\na/b.bin: all 9 bytes saved as a/b.bin.damaged (the data does not")
        );
        assert!(text.contains("\na/c.bin: nothing saved of 5 bytes (it follows a damaged entry"));
        assert!(text.contains(
            "\nd.bin: 6 of 9 bytes saved as d.bin.damaged (its data could not be decoded past \
             that point; only what follows byte 4 of it was decoded a second time"
        ));
        assert!(
            text.contains("removed from the archive with the rest"),
            "{text}"
        );
        assert_eq!(text.lines().count(), 7, "{text}");

        // A run that stopped before its journal went writes it again, to
        // the same file.
        assert_eq!(write_damaged_list(&both, &out).unwrap(), Some(list.clone()));
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1);

        // Anything else at the name stays, and the list gets a number.
        let other = journal(true, saved);
        let second = write_damaged_list(&other, &out).unwrap().unwrap();
        assert_eq!(second, out.join("hatchzip-damaged-entries-2.txt"));
        assert_eq!(fs::read_to_string(&list).unwrap().replace('\\', "/"), text);
        let kept = fs::read_to_string(&second).unwrap();
        assert!(
            kept.contains("The archive was kept and still holds every one"),
            "{kept}"
        );
        assert!(!kept.contains("removed from the archive"), "{kept}");
        assert_eq!(write_damaged_list(&other, &out).unwrap(), Some(second));
        // With nothing saved of any, nothing is said to be left.
        let none = journal(false, lost);
        let third = write_damaged_list(&none, &out).unwrap().unwrap();
        assert_eq!(third, out.join("hatchzip-damaged-entries-3.txt"));
        let nothing = fs::read_to_string(&third).unwrap();
        assert!(
            nothing.contains("and nothing of them was saved"),
            "{nothing}"
        );
        fs::remove_dir_all(&out).unwrap();
    }

    /// A front end that only shows a warning still says an extraction went
    /// past damaged entries, and one with none says nothing new.
    #[test]
    fn the_notice_names_the_damaged_entries() {
        let entry = |path: &str, saved| DamagedEntry {
            path: PathBuf::from(path),
            size: 10,
            saved,
            why: Damage::Decode,
            reread_from: 0,
            parts: Vec::new(),
        };
        let done = |damaged: Vec<DamagedEntry>, warning: Option<&str>| Finished {
            volumes_left: Vec::new(),
            warning: warning.map(String::from),
            damaged,
            list: None,
            beside: Vec::new(),
            renamed_symlinks: Vec::new(),
        };
        assert_eq!(done(Vec::new(), None).notice(), None);
        assert_eq!(done(Vec::new(), Some("w")).notice().as_deref(), Some("w"));
        assert_eq!(
            done(vec![entry("a.txt", 4)], None).notice().unwrap(),
            "'a.txt' is damaged in the archive and was not extracted whole: what decoded of it \
             is saved as 'a.txt.damaged'"
        );
        assert_eq!(
            done(vec![entry("a.txt", 0)], Some("w")).notice().unwrap(),
            "'a.txt' is damaged in the archive and was not extracted: nothing of it could be \
             decoded. w"
        );
        assert_eq!(
            done(vec![entry("a.txt", 4), entry("b.txt", 0)], None)
                .notice()
                .unwrap(),
            "2 entries are damaged in the archive and were not extracted whole, 'a.txt' among \
             them: what decoded of 1 of them is saved under the entry's name plus .damaged"
        );
    }

    /// The folder that decides is the one holding the first names to differ.
    #[test]
    fn names_meet_where_they_first_differ() {
        for (a, b, folder) in [
            ("a/Makefile", "a/makefile", "a"),
            ("Makefile", "makefile", ""),
            ("D/x", "d/x", ""),
            ("D", "d/inner.txt", ""),
            ("a/B/c/F", "a/b/c/f", "a"),
        ] {
            assert_eq!(
                meeting_folder(Path::new(a), Path::new(b)),
                Path::new(folder),
                "{a} and {b}"
            );
        }
    }

    fn clashes(paths: &[&'static str]) -> CaseClashes {
        let mut names: Vec<(String, &Path, bool)> = paths
            .iter()
            .map(|p| (crate::fsutil::fold_name(p), Path::new(*p), true))
            .collect();
        names.sort_unstable();
        CaseClashes::of(&names)
    }

    /// Names that only full case folding or normalization makes one, which
    /// lowercasing alone misses, still pair up, and outside ASCII.
    #[test]
    fn names_a_filesystem_folds_together_pair_up() {
        for pair in [
            ["stra\u{df}e.txt", "STRASSE.txt"],
            ["s.txt", "\u{17f}.txt"],
            ["\u{3c3}.txt", "\u{3c2}.txt"],
            ["fi.txt", "\u{fb01}.txt"],
            ["caf\u{e9}.txt", "cafe\u{301}.txt"],
        ] {
            let c = clashes(&pair);
            assert_eq!(c.met_in.len(), 1, "{pair:?}");
            assert!(c.beyond_ascii.is_some(), "{pair:?}");
        }
        assert!(clashes(&["\u{65e5}.txt", "\u{4e2d}.txt"]).met_in.is_empty());
    }

    /// Three that clash have to name every folder where any two meet, here
    /// `x` as well as the top, or a casefolded `x` would go unnoticed.
    #[test]
    fn clashes_cover_every_folder_where_names_meet() {
        let met = clashes(&["X/a/f", "x/A/f", "x/a/f", "other", "OTHER2"]).met_in;
        assert_eq!(
            met.keys().collect::<Vec<_>>(),
            [Path::new(""), Path::new("x")]
        );
    }

    /// A file in a separate case-sensitive branch does not stop folders
    /// inside the other branch from merging on a case-insensitive mount.
    #[test]
    fn directory_aliases_need_no_case_separation_in_a_fileless_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("archive.bin");
        fs::write(&path, [0u8; 64]).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let units = ["A/f", "a/F/one.txt", "a/f/two.txt"]
            .iter()
            .enumerate()
            .map(|(i, name)| unit(i as u64, name, 1))
            .collect();
        let job = Job::build(storage, opened(units, 64), 64).unwrap();
        let clashes = job.check_layout().unwrap();
        assert_eq!(clashes.met_in.keys().collect::<Vec<_>>(), [Path::new("")]);
    }

    /// `a` as a file next to `long`, which needs `a` to be a folder.
    fn under_a_file(long: &str) -> Vec<Unit> {
        vec![unit(0, "a", 1), unit(1, long, 1)]
    }

    fn refused_for_length(units: &[Unit]) -> bool {
        crate::session::check_path_lengths(units, Path::new("out"))
            .is_err_and(|e| e.to_string().contains("longer than this system allows"))
    }

    /// Whether `a` beside it is refused for being a file where a folder is
    /// needed, which only walking the other entry's folders finds.
    fn a_needed_as_folder(units: &[Unit]) -> bool {
        check_layout(units).is_err_and(|e| {
            let e = e.to_string();
            e.starts_with("'a' is a file, but '") && e.contains("requires a folder")
        })
    }

    /// An entry 20,000 folders deep is longer than any system allows, so it
    /// is left out of the layout before its folders are walked, which would
    /// take seconds: `a`, the file it would need as a folder, passes. A run
    /// that includes it is still refused, and one that leaves it out is not.
    #[test]
    fn entries_too_deep_to_create_are_left_out_of_the_layout() {
        let deep = format!("{}f", "a/".repeat(19_999));
        let units = under_a_file(&deep);
        assert!(!a_needed_as_folder(&units));
        assert!(check_layout(&units).unwrap().met_in.is_empty());
        assert!(refused_for_length(&units));
        assert!(!refused_for_length(&units[..1]));
    }

    /// 2,048 parts, deeper than macOS or Linux can go, is checked as before
    /// where the system allows its length, as Windows does, and refused for
    /// length where it does not.
    #[test]
    fn deep_entries_the_system_can_create_are_checked_as_before() {
        let deep = format!("{}f", "a/".repeat(2047));
        assert_eq!(Path::new(&deep).components().count(), 2048);
        let units = under_a_file(&deep);
        let fits = platform::path_len(Path::new(&deep)) <= platform::MAX_PATH_LEN;
        assert_eq!(fits, cfg!(windows));
        assert_eq!(a_needed_as_folder(&units), fits);
        assert_eq!(refused_for_length(&units), !fits);
    }

    /// A path longer than the system allows in only two parts is left out
    /// the same way, and refused by a run that includes it.
    #[test]
    fn entries_too_long_to_create_are_left_out_of_the_layout() {
        let long = format!("a/{}", "x".repeat(platform::MAX_PATH_LEN));
        let units = under_a_file(&long);
        assert!(!a_needed_as_folder(&units));
        assert!(check_layout(&units).is_ok());
        assert!(refused_for_length(&units));
        assert!(!refused_for_length(&units[..1]));
        // The same entry within the limit is still caught.
        assert!(a_needed_as_folder(&under_a_file("a/x")));
    }

    /// Folders between files must still meet the file on each side. Compare
    /// every mixture of absent paths, folders and files with all real pairs
    /// across three levels, including fileless branches between two files.
    #[test]
    fn case_folders_match_every_file_file_and_file_folder_pair() {
        let paths = [
            "A/B/C", "A/B/c", "A/b/C", "A/b/c", "a/B/C", "a/B/c", "a/b/C", "a/b/c",
        ];
        for mut choices in 0..3usize.pow(paths.len() as u32) {
            let mut names = Vec::new();
            for path in paths {
                let kind = choices % 3;
                choices /= 3;
                if kind != 0 {
                    names.push((path.to_lowercase(), Path::new(path), kind == 2));
                }
            }
            let mut expected = std::collections::BTreeSet::new();
            for (i, a) in names.iter().enumerate() {
                for b in &names[i + 1..] {
                    if a.2 || b.2 {
                        expected.insert(meeting_folder(a.1, b.1));
                    }
                }
            }
            let clashes = CaseClashes::of(&names);
            assert_eq!(
                clashes.met_in.keys().collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>(),
                "{names:?}"
            );
        }
    }

    /// A file against thousands of folders is a pair for each neighbour, not
    /// one for each combination, or a small archive could exhaust memory.
    #[test]
    fn clashes_stay_linear_in_the_names() {
        let paths: Vec<String> = (0..4096u32)
            .map(|bits| {
                (0..12)
                    .map(|i| if bits >> i & 1 == 1 { 'A' } else { 'a' })
                    .collect()
            })
            .collect();
        let mut names: Vec<(String, &Path, bool)> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| (p.to_lowercase(), Path::new(p), i % 2 == 0))
            .collect();
        names.sort_unstable();
        assert_eq!(CaseClashes::of(&names).met_in.len(), 1);
    }

    /// U+212A KELVIN SIGN lowercases to `k`, and APFS takes it for `K` even
    /// on a case-sensitive volume. Noted everywhere, since a run can go on
    /// from one system on another.
    #[test]
    fn names_beyond_ascii_are_noted_on_every_system() {
        assert!(clashes(&["K.txt", "\u{212a}.txt"]).beyond_ascii.is_some());
        assert!(clashes(&["Makefile", "makefile"]).beyond_ascii.is_none());
    }

    /// A refusal for names that differ only in case is its own error, so a
    /// front end can say what to do in its language instead of reading the
    /// English. On a disk that keeps such names apart nothing is refused.
    #[test]
    fn a_case_only_refusal_is_a_typed_error() {
        let tmp = tempfile::tempdir().unwrap();
        let got = clashes(&["Makefile", "makefile"]).check(tmp.path());
        if keeps_case_apart(tmp.path()) {
            assert!(got.is_ok(), "{got:?}");
        } else {
            let e = got.unwrap_err();
            assert!(e.downcast_ref::<CaseClash>().is_some(), "{e:#}");
        }
    }

    /// The folder asked is the one that exists nearest to where the names
    /// meet, not the output folder, which an earlier check would have passed.
    #[test]
    fn the_nearest_existing_folder_decides() {
        let tmp = tempfile::TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join("mounted")).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let result = first_not_apart(
            &out,
            [
                Path::new(""),
                Path::new("new/deep"),
                Path::new("mounted/new"),
            ],
            |dir| {
                asked.borrow_mut().push(dir.to_path_buf());
                dir != out.join("mounted")
            },
        );
        assert_eq!(
            result,
            Some((Path::new("mounted/new"), out.join("mounted")))
        );
        assert_eq!(*asked.borrow(), [out.clone(), out.join("mounted")]);
    }

    fn unit(start: u64, name: &str, size: u64) -> Unit {
        Unit {
            start,
            key: 0,
            items: vec![Item {
                path: name.into(),
                size,
                kind: Kind::File,
                mode: None,
                mtime: None,
            }],
            encrypted: false,
        }
    }

    /// A 64 byte file standing in for an archive, in its own folder.
    fn storage(test: &str) -> (PathBuf, Arc<Storage>) {
        let dir = std::env::temp_dir().join(format!("hatchzip-{test}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("archive.bin");
        fs::write(&path, [0u8; 64]).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        (dir, storage)
    }

    fn opened(units: Vec<Unit>, tail_start: u64) -> Opened {
        Opened {
            name: "test",
            format: Box::new(NoFormat),
            units,
            tail_start,
        }
    }

    /// Three units at 40, 20 and 0 of a 64 byte archive, as a job holds them.
    fn three_units(test: &str) -> (PathBuf, Job) {
        let (dir, storage) = storage(test);
        let units = vec![unit(40, "c", 24), unit(20, "b", 20), unit(0, "a", 20)];
        (dir, Job::build(storage, opened(units, 60), 64).unwrap())
    }

    fn point(unit: u64, bit: u64) -> Resume {
        Resume {
            unit,
            written: 3,
            bit,
            crc: 0,
            stream: None,
        }
    }

    /// A format whose one unit is a stream that may free its bytes from
    /// `floor` on, as a BCJ2 block whose MAIN stream is not its first does.
    struct Floored {
        stream: FloorStream,
    }

    struct FloorStream {
        profile: archive::targz::Profile,
        floor: Option<u64>,
    }

    impl archive::SolidStream for FloorStream {
        fn profile(&self) -> &archive::targz::Profile {
            &self.profile
        }

        fn walk(&self, _from: Option<&Resume>) -> Result<Box<dyn archive::SolidWalker>> {
            bail!("nothing is decoded in these tests")
        }

        fn punch_floor(&self) -> Option<u64> {
            self.floor
        }
    }

    impl Format for Floored {
        fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
            bail!("nothing is decoded in these tests")
        }

        fn solid_unit(&self, _unit: &Unit) -> Option<&dyn archive::SolidStream> {
            Some(&self.stream)
        }
    }

    /// A resumed stream's punches freed what lies between where they may
    /// start and its point, not everything from the unit's start: with the
    /// floor 30 bytes into the unit, 30 more bytes are still to be freed
    /// when the unit commits, so the run ends 30 bytes better off than if
    /// they had been freed already.
    #[test]
    fn a_resumed_stream_is_credited_from_its_punch_floor() {
        let (dir, storage) = storage("punch-floor");
        let net = |floor: Option<u64>| {
            let format = Floored {
                stream: FloorStream {
                    profile: archive::targz::Profile {
                        files: 4096,
                        ..Default::default()
                    },
                    floor,
                },
            };
            let opened = Opened {
                name: "test",
                format: Box::new(format),
                units: vec![unit(0, "a", 4000)],
                tail_start: 64,
            };
            let mut job = Job::build(storage.clone(), opened, 64).unwrap();
            job.resume = Some(point(0, 40 * 8));
            let profile = job.solid_of(0).unwrap().profile().clone();
            job.solid_cost(0, &profile, 64, true, 4096.into()).1
        };
        assert_eq!(net(Some(30)) - net(None), -30);
        // A floor before the unit's start is the unit's start.
        assert_eq!(net(Some(0)), net(None));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compressed_stream_plans_keep_headroom_after_the_output_cap() {
        let (dir, storage) = storage("stream-headroom");
        let size = 8 * 1024 * 1024;
        let opened = opened(vec![unit(0, "a", size)], 64);
        let job = Job::build(storage, opened, 64).unwrap();
        job.punch
            .set(Some(Punch {
                margin: 4096,
                overlap: 4096,
            }))
            .unwrap();
        let profile = Profile {
            files: size,
            lead: size as i128,
            ..Default::default()
        };
        let output = on_disk(&job.units[0], 4096.into()) as i128;
        let headroom = 2 * 1024 * 1024;
        let solid = job.solid_cost(0, &profile, 64, true, 4096.into());
        assert_eq!(solid, (output + headroom, output - 64));
        assert_eq!(
            job.solid_cost(0, &profile, 64, false, 4096.into()),
            (output, output)
        );

        let mut entry = Stream {
            data_start: 0,
            packed: 64,
            codec: Codec::Deflate,
            crc: None,
        };
        let deflate = job.stream_cost(0, &entry, 64, true, 4096.into());
        assert_eq!(deflate, (output + headroom, output - 64));
        entry.codec = Codec::Stored;
        assert_eq!(
            job.stream_cost(0, &entry, 64, true, 4096.into()),
            (output, output - 64)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A unit's bytes end where the unit extracted before it begins, and the
    /// first one's at the top of the archive.
    #[test]
    fn a_unit_ends_where_the_one_before_it_begins() {
        let (dir, job) = three_units("unit-end");
        assert_eq!(
            [job.unit_end(0), job.unit_end(1), job.unit_end(2)],
            [64, 40, 20]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A resume point names its unit by offset, and it need not be the first
    /// one left.
    #[test]
    fn a_resume_point_finds_its_unit_by_offset() {
        let (dir, mut job) = three_units("open-unit");
        assert_eq!(job.open_unit(), None);
        job.resume = Some(point(20, 200));
        assert_eq!(job.open_unit(), Some(1));
        assert_eq!(job.open_entry().unwrap().path, Path::new("b"));
        assert_eq!(job.open_path(), Some(Path::new("b")));
        assert!(job.resumed(1).is_some() && job.resumed(0).is_none());
        // A point at no unit's start is no open file.
        job.resume = Some(point(21, 200));
        assert_eq!(job.open_unit(), None);
        assert!(job.open_entry().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The crashed output a run keeps is the open file of the unit the point
    /// is in, wherever that unit is; the others' go.
    #[test]
    fn uncommitted_output_keeps_the_open_file_of_a_later_unit() {
        let (dir, mut job) = three_units("uncommitted-open");
        let out = scratch("uncommitted-open-out");
        for name in ["a", "b", "c"] {
            fs::write(out.join(name), b"x").unwrap();
        }
        job.started = true;
        job.resume = Some(point(20, 200));
        let names = |found: Vec<(PathBuf, u64)>| {
            let mut n: Vec<_> = found.into_iter().map(|(p, _)| p).collect();
            n.sort();
            n
        };
        assert_eq!(names(job.uncommitted(&out)), [out.join("a"), out.join("c")]);
        assert_eq!(
            names(job.discarded_output(&out)),
            [out.join("a"), out.join("b"), out.join("c")]
        );
        fs::remove_dir_all(&out).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// What a resume point already freed is counted from its unit's start,
    /// not the archive's.
    #[test]
    fn a_resumed_unit_has_freed_only_what_is_past_its_start() {
        let (dir, mut job) = three_units("solid-cost");
        job.punch.set(None).ok();
        let profile = Profile {
            files: 100,
            links: 0,
            lead: 0,
            gap: 0,
            side: 0,
            estimated: false,
            notes: Default::default(),
        };
        // The unit's one file takes its record on top of what the profile
        // measured.
        let files = 100 + ENTRY_RECORD as i128;
        // Nothing freed yet, then 10 bytes into the unit at 20.
        assert_eq!(
            job.solid_cost(1, &profile, 50, true, 4096.into()).1,
            files - 50
        );
        job.resume = Some(point(20, 30 * 8));
        assert_eq!(
            job.solid_cost(1, &profile, 50, true, 4096.into()).1,
            files - 40
        );
        // A point before the unit's start frees nothing of it.
        job.resume = Some(point(20, 10 * 8));
        assert_eq!(
            job.solid_cost(1, &profile, 50, true, 4096.into()).1,
            files - 50
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An empty folder of this test's own, under the system's temporary one.
    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hatchzip-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// What a batch claims must be on disk, whole, or the journal would
    /// truncate the archive behind a file that another program took away.
    #[test]
    fn a_batch_that_is_all_on_disk_verifies() {
        let out = scratch("verify-complete");
        fs::create_dir_all(out.join("game")).unwrap();
        fs::write(out.join("game/a"), b"hello").unwrap();
        fs::write(out.join("game/empty"), b"").unwrap();
        let batch = [unit(10, "game/a", 5), unit(20, "game/empty", 0)];
        assert!(verify_extracted(&batch, &out).is_ok());
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_missing_file_fails_verification() {
        let out = scratch("verify-missing");
        let err = verify_extracted(&[unit(0, "game/gone", 12)], &out)
            .err()
            .unwrap();
        let text = err.to_string();
        assert!(text.contains("game/gone"), "{text}");
        assert!(text.contains("disappeared"), "{text}");
        assert!(text.contains("12 bytes"), "{text}");
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_file_of_the_wrong_size_fails_verification() {
        let out = scratch("verify-size");
        fs::create_dir_all(out.join("game")).unwrap();
        fs::write(out.join("game/a"), b"abc").unwrap();
        let err = verify_extracted(&[unit(0, "game/a", 5)], &out)
            .err()
            .unwrap();
        let text = err.to_string();
        assert!(text.contains("game/a"), "{text}");
        assert!(text.contains("records 5 bytes"), "{text}");
        assert!(text.contains("has 3"), "{text}");
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_folder_at_the_name_of_a_file_fails_verification() {
        let out = scratch("verify-folder");
        fs::create_dir_all(out.join("game/a")).unwrap();
        let err = verify_extracted(&[unit(0, "game/a", 5)], &out)
            .err()
            .unwrap();
        assert!(err.to_string().contains("no longer a file"), "{err}");
        fs::remove_dir_all(&out).unwrap();
    }

    /// A folder written through a symbolic link already in the output is
    /// flushed on its own, even with nothing mounted below the output: it
    /// can be on any file system. Folders beside it are not.
    #[cfg(unix)]
    #[test]
    fn a_folder_reached_through_a_link_is_flushed_on_its_own() {
        let out = scratch("sync-through-link");
        let elsewhere = scratch("sync-through-link-target");
        fs::create_dir_all(elsewhere.join("deep")).unwrap();
        fs::create_dir_all(out.join("game/many")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, out.join("game/data")).unwrap();
        let (data, deep, many) = (
            out.join("game/data"),
            out.join("game/data/deep"),
            out.join("game/many"),
        );
        let dirs = [data.as_path(), deep.as_path(), many.as_path()];
        // On the output's file system, as in the test: nothing more to do.
        assert!(other_filesystems(&out, dirs, Some(Vec::new()), false).is_empty());
        // Taken for another one: the first folder there stands for both.
        assert_eq!(
            other_filesystems(&out, dirs, Some(Vec::new()), true),
            vec![data.clone()]
        );
        // The same without the mount table.
        assert_eq!(other_filesystems(&out, dirs, None, true), [data]);
        fs::remove_dir_all(&out).unwrap();
        fs::remove_dir_all(&elsewhere).unwrap();
    }

    /// A folder goes with the innermost mount it is in, by whole names.
    #[test]
    fn a_folder_goes_with_the_innermost_mount_it_is_in() {
        let out = scratch("sync-mounts");
        for d in ["a/data/x", "a/database", "b"] {
            fs::create_dir_all(out.join(d)).unwrap();
        }
        let (a, data) = (out.join("a"), out.join("a/data"));
        let mounts = Some(vec![a.clone(), data.clone()]);
        let x = out.join("a/data/x");
        let database = out.join("a/database");
        let b = out.join("b");
        let only = |dirs: &[&Path]| {
            let mut got = other_filesystems(&out, dirs.iter().copied(), mounts.clone(), false);
            got.sort();
            got
        };
        assert_eq!(only(&[&x]), vec![data.clone()]);
        assert_eq!(only(&[&database]), vec![a.clone()]);
        assert!(only(&[&b]).is_empty());
        assert_eq!(only(&[&x, &database, &b, &data]), [a, data]);
        fs::remove_dir_all(&out).unwrap();
    }

    /// The link points at a file of exactly the recorded size, so only a
    /// check that never follows links can refuse it.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_name_of_a_file_fails_verification() {
        let out = scratch("verify-link");
        fs::write(out.join("real"), b"hello").unwrap();
        std::os::unix::fs::symlink("real", out.join("link")).unwrap();
        let err = verify_extracted(&[unit(0, "link", 5)], &out).err().unwrap();
        assert!(err.to_string().contains("no longer a file"), "{err}");
        fs::remove_dir_all(&out).unwrap();
    }

    /// Folders and links are not on disk yet when a batch commits; links are
    /// made at the very end.
    #[test]
    fn other_kinds_of_entries_are_not_verified() {
        let out = scratch("verify-kinds");
        let item = |kind: Kind| Item {
            path: "absent".into(),
            size: 0,
            kind,
            mode: None,
            mtime: None,
        };
        let batch = Unit {
            start: 0,
            key: 0,
            items: vec![
                item(Kind::Dir),
                item(Kind::Symlink),
                item(Kind::HardLink("absent".into())),
            ],
            encrypted: false,
        };
        assert!(verify_extracted(&[batch], &out).is_ok());
        fs::remove_dir_all(&out).unwrap();
    }

    /// What a sink would record for `data` written at `name`, from `from`.
    fn written(name: &str, data: &[u8], from: usize, part: bool) -> Written {
        Written {
            path: name.into(),
            at: if part { At::Part } else { At::Final },
            from: from as u64,
            len: data.len() as u64,
            crc: crc32fast::hash(&data[from..]),
            head: None,
            unreadable: false,
        }
    }

    static NO_STOP: AtomicBool = AtomicBool::new(false);

    /// With no resume point in force, so `restore` would take the archive.
    fn checking(out: &Path) -> Checking<'_> {
        Checking {
            out,
            stop: &NO_STOP,
            restorable: true,
        }
    }

    fn reads_back(w: &Written, out: &Path) -> Result<()> {
        // A buffer shorter than the files, so a read takes several rounds.
        w.read_back(&checking(out), &mut [0; 7])
    }

    #[test]
    fn a_file_as_it_was_written_reads_back() {
        let out = scratch("read-back-whole");
        fs::write(out.join("a"), b"hello, archive").unwrap();
        fs::write(out.join("empty"), b"").unwrap();
        assert!(reads_back(&written("a", b"hello, archive", 0, false), &out).is_ok());
        assert!(reads_back(&written("empty", b"", 0, false), &out).is_ok());
        assert!(
            read_back(
                &[
                    written("a", b"hello, archive", 0, false),
                    written("empty", b"", 0, false)
                ],
                checking(&out),
                true
            )
            .is_ok()
        );
        fs::remove_dir_all(&out).unwrap();
    }

    /// The same length under the same name: only the content tells that this
    /// is not the file the run wrote.
    #[test]
    fn another_file_of_the_same_length_does_not_read_back() {
        let out = scratch("read-back-replaced");
        fs::write(out.join("a"), b"hello, archivf").unwrap();
        let w = written("a", b"hello, archive", 0, false);
        assert!(verify_extracted(&[unit(0, "a", 14)], &out).is_ok());
        let text = reads_back(&w, &out).err().unwrap().to_string();
        assert!(text.contains("'a' does not read back"), "{text}");
        assert!(text.contains("The archive still holds it"), "{text}");
        for together in [true, false] {
            let text = read_back(std::slice::from_ref(&w), checking(&out), together)
                .err()
                .unwrap()
                .to_string();
            assert!(text.contains("'a' does not read back"), "{text}");
        }
        fs::remove_dir_all(&out).unwrap();
    }

    /// A streamed file at a resume point: only the stretch since the last
    /// point is compared, under the part name, and what came before it is
    /// not read.
    #[test]
    fn a_stretch_reads_back_from_where_it_begins() {
        let out = scratch("read-back-stretch");
        let part = out.join(format!("big{PART_SUFFIX}"));
        fs::write(&part, b"XXXXXXstretch").unwrap();
        assert!(reads_back(&written("big", b"before stretch", 7, true), &out).is_err());
        assert!(reads_back(&written("big", b"beforestretch", 6, true), &out).is_ok());

        fs::write(&part, b"beforestretcH").unwrap();
        let text = reads_back(&written("big", b"beforestretch", 6, true), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(text.contains("past byte 6 of it"), "{text}");
        fs::remove_dir_all(&out).unwrap();
    }

    /// Once archive bytes behind a file are freed, a rerun can't write it
    /// again, so the message asks for the file back instead.
    #[test]
    fn a_missing_file_says_whether_the_archive_still_holds_it() {
        let out = scratch("read-back-missing");
        let whole = reads_back(&written("gone", b"hello", 0, false), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(whole.contains("'gone' disappeared"), "{whole}");
        assert!(whole.contains("still holds it (5 bytes)"), "{whole}");
        assert!(whole.contains("exclude the output folder"), "{whole}");

        let part = reads_back(&written("gone", b"hello", 0, true), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(
            part.contains("The archive still holds it, and nothing more was cut"),
            "{part}"
        );

        let freed = reads_back(&written("gone", b"hello", 3, false), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(freed.contains("'gone' disappeared"), "{freed}");
        assert!(
            freed.contains("the 3 bytes at its start is already released"),
            "{freed}"
        );
        assert!(freed.contains("Put the file back"), "{freed}");
        assert!(
            freed.contains(&out.join("gone").display().to_string()),
            "{freed}"
        );
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn a_file_of_another_length_does_not_read_back() {
        let out = scratch("read-back-length");
        fs::write(out.join("a"), b"hell").unwrap();
        let text = reads_back(&written("a", b"hello", 0, false), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(text.contains("records 5 bytes"), "{text}");
        assert!(text.contains("has 4"), "{text}");

        // Shorter than what was freed: nothing can write those bytes again.
        let part = out.join(format!("big{PART_SUFFIX}"));
        fs::write(&part, b"be").unwrap();
        let text = reads_back(&written("big", b"beforestretch", 6, true), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(text.contains("13 bytes of it were written"), "{text}");
        assert!(text.contains("already released"), "{text}");

        // Longer than that: the next run cuts it back to the point.
        fs::write(&part, b"beforestre").unwrap();
        let text = reads_back(&written("big", b"beforestretch", 6, true), &out)
            .err()
            .unwrap()
            .to_string();
        assert!(text.contains("extract that part again"), "{text}");
        fs::remove_dir_all(&out).unwrap();
    }

    /// The link points at a file with exactly the content written, so only a
    /// read that never follows links can refuse it.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_same_content_does_not_read_back() {
        let out = scratch("read-back-link");
        fs::write(out.join("real"), b"hello").unwrap();
        std::os::unix::fs::symlink("real", out.join("link")).unwrap();
        let err = reads_back(&written("link", b"hello", 0, false), &out)
            .err()
            .unwrap();
        assert!(err.to_string().contains("no longer a file"), "{err}");
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn shared_link_finalization_preserves_an_existing_file() {
        let out = tempfile::tempdir().unwrap();
        fs::write(out.path().join("target"), b"archive data").unwrap();
        fs::write(out.path().join("occupied"), b"user data").unwrap();
        let links = ["occupied", "new"].map(|name| Link {
            path: name.into(),
            target: "target".into(),
            kind: LinkKind::Symbolic,
            target_hash: None,
            copy_mode: None,
            copy_mtime: None,
        });

        let err = make_final_links(&links, out.path(), None).unwrap_err();
        assert!(err.to_string().contains("1 link could not be created"));
        assert_eq!(fs::read(out.path().join("occupied")).unwrap(), b"user data");
        assert!(platform::symlink_is_ours(
            &out.path().join("new"),
            Path::new("target")
        ));
    }

    /// A hard link that falls back to a copy never writes into a leftover
    /// part it could not remove: that part can be the target itself.
    #[cfg(unix)]
    #[test]
    fn a_link_copy_leaves_a_part_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt;
        let out = scratch("link-copy-leftover");
        fs::write(out.join("t"), b"hello").unwrap();
        fs::hard_link(out.join("t"), part_path(&out.join("l"))).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the folder's mode, so nothing can fail here.
        let ignored = fs::write(out.join("probe"), b"").is_ok();
        let link = Link {
            path: "l".into(),
            target: "t".into(),
            kind: LinkKind::Hard,
            target_hash: None,
            copy_mode: None,
            copy_mtime: None,
        };
        let made = make_link(&link, &out, None);
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
        if !ignored {
            assert!(made.is_err());
            assert_eq!(fs::read(out.join("t")).unwrap(), b"hello");
        }
        fs::remove_dir_all(&out).unwrap();
    }

    /// An archive can give a file a mode its owner can't read with. Its
    /// length is still checked; that it can't be opened is not a failure.
    #[cfg(unix)]
    #[test]
    fn a_file_the_archive_makes_unreadable_passes_on_its_length() {
        use std::os::unix::fs::PermissionsExt;
        let out = scratch("read-back-unreadable");
        fs::write(out.join("a"), b"hello").unwrap();
        fs::set_permissions(out.join("a"), fs::Permissions::from_mode(0o200)).unwrap();
        let mut w = written("a", b"hello", 0, false);
        w.unreadable = true;
        assert!(reads_back(&w, &out).is_ok());
        w.len = 6;
        assert!(reads_back(&w, &out).is_err());

        let item = |mode| Item {
            path: "a".into(),
            size: 5,
            kind: Kind::File,
            mode,
            mtime: None,
        };
        assert!(owner_cannot_read(&item(Some(0o200))));
        assert!(!owner_cannot_read(&item(Some(0o400))));
        assert!(!owner_cannot_read(&item(None)));
        fs::remove_dir_all(&out).unwrap();
    }

    /// A file antivirus software took is not always one to put back: the
    /// message offers allowing it to someone who trusts the archive and a
    /// way back to someone who does not, and never says to stop scanning.
    #[test]
    fn a_missing_file_offers_a_way_on_and_a_way_back() {
        let out = scratch("read-back-advice");
        let w = written("gone", b"hello", 0, false);
        let text = reads_back(&w, &out).err().unwrap().to_string();
        assert!(
            text.contains(
                "If you trust this archive, allow the file or exclude the output folder in your \
                 antivirus software, then run the same command again. If you do not, `hatchzip \
                 restore` makes what is left a normal archive again"
            ),
            "{text}"
        );
        assert!(text.contains("nothing more was cut"), "{text}");
        for never in ["turn off", "switch off", "disable"] {
            assert!(!text.to_lowercase().contains(never), "{text}");
        }

        // With a resume point in force `restore` refuses the archive, so it
        // is not offered.
        let pointed = Checking {
            restorable: false,
            ..checking(&out)
        };
        let text = w.read_back(&pointed, &mut [0; 7]).err().unwrap();
        let text = text.to_string();
        assert!(text.contains("If you trust this archive"), "{text}");
        assert!(!text.contains("restore"), "{text}");
        fs::remove_dir_all(&out).unwrap();
    }

    /// When the stretch past a resume point does not match, the bytes
    /// before it decide what a rerun can do. Where the point holds their
    /// checksum the message goes by it, and elsewhere says they were not
    /// compared.
    #[test]
    fn a_stretch_that_differs_says_what_is_known_of_the_bytes_before_it() {
        let out = scratch("read-back-head");
        let part = out.join(format!("big{PART_SUFFIX}"));
        let stretch = |head| Written {
            head,
            ..written("big", b"beforestretch", 6, true)
        };
        let says = |w: &Written| reads_back(w, &out).err().unwrap().to_string();
        let before = crc32fast::hash(b"before");

        // Changed past the point only.
        fs::write(&part, b"beforestretcH").unwrap();
        let text = says(&stretch(Some(before)));
        assert!(text.contains("'big' does not read back"), "{text}");
        assert!(text.contains("It differs past byte 6"), "{text}");
        assert!(
            text.contains("the 6 bytes before that are as they were written"),
            "{text}"
        );
        assert!(text.contains("extract that part again"), "{text}");
        let text = says(&stretch(None));
        assert!(
            text.contains("the 6 bytes before that were not compared"),
            "{text}"
        );
        assert!(!text.contains("where it differs"), "{text}");

        // Another file altogether: nothing can write its start again.
        fs::write(&part, b"BEFOREstretcH").unwrap();
        let text = says(&stretch(Some(before)));
        assert!(
            text.contains("The 6 bytes at its start differ as well"),
            "{text}"
        );
        assert!(text.contains("already released"), "{text}");
        assert!(text.contains("Put the file back as it was at"), "{text}");
        assert!(text.contains(&part.display().to_string()), "{text}");
        assert!(!text.contains("extract that part again"), "{text}");

        // A start that differs goes unseen while the stretch matches: the
        // read back never reads before the point. A resume does.
        fs::write(&part, b"BEFOREstretch").unwrap();
        assert!(reads_back(&stretch(Some(before)), &out).is_ok());
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn the_start_of_a_file_is_summed_up_to_a_length() {
        let out = scratch("crc-of-start");
        fs::write(out.join("a"), b"beforestretch").unwrap();
        let mut file = File::open(out.join("a")).unwrap();
        let mut sum =
            |len, stop: bool| crc_of_start(&mut file, len, &mut [0; 4], &AtomicBool::new(stop));
        assert_eq!(sum(6, false).unwrap(), crc32fast::hash(b"before"));
        assert_eq!(sum(0, false).unwrap(), crc32fast::hash(b""));
        // Shorter than asked: all there is, which then matches nothing.
        assert_eq!(sum(99, false).unwrap(), crc32fast::hash(b"beforestretch"));
        assert_eq!(sum(6, true).unwrap_err().kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(&out).unwrap();
    }

    /// A stop request ends a read back before the file is read to its end,
    /// with the error a pause is told by, so nothing is claimed.
    #[test]
    fn a_stop_request_ends_a_read_back() {
        let out = scratch("read-back-stop");
        fs::write(out.join("a"), b"hello, archive").unwrap();
        let stop = AtomicBool::new(true);
        let stopped = Checking {
            stop: &stop,
            ..checking(&out)
        };
        let w = written("a", b"hello, archive", 0, false);
        let e = w.read_back(&stopped, &mut [0; 7]).err().unwrap();
        assert!(is_interrupt(&e), "{e:#}");
        for together in [true, false] {
            let e = read_back(std::slice::from_ref(&w), stopped, together)
                .err()
                .unwrap();
            assert!(is_interrupt(&e), "{e:#}");
        }
        stop.store(false, Ordering::Relaxed);
        assert!(w.read_back(&stopped, &mut [0; 7]).is_ok());
        fs::remove_dir_all(&out).unwrap();
    }

    /// A file that is there with its length but refuses to be opened stops
    /// the run with the system's error behind a message that says nothing
    /// more was cut and names the way out. Only an entry whose archive mode
    /// hides it from its owner passes without being read.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_opened_stops_the_run() {
        use std::os::unix::fs::PermissionsExt;
        let out = scratch("read-back-unopened");
        fs::write(out.join("a"), b"hello").unwrap();
        fs::set_permissions(out.join("a"), fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(out.join("a")).is_ok() {
            // Root opens anything, so there is nothing to refuse.
            fs::remove_dir_all(&out).unwrap();
            return;
        }
        let w = written("a", b"hello", 0, false);
        let e = reads_back(&w, &out).err().unwrap();
        let text = e.to_string();
        assert!(text.contains("'a' could not be read back"), "{text}");
        assert!(text.contains("nothing more was cut"), "{text}");
        assert!(text.contains("to extract it again"), "{text}");
        assert!(
            text.contains("If it keeps happening, `hatchzip restore`"),
            "{text}"
        );
        assert!(text.contains("`--keep-archive`"), "{text}");
        let denied = e
            .chain()
            .filter_map(|c| c.downcast_ref::<io::Error>())
            .any(|io| io.kind() == io::ErrorKind::PermissionDenied);
        assert!(denied, "{e:#}");
        assert!(!is_interrupt(&e), "{e:#}");
        fs::remove_dir_all(&out).unwrap();
    }

    /// What each cause the platform can name is reported as. Only Windows
    /// gives an error for a scanner's refusal or a held file; the wording is
    /// the same wherever it is built.
    #[test]
    fn each_cause_of_an_unread_file_has_its_own_report() {
        use platform::Unread;
        let at = Path::new("out").join("a");
        let on_disk = |from, restorable| OnDisk {
            name: Path::new("a"),
            at: &at,
            from,
            len: 9,
            part: false,
            restorable,
        };
        let says = |file: &OnDisk, cause| {
            let e = file.report(cause, io::Error::other("the system's text"));
            // The system's own words stay behind the report.
            assert!(format!("{e:#}").ends_with(": the system's text"), "{e:#}");
            e.to_string()
        };
        let trust = "If you trust this archive, allow the file or exclude the output folder in \
                     your antivirus software, then run the same command again";

        let text = says(&on_disk(0, true), Unread::Blocked);
        assert!(
            text.contains("'a' was blocked by antivirus software"),
            "{text}"
        );
        assert!(
            text.contains("The archive still holds it (9 bytes), and nothing more was cut"),
            "{text}"
        );
        assert!(text.contains(trust), "{text}");
        assert!(text.contains("If you do not, `hatchzip restore`"), "{text}");

        // With freed bytes behind it the file is the only copy of them.
        let text = says(&on_disk(4, false), Unread::Blocked);
        assert!(text.contains("nothing more was cut"), "{text}");
        assert!(text.contains("is the only copy of them"), "{text}");
        assert!(text.contains(trust), "{text}");
        assert!(!text.contains("restore"), "{text}");

        let text = says(&on_disk(0, true), Unread::Held);
        assert!(text.contains("another program has the file open"), "{text}");
        assert!(text.contains("Nothing more was cut"), "{text}");
        assert!(
            text.contains("Run the same command again to extract it again"),
            "{text}"
        );
        assert!(!text.contains("antivirus"), "{text}");
        let text = says(&on_disk(4, false), Unread::Held);
        assert!(text.contains("to go on from byte 4 of it"), "{text}");
        assert!(!text.contains("restore"), "{text}");

        let text = says(&on_disk(0, true), Unread::Other);
        assert!(text.contains("'a' could not be read back"), "{text}");
        assert!(text.contains("nothing more was cut"), "{text}");

        // Gone between being looked at and being opened: as if never there.
        let gone = on_disk(0, true).report(Unread::Removed, io::Error::other("gone"));
        assert!(gone.to_string().contains("'a' disappeared"), "{gone}");
        assert!(gone.to_string().contains(trust), "{gone}");
    }

    /// The same for a file that could not be flushed before its batch was
    /// claimed, which is always a whole file the archive still holds.
    #[test]
    fn each_cause_of_an_unflushed_file_has_its_own_report() {
        use platform::Unread;
        let at = Path::new("out").join("a");
        let on_disk = |restorable| OnDisk {
            name: Path::new("a"),
            at: &at,
            from: 0,
            len: 9,
            part: false,
            restorable,
        };
        let says = |file: &OnDisk, cause| {
            let e = file.unflushed_as(cause, io::Error::other("the system's text"));
            assert!(format!("{e:#}").ends_with(": the system's text"), "{e:#}");
            assert!(e.downcast_ref::<Explained>().is_some(), "{e:#}");
            e.to_string()
        };

        let text = says(&on_disk(true), Unread::Held);
        assert!(
            text.contains(
                "'a' could not be flushed to disk after it was extracted, because another \
                 program has the file open. Nothing more was cut"
            ),
            "{text}"
        );
        assert!(
            text.contains("Run the same command again to extract it again"),
            "{text}"
        );
        assert!(text.contains("`hatchzip restore`"), "{text}");
        assert!(!text.contains("antivirus"), "{text}");
        let text = says(&on_disk(false), Unread::Held);
        assert!(!text.contains("restore"), "{text}");

        let text = says(&on_disk(true), Unread::Other);
        assert!(
            text.contains(
                "'a' could not be flushed to disk after it was extracted, so nothing more \
                 was cut"
            ),
            "{text}"
        );
        assert!(!text.contains("another program"), "{text}");

        let text = says(&on_disk(true), Unread::Blocked);
        assert!(
            text.contains("antivirus software stopped 'a' from being extracted"),
            "{text}"
        );

        let gone = on_disk(true).unflushed_as(Unread::Removed, io::Error::other("gone"));
        assert!(gone.to_string().contains("'a' disappeared"), "{gone}");
    }

    /// A write that a scanner refused says so and what to do, in front of
    /// the error it came with. Any other error, and one that already says
    /// it, passes as it is.
    #[test]
    fn a_write_a_scanner_refused_is_explained_once() {
        let refused = |io: &io::Error| io.kind() == io::ErrorKind::PermissionDenied;
        let failed = |kind| -> anyhow::Error {
            Err::<(), _>(io::Error::from(kind))
                .context("extracting 'game/a'")
                .unwrap_err()
        };

        let e = blocked_if(
            refused,
            failed(io::ErrorKind::PermissionDenied),
            "'game/a'",
            true,
        );
        let text = e.to_string();
        assert!(
            text.contains("antivirus software stopped 'game/a' from being extracted"),
            "{text}"
        );
        assert!(text.contains("nothing more was cut"), "{text}");
        assert!(text.contains("If you trust this archive"), "{text}");
        assert!(text.contains("`hatchzip restore`"), "{text}");
        assert!(format!("{e:#}").contains("extracting 'game/a'"), "{e:#}");

        let once = format!("{e:#}");
        let again = blocked_if(refused, e, "'game/a'", true);
        assert_eq!(format!("{again:#}"), once);

        let e = blocked_if(refused, failed(io::ErrorKind::NotFound), "'game/a'", true);
        assert_eq!(e.to_string(), "extracting 'game/a'");

        // A failed read back already says it, however deep it is wrapped.
        let at = Path::new("out").join("a");
        let file = OnDisk {
            name: Path::new("a"),
            at: &at,
            from: 0,
            len: 9,
            part: false,
            restorable: true,
        };
        let unread = file
            .report(
                platform::Unread::Blocked,
                io::ErrorKind::PermissionDenied.into(),
            )
            .context("extracting 'a'");
        let e = blocked_if(refused, unread, "'a'", true);
        assert_eq!(e.to_string(), "extracting 'a'");
    }

    /// A streamed file that was finished has its mode from the archive,
    /// which may not let its owner write. A run that stopped before the
    /// commit takes the file back all the same, under either name.
    #[cfg(unix)]
    #[test]
    fn a_part_file_without_owner_write_is_taken_back() {
        use std::os::unix::fs::PermissionsExt;
        let out = scratch("open-part-read-only");
        let (dest, part) = (out.join("a"), part_path(&out.join("a")));
        for at in [&part, &dest] {
            fs::write(at, b"hello, archive").unwrap();
            fs::set_permissions(at, fs::Permissions::from_mode(0o444)).unwrap();
            let stop = AtomicBool::new(false);
            let taken = Taken {
                owned: None,
                written: 5,
                resumed: true,
                head: Some(crc32fast::hash(b"hello")),
                size: 14,
                crc: None,
                shared: false,
                stop: &stop,
            };
            let mut file = open_part(&dest, &part, &taken).unwrap();
            file.write_all(b"!").unwrap();
            drop(file);
            assert!(!dest.exists());
            assert_eq!(fs::read(&part).unwrap(), b"hello!");
            fs::remove_file(&part).unwrap();
        }
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn owned_shared_finished_file_is_taken_back_without_crc() {
        let out = scratch("open-part-shared-owned");
        let (dest, part) = (out.join("a"), part_path(&out.join("a")));
        fs::write(&dest, b"hello, archive").unwrap();
        let owned = crate::ownership::Created::new(platform::path_identity(&dest).unwrap(), 14);
        let stop = AtomicBool::new(false);
        let taken = Taken {
            owned: Some(owned),
            written: 5,
            resumed: true,
            head: None,
            size: 14,
            crc: None,
            shared: true,
            stop: &stop,
        };
        let mut file = open_part(&dest, &part, &taken).unwrap();
        file.write_all(b"!").unwrap();
        drop(file);
        assert!(!dest.exists());
        assert_eq!(fs::read(&part).unwrap(), b"hello!");
        fs::remove_dir_all(&out).unwrap();
    }

    /// Committing one of two units that start at the same offset would
    /// truncate the other before it is extracted.
    #[test]
    fn units_sharing_a_start_are_refused() {
        let (dir, storage) = storage("shared-start");
        let shared = vec![unit(10, "a", 1), unit(30, "b", 1), unit(10, "c", 1)];
        let err = Job::build(storage.clone(), opened(shared, 40), 64)
            .err()
            .unwrap();
        assert!(err.to_string().contains("same offset"), "{err:#}");
        let apart = vec![unit(10, "a", 1), unit(30, "b", 1)];
        assert!(Job::build(storage, opened(apart, 40), 64).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A unit at or past the end of the file used to be dropped as if an
    /// earlier run had extracted it, and a tail past the end can't be saved.
    #[test]
    fn data_past_the_end_of_the_file_is_refused() {
        let (dir, storage) = storage("past-the-end");
        for (starts, tail_start) in [(vec![10, 64], 40), (vec![10, 70], 40), (vec![10], 65)] {
            let units = starts
                .iter()
                .map(|&s| unit(s, &format!("f{s}"), 1))
                .collect();
            let err = Job::build(storage.clone(), opened(units, tail_start), 64)
                .err()
                .unwrap();
            assert!(err.is::<archive::Damaged>(), "{starts:?}: {err:#}");
        }
        // Resumed with the end already truncated away, it is simply done.
        let job = Job::build(
            storage,
            opened(vec![unit(10, "a", 1), unit(50, "b", 1)], 60),
            40,
        );
        assert_eq!(job.unwrap().units.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A listing is planned by the same replay as the job it lists, so a
    /// caller that only read the index gets the numbers `check` prints. The
    /// hard link is listed at 0, as a tar header stores it, and the tar
    /// parser hands the job it at its target's size.
    #[test]
    fn a_listing_plans_like_the_job_it_lists() {
        use crate::listing::{Entry, EntryKind, ListedUnit, Listing};
        let (dir, storage) = storage("listing-plan");
        let mut link = unit(10, "l", 9000);
        link.items[0].kind = Kind::HardLink("c".into());
        let units = vec![
            unit(0, "a", 5000),
            link,
            unit(20, "b", 1),
            unit(30, "c", 9000),
        ];
        let listed = units
            .iter()
            .map(|u| ListedUnit {
                start: u.start,
                entries: u
                    .items
                    .iter()
                    .map(|i| {
                        let (size, kind) = match &i.kind {
                            Kind::HardLink(t) => {
                                (0, EntryKind::HardLink(t.to_string_lossy().into_owned()))
                            }
                            _ => (i.size, EntryKind::File),
                        };
                        Entry {
                            name: i.path.to_string_lossy().into_owned(),
                            size,
                            kind,
                        }
                    })
                    .collect(),
            })
            .collect();
        let listing = Listing::new(64, 40, listed).unwrap();
        let job = Job::build(storage, opened(units, 40), 64).unwrap();
        for reclaims in [false, true] {
            assert_eq!(
                job.space_needed(true, reclaims, 4096),
                listing.space_needed(reclaims, 4096),
                "reclaims: {reclaims}"
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Sizes come from the archive's headers. Summed or rounded up to whole
    /// blocks in 64 bits they could wrap, and the space check would count
    /// next to nothing.
    #[test]
    fn sizes_too_large_to_add_up_are_refused() {
        let (dir, storage) = storage("huge-sizes");
        let half = 1u64 << 63;
        for sizes in [vec![half, half], vec![u64::MAX - 10], vec![(1 << 62) + 1]] {
            let units = sizes
                .iter()
                .enumerate()
                .map(|(i, &s)| unit(10 + i as u64, &format!("f{i}"), s))
                .collect();
            let err = Job::build(storage.clone(), opened(units, 40), 64)
                .err()
                .unwrap();
            assert!(err.is::<archive::Damaged>(), "{sizes:?}: {err:#}");
        }
        assert_eq!(on_disk(&unit(0, "f", u64::MAX - 10), 4096.into()), u64::MAX);
        let mut two = unit(0, "f", half);
        two.items.extend(unit(0, "g", half).items);
        assert_eq!(two.size(), u64::MAX);
        assert_eq!(on_disk(&two, 4096.into()), u64::MAX);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A gzip resume point, with its whole window and every number at its
    /// largest, fits in the room the journal's bound gives a point beside
    /// the path of the file it lies in.
    #[test]
    fn a_gzip_point_fits_in_its_bound() {
        use crate::archive::targz::{CodecKind, StreamPoint, TarAt};
        let path = PathBuf::from("d/".repeat(100) + "f\"\\");
        let point = Resume {
            unit: u64::MAX,
            written: u64::MAX,
            bit: u64::MAX,
            crc: u32::MAX,
            stream: Some(Box::new(StreamPoint {
                kind: CodecKind::Gzip,
                member_start: true,
                member_crc: u32::MAX,
                member_len: u64::MAX,
                window: vec![0xab; 32 * 1024],
                block: u64::MAX,
                level: Some(9),
                combined_crc: Some(u32::MAX),
                tar_pos: u64::MAX,
                at: TarAt::File {
                    path: path.clone(),
                    size: u64::MAX,
                    mode: Some(u32::MAX),
                    mtime: Some(i64::MIN),
                    mtime_nanos: 999_999_999,
                    data_start: u64::MAX,
                },
                // Only an xz point is inside a block, and it holds no
                // window: a gzip point's 32 KiB is the largest a point gets.
                inside: None,
                rar: None,
            })),
        };
        let written = serde_json::to_vec(&Some(point)).unwrap().len() as u64;
        assert!(written <= POINT_BOUND + json_len(&path), "{written}");
    }

    /// A folder's record in the list a fresh run saves, with every number
    /// at its longest and the comma after it, fits in what the side files
    /// count for it.
    #[test]
    fn a_folder_record_fits_in_its_bound() {
        let path = PathBuf::from("d/".repeat(50) + "e\"");
        let folder = crate::folders::Folder {
            path: path.clone(),
            mode: Some(u32::MAX),
            mtime: Some((i64::MIN, u32::MAX)),
        };
        let written = serde_json::to_vec(&folder).unwrap().len() as u64 + 1;
        assert!(written <= json_len(&path) + 80, "{written}");
    }

    /// The journal's bound counts the output folder's entries a run that
    /// replaces files sets aside, and the highest new folder of each
    /// branch it makes, by their names as JSON writes them.
    #[test]
    fn the_journal_bound_counts_what_the_output_holds() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let units = vec![unit(0, "a/b/f.txt", 1), unit(10, "g.txt", 1)];
        let fresh = journal_bound_in(&units, &out, 0);
        fs::create_dir_all(out.join("a")).unwrap();
        fs::write(out.join("g.txt"), b"there").unwrap();
        let there = journal_bound_in(&units, &out, 0);
        // `g.txt` is listed to be set aside, and `a/b` is made inside `a`.
        let listed =
            2 * json_len(Path::new("g.txt")) + SKIP_OUTPUT_BOUND + json_len(Path::new("a/b")) + 8;
        assert_eq!(there, fresh - 16 + listed);
    }
}

#[cfg(test)]
mod space_errors {
    use super::{is_disk_full, no_room, out_of_space};
    use anyhow::Context;
    use std::io;

    #[test]
    fn a_full_disk_is_found_as_a_stop_for_space() {
        let e: anyhow::Error = Err::<(), _>(io::Error::from(io::ErrorKind::StorageFull))
            .context("extracting 'a'")
            .unwrap_err();
        assert_eq!(no_room(&out_of_space(e, "'a'")), Some(None));
        assert_eq!(no_room(&anyhow::anyhow!("something else")), None);
    }

    #[test]
    fn disk_full_errors_become_the_resume_stop() {
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            let e: anyhow::Error = Err::<(), _>(io::Error::from(kind))
                .context("extracting 'game/a'")
                .unwrap_err();
            assert!(is_disk_full(&e), "{kind:?} not recognized as full");
            let e = out_of_space(e, "'game/a'");
            let msg = e.to_string();
            assert!(msg.contains("not enough disk space to continue"), "{msg}");
            assert!(msg.contains("Progress is saved"), "{msg}");
            // The original error stays in the chain, so the OS text shows.
            let full = format!("{e:#}");
            assert!(full.contains("extracting 'game/a'"), "{full}");
        }
    }

    #[test]
    fn other_write_errors_pass_through() {
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::AlreadyExists,
        ] {
            let e: anyhow::Error = Err::<(), _>(io::Error::from(kind))
                .context("extracting 'game/a'")
                .unwrap_err();
            assert!(!is_disk_full(&e), "{kind:?} taken for a full disk");
            let msg = out_of_space(e, "'game/a'").to_string();
            assert!(msg.contains("extracting 'game/a'"), "{msg}");
            assert!(!msg.contains("Progress is saved"), "{msg}");
        }
    }
}

#[cfg(test)]
mod run_tests {
    use super::*;

    fn run(job: Job, journal: Journal, path: &Path) -> Run<'static> {
        static STOP: AtomicBool = AtomicBool::new(false);
        Run {
            job,
            journal,
            paths: Paths::for_archive(path),
            stop: &STOP,
            progress: Progress {
                on_bytes: Box::new(|_| {}),
                on_commit: Box::new(|_| {}),
            },
            keep_free: 0,
        }
    }

    fn tar_with(name: &str, data: &[u8]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, name, data).unwrap();
        b.into_inner().unwrap()
    }

    fn extracted_batch(dir: &Path, keep: bool) -> Result<(Run<'static>, Extracted)> {
        let path = dir.join("a.tar");
        fs::write(&path, tar_with("a.bin", b"data"))?;
        let out = dir.join("out");
        let job = Job::open(&path, !keep, None, Arc::new(Reads::default()))?;
        let journal =
            crate::session::begin(&job, &Paths::for_archive(&path), out.clone(), keep, None)?;
        let run = run(job, journal, &path);
        fs::create_dir_all(&out)?;
        let batch = run.extract_batch(&run.job.units, &out)?.unwrap();
        Ok((run, batch))
    }

    // Check the monitor directly because rollback can fall between CLI samples.
    #[cfg(debug_assertions)]
    #[test]
    fn dropping_a_batch_reports_rollback_after_a_failed_save() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut run, batch) = extracted_batch(dir.path(), false)?;
        let out = dir.path().join("out");
        let end = run.job.units.len();
        fsutil::fail_next_replace_for_test(true);
        let err = run.commit(0, end, batch, false, &out).unwrap_err();
        assert!(journal_full(&err), "{err:#}");
        assert_eq!(run.job.activity.current(), Activity::SavingProgress);
        assert!(run.drop_batch(0, end, &out));
        assert_eq!(run.job.activity.current(), Activity::RollingBack);
        assert!(!out.join("a.bin").exists());
        Ok(())
    }

    #[test]
    fn a_kept_archive_reports_file_checks_when_a_file_is_short() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut run, batch) = extracted_batch(dir.path(), true)?;
        let out = dir.path().join("out");
        fs::write(out.join("a.bin"), b"x")?;
        assert!(
            run.commit(0, run.job.units.len(), batch, false, &out)
                .is_err()
        );
        assert_eq!(run.job.activity.current(), Activity::CheckingFiles);
        Ok(())
    }

    #[test]
    fn check_gaps_refuses_when_read_count_rises() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar");
        fs::write(&path, tar_with("a.bin", b"data")).unwrap();
        let mut job = Job::open(&path, false, None, Arc::new(Reads::default())).unwrap();
        job.mark_gaps();
        assert!(job.check_gaps().is_ok());
        job.storage.reads().gaps.fetch_add(1, Ordering::Relaxed);
        let err = job.check_gaps().unwrap_err();
        assert!(
            err.to_string()
                .contains("part of the archive could not be read"),
            "{err}"
        );
    }

    #[test]
    fn split_tar_missing_volume_stops_before_cutting_then_resumes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8 + 1).collect();
        let tar_bytes = tar_with("big.bin", &data);
        let (p1, p2, hidden) = (
            dir.path().join("t.tar.001"),
            dir.path().join("t.tar.002"),
            dir.path().join("hidden.002"),
        );
        let first = &tar_bytes[..tar_bytes.len() / 2];
        fs::write(&p1, first)?;
        fs::write(&p2, &tar_bytes[first.len()..])?;

        let out = dir.path().join("out");
        let paths = Paths::for_archive(&p1);
        let job = Job::open(&p1, true, None, Arc::new(Reads::default()))?;
        let journal = crate::session::begin(&job, &paths, out.clone(), false, None)?;
        fs::rename(&p2, &hidden)?;

        let err = run(job, journal, &p1)
            .execute()
            .err()
            .expect("missing second volume must fail before committing");
        assert!(
            err.to_string()
                .contains("part of the archive could not be read"),
            "{err:#}"
        );
        let (saved, tail) = Journal::load(&paths)?;
        assert!(!saved.done);
        assert_eq!(saved.committed_len, tar_bytes.len() as u64);
        assert_eq!(fs::read(&p1)?, first);

        fs::rename(&hidden, &p2)?;
        let job = Job::resume(&saved, tail, true, None, Arc::new(Reads::default()))?;
        assert!(matches!(
            run(job, saved, &p1).execute()?,
            Outcome::Finished(_)
        ));
        assert_eq!(fs::read(out.join("big.bin"))?, data);
        Ok(())
    }
}

#[cfg(test)]
mod compare_tests {
    use super::*;

    fn gz_tar_with_tail() -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut b = tar::Builder::new(&mut encoder);
            let mut h = tar::Header::new_gnu();
            h.set_size(5);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, "first.txt", &b"hello"[..]).unwrap();

            // Pseudo-random tail that stays large even after gzip compression.
            let mut state = 0x1234_5678_9abc_def0u64;
            let tail: Vec<u8> = (0..3 * 1024 * 1024)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let mut th = tar::Header::new_gnu();
            th.set_size(tail.len() as u64);
            th.set_mode(0o644);
            th.set_cksum();
            b.append_data(&mut th, "tail.bin", tail.as_slice()).unwrap();
            b.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    #[test]
    fn compare_stops_after_requested_stream_entries_and_honors_cancel() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("stream.tar.gz");
        let bytes = gz_tar_with_tail();
        fs::write(&archive, &bytes)?;
        let out = dir.path().join("out");
        fs::create_dir_all(&out)?;
        fs::write(out.join("first.txt"), b"hello")?;

        let reads = Arc::new(Reads::default());
        let job = Job::open(&archive, false, None, reads.clone())?;
        let before = reads.done.load(Ordering::Relaxed);
        let rels = HashSet::from([PathBuf::from("first.txt")]);
        let stop = AtomicBool::new(false);
        let (same, unchecked) = job.compare_partial(&out, &rels, true, Some(&stop))?;
        assert!(same.contains_key(Path::new("first.txt")));
        assert!(unchecked.is_empty());
        let read_during_compare = reads.done.load(Ordering::Relaxed) - before;
        assert!(
            read_during_compare < bytes.len() as u64 / 2,
            "compare read {read_during_compare} of {} bytes instead of stopping early",
            bytes.len()
        );

        stop.store(true, Ordering::Relaxed);
        let err = job
            .compare_partial(&out, &rels, true, Some(&stop))
            .unwrap_err();
        assert!(is_interrupt(&err), "{err:#}");
        Ok(())
    }

    #[test]
    fn compare_stops_early_and_keeps_earlier_results_in_solid_7z() -> Result<()> {
        use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("solid.7z");
        let mut state = 0xfeed_face_cafe_beefu64;
        let tail: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        {
            let mut w = ArchiveWriter::create(&archive)?;
            w.push_archive_entries(
                vec![
                    ArchiveEntry::new_file("first.txt"),
                    ArchiveEntry::new_file("mid.txt"),
                    ArchiveEntry::new_file("tail.bin"),
                ],
                vec![
                    SourceReader::new(std::io::Cursor::new(&b"hello"[..])),
                    SourceReader::new(std::io::Cursor::new(&b"original"[..])),
                    SourceReader::new(std::io::Cursor::new(tail.as_slice())),
                ],
            )?;
            w.finish()?;
        }
        let bytes = fs::read(&archive)?;
        let out = dir.path().join("out");
        fs::create_dir_all(&out)?;
        fs::write(out.join("first.txt"), b"hello")?;
        fs::write(out.join("mid.txt"), b"edited")?;
        fs::write(out.join("tail.bin"), &tail)?;

        let reads = Arc::new(Reads::default());
        let job = Job::open(&archive, false, None, reads.clone())?;
        let before = reads.done.load(Ordering::Relaxed);
        let only_first = HashSet::from([PathBuf::from("first.txt")]);
        let (same, unchecked) = job.compare_partial(&out, &only_first, true, None)?;
        assert!(same.contains_key(Path::new("first.txt")));
        assert!(unchecked.is_empty());
        let read_during_compare = reads.done.load(Ordering::Relaxed) - before;
        assert!(
            read_during_compare < bytes.len() as u64 / 2,
            "solid 7z compare read {read_during_compare} of {} bytes instead of stopping early",
            bytes.len()
        );

        // Corrupt the tail of the solid block so first.txt and mid.txt decode,
        // while tail.bin fails. first.txt must stay in `same`, edited mid.txt
        // must be neither `same` nor `unchecked`, and only tail.bin is unchecked.
        let damaged = dir.path().join("damaged.7z");
        let mut corrupt = bytes.clone();
        let mid_off = corrupt.len() / 2;
        corrupt[mid_off] ^= 0xff;
        fs::write(&damaged, &corrupt)?;
        let job = Job::open(&damaged, false, None, Arc::new(Reads::default()))?;
        let all = HashSet::from([
            PathBuf::from("first.txt"),
            PathBuf::from("mid.txt"),
            PathBuf::from("tail.bin"),
        ]);
        let (same, unchecked) = job.compare_partial(&out, &all, true, None)?;
        assert!(same.contains_key(Path::new("first.txt")));
        assert!(!same.contains_key(Path::new("mid.txt")));
        assert!(!unchecked.contains(&PathBuf::from("mid.txt")));
        assert_eq!(unchecked, vec![PathBuf::from("tail.bin")]);
        Ok(())
    }
}

#[cfg(test)]
mod link_tests {
    use super::{holds_start_of, same_content};

    /// A hard link's copy fallback (FAT32, exFAT) makes a file whose bytes
    /// are the target's but whose index is its own: equal bytes count as
    /// the run's own, so a retry re-makes it instead of refusing.
    #[test]
    fn a_copy_of_the_target_counts_as_the_runs_own() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"same bytes").unwrap();
        std::fs::write(&b, b"same bytes").unwrap();
        assert!(same_content(&a, &b));
        std::fs::write(&b, b"other").unwrap();
        assert!(!same_content(&a, &b));
        std::fs::write(&b, b"same bytez").unwrap();
        assert!(!same_content(&a, &b));
    }

    /// What a copy that stopped partway left is the start of its target,
    /// down to nothing at all; one byte off, or one too many, is not.
    #[test]
    fn an_unfinished_copy_holds_the_start_of_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let (part, target) = (dir.path().join("part"), dir.path().join("target"));
        let data: Vec<u8> = (0..150_000u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&target, &data).unwrap();
        for n in [0, 1, 65_536, 100_000, data.len()] {
            std::fs::write(&part, &data[..n]).unwrap();
            assert!(holds_start_of(&part, &target, false), "{n} bytes");
            assert_eq!(holds_start_of(&part, &target, true), n == data.len());
        }
        let mut off = data[..100_000].to_vec();
        off[99_999] ^= 1;
        std::fs::write(&part, &off).unwrap();
        assert!(!holds_start_of(&part, &target, false));
        let mut longer = data.clone();
        longer.push(0);
        std::fs::write(&part, &longer).unwrap();
        assert!(!holds_start_of(&part, &target, false));
    }
}

#[cfg(test)]
mod working_path_tests {
    use super::*;

    /// Windows counts these names in UTF-16 units, 100 and 200, and older
    /// releases wrote their parts as `<name>.hatchzip-part`; a resume after
    /// an upgrade must look there. Unix counts 300 and 400 bytes and refuses
    /// them, so there they never had a part.
    #[test]
    fn names_an_older_release_took_keep_the_long_form() {
        let dir = Path::new("out");
        for n in ["\u{65e5}".repeat(100), "\u{e9}".repeat(200)] {
            let dest = dir.join(&n);
            let part = part_path(&dest);
            let units = platform::name_len(std::ffi::OsStr::new(&n));
            let long = units + PART_SUFFIX.len() <= 255;
            assert_eq!(part == dir.join(format!("{n}{PART_SUFFIX}")), long, "{n}");
            assert!(platform::name_len(part.file_name().unwrap()) <= 255, "{n}");
        }
    }

    fn name(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn names_with_room_get_the_suffix_and_longer_ones_a_short_name() {
        let dir = Path::new("out/game");
        let fits = dir.join("e".repeat(241));
        assert_eq!(
            name(&part_path(&fits)),
            format!("{}{PART_SUFFIX}", "e".repeat(241))
        );

        let a = dir.join("e".repeat(255));
        let b = dir.join(format!("{}x", "e".repeat(254)));
        let (pa, pb) = (part_path(&a), part_path(&b));
        assert_eq!(pa, part_path(&a), "the same every time");
        assert_ne!(pa, pb);
        for p in [&pa, &pb] {
            assert_eq!(p.parent(), Some(dir));
            assert!(name(p).len() <= 255, "{}", name(p));
            assert!(
                name(p).ends_with(".hatchzip-part.hatchzip-part"),
                "{}",
                name(p)
            );
            assert!(writing_suffix(Path::new(&name(p))).is_some());
        }

        // Cut on a character boundary, and the same for the pipe's and a
        // damaged entry's names.
        let wide = dir.join("\u{e9}".repeat(250));
        for (p, suffix) in [
            (part_path(&wide), PART_SUFFIX),
            (working_path(&wide, PIPE_PART_SUFFIX), PIPE_PART_SUFFIX),
            (damaged_path(&wide), DAMAGED_SUFFIX),
        ] {
            assert!(
                platform::name_len(p.file_name().unwrap()) <= 255,
                "{}",
                name(&p)
            );
            assert!(
                name(&p).ends_with(&format!("{suffix}{suffix}")),
                "{}",
                name(&p)
            );
        }
    }

    #[test]
    fn renamed_symlinks_lists_only_links_whose_resolution_changed() {
        let mut journal: Journal = serde_json::from_str(
            r#"{
                "version": 20,
                "format": "tar",
                "parts": [["a.tar", 512]],
                "tail_start": 512,
                "tail_crc": 0,
                "output": "out",
                "total_size": 0,
                "committed_len": 0,
                "links": [],
                "renamed": [
                    ["s ", "s_"],
                    ["d ", "d_"],
                    ["d /f ", "f_"],
                    ["a/d ", "d_"]
                ],
                "rename_trailing": true
            }"#,
        )
        .unwrap();
        let sym = |path: &str, target: &str| Link {
            path: PathBuf::from(path),
            target: PathBuf::from(target),
            kind: LinkKind::Symbolic,
            target_hash: None,
            copy_mode: None,
            copy_mtime: None,
        };
        journal.links = vec![
            // Renamed folder in target -> reported.
            sym("s_", "d /plain"),
            // Relative `..` crossing into renamed folder -> reported.
            sym("a/b/rel", "../d /x"),
            // Sibling inside renamed folder pointing to unrenamed file -> NOT reported.
            sym("d_/keep", "plain"),
            // Sibling inside renamed folder pointing to renamed file -> reported.
            sym("d_/broken", "f "),
            // Absolute or escaping targets -> NOT reported.
            sym("abs", "/d /plain"),
            sym("escape", "../../d /plain"),
            // Hard link -> never reported here.
            Link {
                path: PathBuf::from("hard"),
                target: PathBuf::from("d_/plain"),
                kind: LinkKind::Hard,
                target_hash: None,
                copy_mode: None,
                copy_mtime: None,
            },
        ];
        let got = renamed_symlinks(&journal);
        assert_eq!(
            got,
            vec![
                RenamedSymlink {
                    path: PathBuf::from("a/b/rel"),
                    target: PathBuf::from("../d /x"),
                },
                RenamedSymlink {
                    path: PathBuf::from("d_/broken"),
                    target: PathBuf::from("f "),
                },
                RenamedSymlink {
                    path: PathBuf::from("s_"),
                    target: PathBuf::from("d /plain"),
                },
            ]
        );
    }

    #[test]
    fn save_point_only_rolls_back_resume_when_journal_was_not_replaced() {
        let point = Resume {
            unit: 0,
            written: 64,
            bit: 512,
            crc: 1,
            stream: None,
        };

        let mut resume = None;
        let prev = resume.replace(point.clone());
        let not_replaced = anyhow::Error::new(fsutil::NotReplaced(PathBuf::from("journal")));
        restore_resume_if_not_replaced(&mut resume, prev, &not_replaced);
        assert_eq!(resume, None);

        let mut resume = None;
        let prev = resume.replace(point.clone());
        let after_replace = anyhow!("folder flush failed after rename");
        restore_resume_if_not_replaced(&mut resume, prev, &after_replace);
        assert_eq!(resume, Some(point));
    }
}
