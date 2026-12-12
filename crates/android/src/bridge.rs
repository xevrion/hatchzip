//! What the app's `Engine` interface asks of the core, without JNI: the JNI
//! functions in `jni_api.rs` only turn strings and numbers into these calls
//! and the answers into JSON, so everything here runs in host tests.
//!
//! An archive arrives as a descriptor of a picked document, which has no
//! path. Its progress files live in the app's state folder, one folder per
//! document URI, next to a record of the URI, its name and the output
//! folder, so a run can be listed and reopened after the app is killed.

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use hatchzip_core::archive::Kind;
use hatchzip_core::archive::storage::Reads;
use hatchzip_core::engine::{self, Job, Outcome, Progress as EngineProgress, Run};
use hatchzip_core::journal::{Journal, Paths};
use hatchzip_core::session::{self, Output, State};
use serde::{Deserialize, Serialize};

/// Whether a run on primary storage extracts in place. The bridge vouches
/// for such a document's file numbers (`Storage::vouch_file_numbers`) and
/// restores it through the core, but in place stays off until the held
/// identity check also covers a small committed length, where a re-download
/// could reuse the file's number. Until then every run keeps the archive.
const IN_PLACE: bool = false;

/// The folder under the state folder that holds one folder per run.
const RUNS: &str = "runs";
const RECORD: &str = "record.json";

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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BridgeError {
    pub kind: ErrorKind,
    pub message: String,
}

impl BridgeError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The core refuses with an error that says what to do and that nothing
    /// was modified; anything the system failed at carries an I/O error.
    fn from_core(e: &anyhow::Error) -> Self {
        let io = e
            .chain()
            .any(|c| c.downcast_ref::<std::io::Error>().is_some());
        let kind = if io {
            ErrorKind::Io
        } else {
            ErrorKind::Refused
        };
        Self::new(kind, format!("{e:#}"))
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
    pub free: u64,
    pub solid_block_bound: bool,
    pub archive_kept_whole: bool,
    pub refused_names: Vec<String>,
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
    /// The run finished in place: the archive is empty, and the app deletes
    /// the document before it calls [`Bridge::finish`].
    pub archive_emptied: bool,
    pub error: Option<BridgeError>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unfinished {
    pub run: String,
    pub display_name: String,
    pub document_uri: String,
    pub output_dir: PathBuf,
    /// Archive bytes: how far the journal says the run got, of the
    /// archive's original length.
    pub bytes_done: u64,
    pub bytes_total: u64,
}

/// What a run's folder says about it, written before the journal so a run
/// with a journal always has one.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    uri: String,
    name: String,
    output: PathBuf,
    keep: bool,
}

struct Archive {
    file: File,
    uri: String,
    name: String,
    /// The app says the document is on the phone's own shared storage
    /// (`StorageVolume.isPrimary`), which keeps a file's number for as long
    /// as the file lives. Only there is an archive extracted in place: an
    /// SD card behind the same FUSE can be FAT, which renumbers files.
    primary: bool,
}

impl Archive {
    /// Whether a new run of this archive extracts in place, when the bridge
    /// allows it at all ([`Bridge::in_place`]).
    fn in_place(&self, allowed: bool, job: &Job) -> bool {
        allowed && self.primary && job.in_place_refusal().is_none()
    }

    /// Tells the core what only the app knows about where the document is.
    fn vouch(&self, job: &Job) {
        if self.primary {
            job.storage.vouch_file_numbers();
        }
    }
}

/// A run's numbers, shared with its thread.
struct Slot {
    stop: AtomicBool,
    done: AtomicU64,
    total: AtomicU64,
    archive_len: AtomicU64,
    original_len: u64,
    keep: bool,
    /// Each unit's size and file count, in the order they are extracted.
    units: Vec<(u64, u64)>,
    end: Mutex<(RunState, Option<BridgeError>)>,
}

impl Slot {
    /// A run that is already over: one finished after its last commit.
    fn finished(journal: &Journal) -> Self {
        Slot {
            stop: AtomicBool::new(false),
            done: AtomicU64::new(journal.total_size),
            total: AtomicU64::new(journal.total_size),
            archive_len: AtomicU64::new(0),
            original_len: journal.parts.first().map_or(0, |p| p.1),
            keep: journal.keep,
            units: Vec::new(),
            end: Mutex::new((RunState::Finished, None)),
        }
    }

