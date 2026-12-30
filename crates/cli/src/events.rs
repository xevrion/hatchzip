//! `extract --progress-json`: one JSON object per line on standard output,
//! for launchers and other programs that run HatchZip and show its progress
//! themselves. docs/embedding.md documents every event field by field, and
//! `tests/progress_json.rs` holds this file to it.
//!
//! The stream is versioned by `schema`. Within one schema, new event types
//! and new fields may appear; a field is never removed, renamed or given
//! another meaning without a new schema number.

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hatchzip_core::engine::{Activity, ActivityMonitor};
use serde::Serialize;

use crate::cli::{EXIT_DAMAGED, EXIT_NO_SPACE, EXIT_PASSWORD, EXIT_PAUSED, EXIT_SKIPPED};

pub const SCHEMA: u8 = 1;

static ON: AtomicBool = AtomicBool::new(false);
/// The archive the events are about, as `json::archive_path` gives it.
static ARCHIVE: Mutex<String> = Mutex::new(String::new());
/// The last error printed, until an `error` event carries it.
static ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Held while a line is written, so a second Ctrl+C, which ends the process
/// from the handler's thread, never cuts into one.
static WRITING: Mutex<()> = Mutex::new(());

/// How often `extracting` is sent at most, apart from the first and last.
const EVERY: Duration = Duration::from_millis(250);

pub fn enable() {
    ON.store(true, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The archive the next events are about.
pub fn archive(path: &Path) {
    *ARCHIVE.lock().unwrap() = crate::json::archive_path(path);
}

fn current() -> String {
    ARCHIVE.lock().unwrap().clone()
}

/// Notes an error message as it is printed, for the `error` event that
/// reports how the archive ended.
pub fn note_error(message: String) {
    if on() {
        *ERROR.lock().unwrap() = Some(message);
    }
}

pub fn clear_error() {
    *ERROR.lock().unwrap() = None;
}

/// The `kind` of an exit status, as docs/embedding.md lists them.
pub fn kind(code: u8) -> &'static str {
    match code {
        0 => "success",
        EXIT_NO_SPACE => "no_space",
        EXIT_DAMAGED => "damaged",
        EXIT_PASSWORD => "password",
        EXIT_SKIPPED => "skipped_damaged",
        EXIT_PAUSED => "paused",
        _ => "failure",
    }
}

#[derive(Serialize)]
struct Line<T> {
    schema: u8,
    #[serde(flatten)]
    event: T,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<'a> {
    Planned {
        fit: crate::json::Fit,
        archive: String,
        state: &'a str,
        format: &'a str,
        total_bytes: u64,
        remaining_bytes: u64,
        available_bytes: u64,
        reserved_bytes: u64,
        needed_bytes: u64,
        in_place_needed_bytes: Option<u64>,
        archive_kept_needed_bytes: Option<u64>,
        archive_shared_bytes: u64,
        archive_kept: bool,
        fits: bool,
    },
    Checking {
        archive: String,
        what: &'a str,
    },
    Extracting {
        archive: String,
        activity: Option<Activity>,
        bytes_done: u64,
        total_bytes: u64,
        archive_bytes_left: u64,
        archive_bytes_freed: u64,
    },
    WaitingForSpace {
        archive: String,
        more_bytes: Option<u64>,
        timeout_seconds: u64,
    },
    Warning {
        archive: String,
        message: &'a str,
    },
    Done {
        archive: String,
        output: String,
        archive_kept: bool,
        damaged_entries: usize,
    },
    Error {
        archive: Option<String>,
        exit_code: u8,
        kind: &'a str,
        message: Option<String>,
        progress_saved: bool,
    },
    Exit {
        exit_code: u8,
        kind: &'a str,
    },
}

fn emit(event: Event) {
    if !on() {
        return;
    }
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = std::io::stdout().lock();
    // A reader that went away must not stop an extraction that is cutting
    // the archive: the run goes on, and its exit status still says how it
    // ended.
    let _ = serde_json::to_writer(
        &mut out,
        &Line {
            schema: SCHEMA,
            event,
        },
    );
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

pub struct Plan<'a> {
    pub resuming: bool,
    pub format: &'a str,
    pub total: u64,
    pub remaining: u64,
    pub plan: &'a hatchzip_core::session::SpacePlan,
    /// In-place extraction is refused for this archive.
    pub refusal: Option<String>,
}

pub fn planned(p: Plan) {
    let plan = p.plan;
    // A resumed run goes on in the mode it started in, so only that one has
    // a number; a fresh one can still pick either, unless in place is
    // refused.
    let (in_place, kept) = if p.resuming {
        if plan.keep_archive {
            (None, Some(plan.needed))
        } else {
            (Some(plan.needed), None)
        }
    } else {
        (
            p.refusal.is_none().then_some(plan.in_place_needs),
            Some(plan.normal_needs),
        )
    };
    emit(Event::Planned {
        fit: crate::json::Fit::new(plan, p.total, p.refusal),
        archive: current(),
        state: if p.resuming { "resuming" } else { "fresh" },
        format: p.format,
        total_bytes: p.total,
        remaining_bytes: p.remaining,
        available_bytes: plan.free,
        reserved_bytes: plan.keep_free,
        needed_bytes: plan.needed,
        in_place_needed_bytes: in_place,
        archive_kept_needed_bytes: kept,
        archive_shared_bytes: plan.shared,
        archive_kept: plan.keep_archive,
        fits: plan.fits,
    });
}

pub fn checking(what: &str) {
    emit(Event::Checking {
        archive: current(),
        what,
    });
}

pub fn waiting_for_space(more: Option<u64>, timeout: Duration) {
    emit(Event::WaitingForSpace {
        archive: current(),
        more_bytes: more,
        timeout_seconds: timeout.as_secs(),
    });
}

pub fn warning(message: &str) {
    emit(Event::Warning {
        archive: current(),
        message,
    });
}

pub fn done(output: &Path, kept: bool, damaged: usize) {
    emit(Event::Done {
        archive: current(),
        output: output.to_string_lossy().into_owned(),
        archive_kept: kept,
        damaged_entries: damaged,
    });
}

/// How one archive stopped, with the error last printed for it.
pub fn stopped(code: u8, saved: bool) {
    let message = ERROR.lock().unwrap().take();
    emit(Event::Error {
        archive: Some(current()),
        exit_code: code,
        kind: kind(code),
        message,
        progress_saved: saved,
    });
}

/// The last line of the stream. An error printed before any archive was
/// started, such as a refused combination of options, is sent first.
pub fn exit(code: u8) {
    if let Some(message) = ERROR.lock().unwrap().take() {
        emit(Event::Error {
            archive: None,
            exit_code: code,
            kind: kind(code),
            message: Some(message),
            progress_saved: false,
        });
    }
    emit(Event::Exit {
        exit_code: code,
        kind: kind(code),
    });
}

/// The `exit` line for a process that ends at once, from the Ctrl+C
/// handler's thread, while another thread may be writing a line. It waits a
/// moment for that line to end, and sends nothing if it does not.
pub fn exit_now(code: u8) {
    if !on() {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(200);
    while let Err(std::sync::TryLockError::WouldBlock) = WRITING.try_lock() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    exit(code);
}

/// Worker callbacks only count bytes. Sample independently so a blocking
/// flush or a long final pass still reaches the display.
pub struct Ticker {
    archive: String,
    total: u64,
    original: u64,
    kept: bool,
    done: AtomicU64,
    left: AtomicU64,
    pub activity: ActivityMonitor,
}

impl Ticker {
    pub fn new(total: u64, done: u64, original: u64, left: u64, kept: bool) -> Self {
        Self {
            archive: current(),
            total,
            original,
            kept,
            done: AtomicU64::new(done),
            left: AtomicU64::new(left),
            activity: ActivityMonitor::default(),
        }
    }

    fn send(&self, activity: Option<Activity>) {
        let left = if self.kept {
            self.original
        } else {
            self.left.load(Ordering::Relaxed)
        };
        emit(Event::Extracting {
            activity,
            archive: self.archive.clone(),
            bytes_done: self.done.load(Ordering::Relaxed).min(self.total),
            total_bytes: self.total,
            archive_bytes_left: left,
            archive_bytes_freed: self.original.saturating_sub(left),
        });
    }

    pub fn follow<T>(&self, bar: &indicatif::ProgressBar, run: impl FnOnce() -> T) -> T {
        if !on() && bar.is_hidden() {
            return run();
        }
        let tick = || {
            let activity = self.activity.current();
            if on() {
                self.send(Some(activity));
            } else {
                let label = describe(activity);
                if self.kept {
                    bar.set_message(label);
                } else {
                    let left = hatchzip_core::human(self.left.load(Ordering::Relaxed));
                    bar.set_message(format!("{label}  archive: {left}"));
                }
            }
        };
        tick();
        std::thread::scope(|scope| {
            let (stop, wait) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(EVERY)
                {
                    tick();
                }
            });
            let result = run();
            drop(stop);
            result
        })
    }

    pub fn bytes(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    pub fn commit(&self, archive_len: u64) {
        self.left.store(archive_len, Ordering::Relaxed);
    }

    /// The last `extracting` of a run that completed: every byte out, and
    /// the archive gone unless it was kept.
    pub fn finish(&self) {
        self.done.store(self.total, Ordering::Relaxed);
        self.left.store(0, Ordering::Relaxed);
        if on() {
            self.send(None);
        }
    }
}

fn describe(activity: Activity) -> &'static str {
    match activity {
        Activity::CheckingStream => "Checking archive data",
        Activity::Preparing => "Preparing output",
        Activity::DecodingAndWriting => "Decoding and writing files",
        Activity::Flushing => "Flushing files to disk",
        Activity::CheckingFiles => "Checking extracted files",
        Activity::RollingBack => "Removing uncommitted files",
        Activity::ReadingBack => "Reading files back to check them",
        Activity::SavingProgress => "Saving progress to disk",
        Activity::FreeingSpace => "Freeing archive space",
        Activity::MakingLinks => "Creating links",
        Activity::SettingFolders => "Setting folder times and permissions",
        Activity::Finishing => "Finishing extraction",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activities_have_stable_names_and_explain_stops_between_writes() {
        for (activity, key, label) in [
            (
                Activity::CheckingStream,
                "checking_stream",
                "Checking archive data",
            ),
            (Activity::Preparing, "preparing", "Preparing output"),
            (
                Activity::DecodingAndWriting,
                "decoding_and_writing",
                "Decoding and writing files",
            ),
            (Activity::Flushing, "flushing", "Flushing files to disk"),
            (
                Activity::CheckingFiles,
                "checking_files",
                "Checking extracted files",
            ),
            (
                Activity::RollingBack,
                "rolling_back",
                "Removing uncommitted files",
            ),
            (
                Activity::ReadingBack,
                "reading_back",
                "Reading files back to check them",
            ),
            (
                Activity::SavingProgress,
                "saving_progress",
                "Saving progress to disk",
            ),
            (
                Activity::FreeingSpace,
                "freeing_space",
                "Freeing archive space",
            ),
            (Activity::MakingLinks, "making_links", "Creating links"),
            (
                Activity::SettingFolders,
                "setting_folders",
                "Setting folder times and permissions",
            ),
            (Activity::Finishing, "finishing", "Finishing extraction"),
        ] {
            assert_eq!(serde_json::to_value(activity).unwrap(), key);
            assert_eq!(describe(activity), label);
        }
    }
}