    fn state(&self) -> RunState {
        lock(&self.end).0
    }

    fn snapshot(&self) -> Snapshot {
        let (state, error) = lock(&self.end).clone();
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        let files_total = self.units.iter().map(|u| u.1).sum();
        // Units are written whole before the next starts, so the files of
        // every unit the byte count has passed are out.
        let mut left = done;
        let mut files_done = 0;
        for &(size, files) in &self.units {
            if left < size {
                break;
            }
            left -= size;
            files_done += files;
        }
        let freed = if self.keep {
            0
        } else {
            self.original_len
                .saturating_sub(self.archive_len.load(Ordering::Relaxed))
        };
        Snapshot {
            state,
            bytes_done: done.min(total),
            bytes_total: total,
            files_done: if state == RunState::Finished {
                files_total
            } else {
                files_done
            },
            files_total,
            bytes_freed: freed,
            archive_emptied: state == RunState::Finished && !self.keep,
            error,
        }
    }
}

/// Shared by every JNI call. The maps are locked only to look up or change
/// an entry, never across a file operation, so [`Bridge::progress`] and
/// [`Bridge::cancel`] never wait for an open, a plan or a journal flush.
pub struct Bridge {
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
            state_dir,
            archives: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            next: AtomicI64::new(1),
            in_place: IN_PLACE,
            changing: Mutex::new(()),
        }
    }

    /// Takes `file`, opened read and write on a picked document. Anything
    /// but a regular file (a pipe from a provider that streams) can't be
    /// extracted in place and is refused, and dropped, here, as is a
    /// descriptor opened read only or for appending. `primary`: the document
    /// is on the phone's own shared storage (see [`Archive::primary`]).
    pub fn open(&self, file: File, uri: &str, name: &str, primary: bool) -> BridgeResult<Opened> {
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
        if flags & libc::O_ACCMODE != libc::O_RDWR || flags & libc::O_APPEND != 0 {
            return Err(BridgeError::new(
                ErrorKind::NotInPlace,
                "this app may not change that file. Copy the archive to this phone first",
            ));
        }
        let handle = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.archives).insert(
            handle,
            Arc::new(Archive {
                file,
                uri: uri.to_string(),
                name: name.to_string(),
                primary,
            }),
        );
        Ok(Opened {
            handle,
            size: meta.len(),
        })
    }

    /// Closes the descriptor, once no call that is using it still is.
    pub fn release(&self, handle: i64) {
        lock(&self.archives).remove(&handle);
    }

    /// The space plan for extracting into `output_dir`, the folder the app
    /// chose, or the one a recorded run of the same document began in.
    pub fn plan(&self, handle: i64, output_dir: &Path) -> BridgeResult<Plan> {
        let archive = self.archive(handle)?;
        let key = run_key(&archive.uri);
        let paths = self.paths(&key, &archive.name);
        let output = self.output_for(&key, output_dir);
        // Only looking: no lock, and nothing is written.
        let reads = Arc::new(Reads::default());
        let state = core(session::open_held(
            &archive.file,
            Path::new(&archive.name),
            &paths,
            Output::Named(output.clone()),
            None,
            false,
            None,
            &reads,
        ))?;
        let (job, out, resuming, keep) = match state {
            State::Fresh(job, out) => {
                // A read-only open skips the checks of the folder; the app
                // can't see every file other apps made there, so the folder
                // is checked here as start will check it.
                let out = core(session::retarget(&job, &out))?;
                let keep = !archive.in_place(self.in_place, &job);
                (job, out, false, keep)
            }
            State::Resume(job, journal) => (job, journal.output.clone(), true, journal.keep),
            // Every entry is out; starting it only finishes the cleanup.
            State::Orphan(journal) => {
                let free = session::free_space(&journal.output).unwrap_or(0);
                return Ok(Plan {
                    output_dir: journal.output,
                    needed: 0,
                    free,
                    solid_block_bound: false,
                    archive_kept_whole: false,
                    refused_names: Vec::new(),
                });
            }
        };
        let plan = core(session::plan(&job, &out, resuming, 0, keep))?;
        Ok(Plan {
            output_dir: out,
            needed: plan.needed,
            free: plan.free,
            solid_block_bound: plan.solid_block_bound,
            archive_kept_whole: plan.archive_kept_whole,
            refused_names: Vec::new(),
        })
    }

    /// Begins a run, or goes on with one the journal records, on a thread of
    /// its own. Returns the run's id, which is the same for every run of
    /// the same document.
    pub fn start(&self, handle: i64, output_dir: &Path) -> BridgeResult<String> {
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
        let paths = self.paths(&key, &archive.name);
        // A writable open checks the folder as session::retarget does.
        let output = self.output_for(&key, output_dir);
        let reads = Arc::new(Reads::default());
        let state = core(session::open_held(
            &archive.file,
            Path::new(&archive.name),
            &paths,
            Output::Named(output.clone()),
            None,
            true,
            None,
            &reads,
        ))?;
        let (job, journal) = match state {
            State::Fresh(job, out) => {
                archive.vouch(&job);
                let keep = !archive.in_place(self.in_place, &job);
                fits(core(session::plan(&job, &out, false, 0, keep))?)?;
                let record = Record {
                    uri: archive.uri.clone(),
                    name: archive.name.clone(),
                    output: out.clone(),
                    keep,
                };
                self.write_record(&key, &record)
                    .map_err(|e| BridgeError::from_core(&e))?;
                let journal = match session::begin(&job, &paths, out, keep, None) {
                    Ok(j) => j,
                    Err(e) => {
                        // Nothing began, so nothing is left to list.
                        let _ = fs::remove_dir_all(self.run_dir(&key));
                        return Err(BridgeError::from_core(&e));
                    }
                };
                (job, journal)
            }
            State::Resume(job, journal) => {
                archive.vouch(&job);
                fits(core(session::plan(
                    &job,
                    &journal.output,
                    true,
                    0,
                    journal.keep,
                ))?)?;
                core(session::clear_uncommitted(&job, &journal.output))?;
                (job, journal)
            }
            // The run got past its last commit before it was stopped: the
            // archive is as good as emptied, and nothing of it is cut any
            // more. Only the cleanup is left, then the app deletes it.
            State::Orphan(mut journal) => {
                core(engine::finish_orphaned(&mut journal, &paths))?;
                let slot = Arc::new(Slot::finished(&journal));
                lock(&self.runs).insert(key.clone(), slot);
                return Ok(key);
            }
        };
        let slot = Arc::new(slot_for(&job, &journal));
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
    /// its progress files.
    pub fn finish(&self, run: &str) -> BridgeResult<()> {
        let _changing = lock(&self.changing);
        let Some(slot) = self.slot(run) else {
            return Err(BridgeError::new(
                ErrorKind::Internal,
                format!("no run {run} is going"),
            ));
        };
        if slot.state() != RunState::Finished {
            return Err(BridgeError::new(
                ErrorKind::Internal,
                "the run has not finished",
            ));
        }
        lock(&self.runs).remove(run);
        remove_dir(&self.run_dir(run))
    }

    /// Runs whose folder holds a journal, which the app offers to continue
    /// or restore.
    pub fn list_runs(&self) -> Vec<Unfinished> {
        let Ok(entries) = fs::read_dir(self.state_dir.join(RUNS)) else {
            return Vec::new();
        };
        let mut runs: Vec<Unfinished> = entries
            .flatten()
            .filter_map(|e| {
                let key = e.file_name().to_str()?.to_string();
                if self
                    .slot(&key)
                    .is_some_and(|s| s.state() == RunState::Finished)
                {
                    return None;
                }
                let record = self.read_record(&key).ok()?;
                let paths = self.paths(&key, &record.name);
                let (journal, _) = Journal::load(&paths).ok()?;
                let total = journal.parts.first().map_or(0, |p| p.1);
                Some(Unfinished {
                    run: key,
                    display_name: record.name,
                    document_uri: record.uri,
                    output_dir: journal.output,
                    bytes_done: total.saturating_sub(journal.committed_len),
                    bytes_total: total,
                })
            })
            .collect();
        runs.sort_by(|a, b| a.display_name.cmp(&b.display_name));
        runs
    }

    /// Gives up on a run and turns its archive back into a normal one with
    /// what is left in it. That needs the archive open ([`Bridge::open`]):
    /// the core checks it is the file the run began on, clears what a batch
    /// half wrote, and rebuilds it. A run that kept its archive can also be
    /// given up without it, when its document is gone; the files it wrote
    /// stay in the output folder either way.
    pub fn restore(&self, run: &str) -> BridgeResult<()> {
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
        let record = self.read_record(run).map_err(|_| {
            BridgeError::new(ErrorKind::Internal, format!("no run {run} is recorded"))
        })?;
        let paths = self.paths(run, &record.name);
        let open = lock(&self.archives)
            .values()
            .find(|a| a.uri == record.uri)
            .cloned();
        match open {
            Some(archive) => match hatchzip_core::restore::restore_held(
                &archive.file,
                Path::new(&record.name),
                &paths,
            ) {
                Ok(_) => {}
                // Refused, not failed: the document at that URI is no longer
                // the file the run began on (replaced or edited), and nothing
                // will hand that file over again. A run that kept its archive
                // never touched it, so dropping the progress loses nothing,
                // where refusing would leave the run listed, holding its
                // grant, for good.
                Err(e) if record.keep && BridgeError::from_core(&e).kind == ErrorKind::Refused => {
                    core(session::discard_held(&paths))?;
                }
                Err(e) => return Err(BridgeError::from_core(&e)),
            },
            None if record.keep => {
                core(session::discard_held(&paths))?;
            }
            None => {
                return Err(BridgeError::new(
                    ErrorKind::Internal,
                    "open the archive before restoring it",
                ));
            }
        }
        lock(&self.runs).remove(run);
        remove_dir(&self.run_dir(run))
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

    /// The folder a recorded run writes to, which it keeps, or `chosen`.
    fn output_for(&self, key: &str, chosen: &Path) -> PathBuf {
        match self.read_record(key) {
            Ok(record) => record.output,
            Err(_) => chosen.to_path_buf(),
        }
    }

    fn read_record(&self, key: &str) -> Result<Record> {
        let path = self.run_dir(key).join(RECORD);
        let text = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))
    }

    fn write_record(&self, key: &str, record: &Record) -> Result<()> {
        let dir = self.run_dir(key);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(RECORD);
        let tmp = dir.join("record.json.new");
        let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        serde_json::to_writer(&mut f, record)?;
        f.sync_all()
            .with_context(|| format!("flushing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("saving {}", path.display()))?;
        Ok(())
    }
}

/// A poisoned lock only means a thread panicked while holding it; the maps
/// it guards are never left half changed.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn fits(plan: session::SpacePlan) -> BridgeResult<()> {
    if plan.fits {
        return Ok(());
    }
    Err(BridgeError::new(
        ErrorKind::NotEnoughSpace,
        format!(
            "the extraction needs {} bytes free and {} are. Nothing was modified",
            plan.needed, plan.free
        ),
    ))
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

fn slot_for(job: &Job, journal: &Journal) -> Slot {
    // Units are extracted from the last to the first.
    let units = job
        .units
        .iter()
        .rev()
        .map(|u| {
            let files = u.items.iter().filter(|i| i.kind == Kind::File).count();
            (u.size(), files as u64)
        })
        .collect();
    Slot {
        stop: AtomicBool::new(false),
        done: AtomicU64::new(journal.total_size.saturating_sub(job.remaining_size())),
        total: AtomicU64::new(journal.total_size),
        archive_len: AtomicU64::new(journal.committed_len),
        original_len: job.storage.original_len(),
        keep: journal.keep,
        units,
        end: Mutex::new((RunState::Running, None)),
    }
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
                    (RunState::Finished, None)
                }
                Ok(Ok(Outcome::Paused)) => (RunState::Paused, None),
                Ok(Err(e)) => (RunState::Failed, Some(BridgeError::from_core(&e))),
                Err(_) => (
                    RunState::Failed,
                    Some(BridgeError::new(
                        ErrorKind::Internal,
                        "the engine stopped on an internal error",
                    )),
                ),
            };
            *lock(&slot.end) = end;
        })?;
    Ok(())
}

#[cfg(test)]
mod tests;
