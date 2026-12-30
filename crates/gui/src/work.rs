//! What runs on the worker thread: the same steps as `hatchzip extract` and
//! `hatchzip test`, reporting through [`Update`]s instead of printing.
//!
//! Byte counts go through atomics that the UI samples on a timer, so a fast
//! extraction never floods the event loop with one message per write.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use hatchzip_core::archive::names::NameEncoding;
use hatchzip_core::archive::storage::Reads;
use hatchzip_core::archive::{DamagedData, DamagedParts, Kind, PasswordNeeded, WrongPassword};
use hatchzip_core::engine::{self, Job, Outcome, Progress, Run};
use hatchzip_core::journal::{DamagedEntry, Journal, Paths};
use hatchzip_core::session::{self, Output, SpacePlan, State};

use crate::settings::Existing;

#[derive(Default)]
pub struct Counters {
    pub activity: engine::ActivityMonitor,
    pub done: AtomicU64,
    pub total: AtomicU64,
    /// What is left of the archive on disk; zero while only testing.
    pub archive: AtomicU64,
    pub original: AtomicU64,
    pub split: AtomicBool,
    // Zero means no reading. Encode a full disk as one.
    pub available: AtomicU64,
    pub stop: AtomicBool,
    /// How far opening has read through the archive, while checking.
    pub reading: Arc<Reads>,
}

impl Counters {
    fn sample_space(&self, out: &Path) {
        let reading = session::free_space(out)
            .ok()
            .map_or(0, |n| n.saturating_add(1));
        self.available.store(reading, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.archive.store(0, Ordering::Relaxed);
        self.original.store(0, Ordering::Relaxed);
        self.split.store(false, Ordering::Relaxed);
        self.available.store(0, Ordering::Relaxed);
        self.stop.store(false, Ordering::Relaxed);
        self.reading.reset();
    }
}

/// The files a finished run wrote, made absolute.
pub type Written = Arc<HashSet<PathBuf>>;

/// No `Debug`: a request can carry a password.
#[derive(Clone)]
pub enum Request {
    Recover {
        archive: PathBuf,
        keep_free: u64,
        suffix: String,
    },
    Extract {
        archive: PathBuf,
        /// [`Output::Default`] keeps what the archive's journal or name
        /// says. Only a folder the person picked is [`Output::Named`].
        output: Output,
        keep_free: u64,
        verify_first: bool,
        /// Extract without removing the archive. A half-extracted archive
        /// goes on the way its journal says, whatever this is.
        keep_archive: bool,
        password: Option<String>,
        /// A single export set always keeps differing copies side by side.
        merge: bool,
        /// "Extract here": next to the archive when it has one folder or file
        /// at its top, in a folder named after it otherwise. `output` is
        /// then unused.
        here: bool,
        /// Files already where entries go: ask, or answer for all of them
        /// up front as the command line's `--replace` and `--skip-existing`.
        existing: Existing,
        /// Only these entries, and everything inside the folders among them,
        /// which keeps the archive. `None` extracts every entry.
        only: Option<Vec<PathBuf>>,
        /// This run is itself one of the archives found inside another, with
        /// the files that run wrote, which the archive is checked against
        /// again before it starts. Its output is not scanned again, one
        /// level only.
        nested: Option<Written>,
        /// Missing parts of a split set explicitly located in the main window.
        selected_parts: Vec<PathBuf>,
        /// Save what decodes of a damaged entry as `NAME.damaged` and go on
        /// past it. Never set at the start: the window offers it once a run
        /// has stopped at a damaged entry, and only after the person has
        /// confirmed.
        skip_damaged: bool,
        /// What a ZIP's names without the UTF-8 flag are read as, picked in
        /// the window; `None` detects it. A resume reads them as its
        /// journal says, so only a fresh run passes one.
        names: Option<NameEncoding>,
    },
    Test {
        archive: PathBuf,
        password: Option<String>,
        /// What a ZIP's names without the UTF-8 flag are read as, as the
        /// window shows them; `None` detects it.
        names: Option<NameEncoding>,
    },
    TestParts {
        archive: PathBuf,
        selected: Vec<PathBuf>,
        password: Option<String>,
        /// What a ZIP's names without the UTF-8 flag are read as, as the
        /// window shows them; `None` detects it.
        names: Option<NameEncoding>,
    },
    /// Stops for good: turns a half-extracted archive back into a normal one.
    /// The password of an encrypted archive, which restore needs to check a
    /// file before it removes it, is the one the extraction ran with, or
    /// asked for.
    Restore {
        archive: PathBuf,
        password: Option<String>,
    },
}

impl Request {
    pub fn archive(&self) -> &Path {
        match self {
            Self::Extract { archive, .. }
            | Self::Test { archive, .. }
            | Self::Restore { archive, .. } => archive,
            Self::TestParts { archive, .. } | Self::Recover { archive, .. } => archive,
        }
    }

    pub fn password(&self) -> Option<&str> {
        match self {
            Self::Extract { password, .. } | Self::Test { password, .. } => password.as_deref(),
            Self::TestParts { password, .. } => password.as_deref(),
            Self::Restore { password, .. } => password.as_deref(),
            Self::Recover { .. } => None,
        }
    }

    /// Changes how much free space an extraction leaves untouched. Returns
    /// false for anything else, which has no reserve to lower.
    pub fn set_keep_free(&mut self, bytes: u64) -> bool {
        match self {
            Self::Extract { keep_free, .. } => {
                *keep_free = bytes;
                true
            }
            _ => false,
        }
    }

    /// Lets the next run go past damaged entries. Returns false for anything
    /// else, which does not extract.
    pub fn set_skip_damaged(&mut self) -> bool {
        match self {
            Self::Extract { skip_damaged, .. } => {
                *skip_damaged = true;
                true
            }
            _ => false,
        }
    }

    /// Whether the next run goes past damaged entries.
    pub fn skips_damaged(&self) -> bool {
        matches!(
            self,
            Self::Extract {
                skip_damaged: true,
                ..
            }
        )
    }

    /// Remembers a password that worked, so a rerun after a pause doesn't
    /// ask again. It lives only in this process.
    pub fn set_password(&mut self, p: String) {
        match self {
            Self::Extract { password, .. } | Self::Test { password, .. } => *password = Some(p),
            Self::TestParts { password, .. } => *password = Some(p),
            Self::Restore { password, .. } => *password = Some(p),
            Self::Recover { .. } => {}
        }
    }
}

/// Asks the person for a password; the flag says the last one was wrong.
/// `None` means they gave up.
pub type Ask<'a> = &'a mut dyn FnMut(bool) -> Option<String>;

/// Asks the person what to do with these files already in this folder;
/// `None` means they gave up. The flag says the archive is removed as it is
/// extracted. Called before anything is touched.
pub type Confirm<'a> =
    &'a mut dyn FnMut(&[PathBuf], &Path, bool) -> Option<hatchzip_core::replace::Choices>;

pub enum Update {
    /// Opening the archive and checking the space.
    Checking,
    /// A password the person typed opened the archive.
    Unlocked(String),
    /// It fits; shown while the run starts.
    Planned(SpacePlan),
    NoSpace(SpacePlan),
    /// Reading every file to check it; nothing is written.
    Verifying,
    /// Extraction has started, into this folder, keeping the archive or not.
    Working {
        output: PathBuf,
        keep: bool,
    },
    Paused,
    /// The disk filled during the run. Progress is saved, and the run goes
    /// on by itself once this many more bytes are free; sent again each
    /// time the free space is looked at.
    WaitingForSpace(u64),
    Extracted {
        output: PathBuf,
        keep: bool,
        /// Only the entries chosen when the run started were extracted,
        /// whichever way it was resumed.
        selected: bool,
        warning: Option<String>,
        /// Archives among the files this run wrote, to offer extracting
        /// next. Only what the run itself produced, never a file that was
        /// already in the destination.
        nested: Vec<PathBuf>,
        /// The run resumed, so its entry list held only what was left: the
        /// offer does not cover files an earlier run extracted.
        nested_partial: bool,
        /// The files this run wrote, which each offered archive is checked
        /// against again when its own job starts.
        written: Written,
        /// The entries a run allowed to go past damage saved as far as they
        /// decoded, and the list of them left in the output folder.
        damaged: Vec<DamagedEntry>,
        list: Option<PathBuf>,
        /// Bytes of archive the run freed: its size, unless it was kept.
        freed: u64,
    },
    Recovered(crate::recovery::Report),
    Tested(usize),
    /// The archive is whole again, holding this many entries; the ones
    /// already extracted stay in the folder. `kept`: it never stopped being
    /// whole, and only the progress was discarded. `set_aside` replaced
    /// files could not go back: what was extracted at their paths is no
    /// longer in the archive, or is a file left as it is. `changed` files
    /// differ from what the extraction wrote, and `unchecked` ones could not
    /// be compared with the archive; restore left both as they are.
    /// Relative to `output`.
    /// `nothing_extracted`: the run had not extracted anything yet, so no
    /// file of it stays in `output`.
    Restored {
        entries: usize,
        output: PathBuf,
        kept: bool,
        nothing_extracted: bool,
        set_aside: usize,
        changed: Vec<PathBuf>,
        unchecked: Vec<PathBuf>,
    },
    Failed(Failure),
}

pub struct Failure {
    pub message: String,
    /// A journal exists, so running again continues instead of starting over.
    pub resumable: bool,
    /// The person closed the password or replace prompt before anything
    /// started. The window has its own translated sentence for this one.
    pub cancelled: bool,
    /// Files appeared at paths the archive writes after they were listed,
    /// so no choice covers them. The window has its own translated sentence.
    pub appeared: bool,
    pub merge_problem: Option<hatchzip_core::session::MergeProblem>,
    /// Recovery can start from the original ZIP without a journal.
    pub recoverable: bool,
    /// The run stopped at an entry whose data does not decode, and going
    /// past it is something the window can offer.
    pub damaged: bool,
    /// The part of a split set that holds the damaged data, by file name,
    /// where it lies in one part. The window has its own translated
    /// sentence for it.
    pub damaged_part: Option<String>,
}

/// Runs a request to the end, a pause or an error. Errors are reported as an
/// update, never returned, so the UI hears about every way this ends.
pub fn run_queued(
    request: &Request,
    merge_set: &[PathBuf],
    counters: &Arc<Counters>,
    send: &dyn Fn(Update),
    ask: Ask,
    replace: Confirm,
) {
    let result = match request {
        Request::Recover {
            archive,
            keep_free,
            suffix,
        } => crate::recovery::run(archive, *keep_free, suffix, &|| {
            counters.stop.load(Ordering::Relaxed)
        })
        .map(|done| send(Update::Recovered(done))),
        Request::Extract {
            archive,
            output,
            keep_free,
            verify_first,
            keep_archive,
            password,
            merge,
            here,
            existing,
            only,
            nested,
            selected_parts,
            skip_damaged,
            names,
        } => {
            // A password typed for the first run opens the archive for the
            // runs after a wait too.
            let mut password = password.clone();
            let mut short = false;
            loop {
                if *merge && let Err(e) = session::prepare_merge_set(merge_set, output) {
                    break Err(e);
                }
                let typed = std::cell::RefCell::new(None);
                let relay = |u: Update| {
                    if let Update::Unlocked(p) = &u {
                        *typed.borrow_mut() = Some(p.clone());
                    }
                    send(u);
                };
                let ran = extract(
                    archive,
                    output.clone(),
                    Choices {
                        keep_free: *keep_free,
                        verify_first: *verify_first,
                        // The entries left out stay in the archive.
                        keep_archive: *keep_archive || only.is_some(),
                        merge: *merge,
                        here: *here,
                        existing: *existing,
                        only: only.clone(),
                        nested: nested.clone(),
                        selected_parts,
                        skip_damaged: *skip_damaged,
                        names: *names,
                        short,
                    },
                    Secret {
                        password: password.clone(),
                        ask: &mut *ask,
                    },
                    &mut *replace,
                    counters,
                    &relay,
                );
                if let Some(p) = typed.take() {
                    password = Some(p);
                }
                let (more, out) = match ran {
                    Ok(Ran::Short { more, output }) => (more, output),
                    Ok(Ran::Ended) => break Ok(()),
                    Err(e) => break Err(e),
                };
                let stop = || counters.stop.load(Ordering::Relaxed);
                let waited = session::wait_for_space(&out, more, None, &stop, &mut |n| {
                    send(Update::WaitingForSpace(n))
                });
                match waited {
                    Ok(session::Waited::Freed) => short = true,
                    Ok(_) => {
                        send(Update::Paused);
                        break Ok(());
                    }
                    Err(e) => break Err(e),
                }
            }
        }
        Request::Test {
            archive,
            password,
            names,
        } => test(
            archive,
            *names,
            Secret {
                password: password.clone(),
                ask,
            },
            counters,
            send,
        ),
        Request::TestParts {
            archive,
            selected,
            password,
            names,
        } => test_parts(
            archive,
            selected,
            password.clone(),
            *names,
            ask,
            counters,
            send,
        ),
        Request::Restore { archive, password } => restore(archive, password.clone(), ask, send),
    };
    if let Err(e) = result {
        let resumable = matches!(request, Request::Extract { .. })
            && session::locate(request.archive()).is_ok_and(|(_, paths)| paths.exists());
        let cancelled = e.is::<PasswordNeeded>() || e.is::<WrongPassword>();
        let merge_problem = e.downcast_ref::<session::MergeProblem>().cloned();
        let message = if cancelled || merge_problem.is_some() {
            // The window supplies the translated message.
            String::new()
        } else {
            // The window says where the damage is in a sentence of its own.
            sentence(&hatchzip_core::engine::damage_message(&e).0)
        };
        // Only offered for a run that was not allowed to go past damage and
        // left a journal to go on from.
        let damaged =
            resumable && !request.skips_damaged() && e.chain().any(|c| c.is::<DamagedData>());
        let damaged_part = e
            .downcast_ref::<DamagedParts>()
            .filter(|p| p.pinned())
            .map(|p| p.names[0].clone());
        send(Update::Failed(Failure {
            message,
            resumable,
            cancelled,
            appeared: false,
            merge_problem,
            recoverable: !resumable
                && !e.is::<session::MergeProblem>()
                && match request {
                    Request::Test { .. } => true,
                    Request::Extract {
                        selected_parts,
                        nested,
                        ..
                    } => selected_parts.is_empty() && nested.is_none(),
                    _ => false,
                }
                && crate::recovery::offered(request.archive(), &e),
            damaged,
            damaged_part,
        }));
    }
}

struct Secret<'a> {
    password: Option<String>,
    ask: Ask<'a>,
}

/// `session::open_encrypted_noting`, reporting a password the person typed
/// so a rerun can use it.
#[allow(clippy::too_many_arguments)]
fn open(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    names: Option<NameEncoding>,
    secret: Secret,
    counters: &Counters,
    send: &dyn Fn(Update),
) -> Result<State> {
    let given = secret.password.clone();
    let opened = session::open_encrypted_noting(
        primary,
        paths,
        output,
        only,
        writable,
        secret.password,
        names,
        session::Volumes::default(),
        &counters.reading,
        secret.ask,
        |_, _| {},
    );
    // Extraction reads through the same counter; what follows the open is
    // not part of it.
    counters.reading.reset();
    let (state, used) = opened?;
    if let Some(p) = used
        && Some(&p) != given.as_ref()
    {
        send(Update::Unlocked(p));
    }
    Ok(state)
}

/// What the person chose for an extraction, besides where it goes.
struct Choices<'a> {
    /// The run before this one stopped for want of space and the wait for
    /// it is over: a plan that is short again goes back to waiting instead
    /// of asking.
    short: bool,
    keep_free: u64,
    verify_first: bool,
    keep_archive: bool,
    merge: bool,
    here: bool,
    existing: Existing,
    only: Option<Vec<PathBuf>>,
    nested: Option<Written>,
    selected_parts: &'a [PathBuf],
    skip_damaged: bool,
    names: Option<NameEncoding>,
}

/// How [`extract`] ended, when not with an error.
enum Ran {
    /// Reported through the updates: finished, paused or refused.
    Ended,
    /// Stopped for want of space with the progress saved. `more` is how much
    /// is missing, when the stop knows.
    Short { more: Option<u64>, output: PathBuf },
}

fn extract(
    archive: &Path,
    output: Output,
    choices: Choices<'_>,
    secret: Secret,
    replace: Confirm,
    counters: &Arc<Counters>,
    send: &dyn Fn(Update),
) -> Result<Ran> {
    let Choices {
        short,
        keep_free,
        verify_first,
        keep_archive,
        merge,
        here,
        existing,
        only,
        nested: nested_run,
        selected_parts,
        skip_damaged,
        names,
    } = choices;
    // The file was an archive the run wrote whole when the offer was made.
    // It may have been replaced since, or a part the person had may have
    // joined its set, so it is checked again before anything is opened. A
    // paused nested run has its own journal, which the offer would refuse;
    // the journal then says what the set is.
    if let Some(written) = &nested_run {
        let (primary, paths) = session::locate(archive)?;
        let still = if paths.exists() {
            hatchzip_core::archive::nested_kind(archive).is_some()
        } else {
            session::nested_offer(archive, written).is_some_and(|p| p == primary)
        };
        if !still {
            bail!(
                "'{}' is no longer an archive that can be extracted inside, so it may have \
                 been replaced. Extract it from its folder instead. Nothing was modified",
                archive.display()
            );
        }
    }
    send(Update::Checking);
    let (primary, paths) = session::locate(archive)?;
    // Refused before the writable open, which would finish a truncation
    // the last run left pending.
    if keep_archive && paths.exists() {
        session::keeps_archive(&Journal::load(&paths)?.0, true)?;
    }
    // "Extract here" opens for the folder named after the archive, the safe
    // choice, and moves next to the archive once its contents allow.
    let output = if here { Output::Default } else { output };
    let kept: HashSet<PathBuf>;
    let mut resumed = false;
    let opened = if selected_parts.is_empty() || paths.exists() {
        open(
            &primary,
            &paths,
            output,
            only.as_deref(),
            true,
            names,
            secret,
            counters,
            send,
        )
    } else {
        let mut password = secret.password;
        let given = password.clone();
        let mode = if keep_archive {
            session::VolumeOpenMode::Keep
        } else {
            session::VolumeOpenMode::InPlace
        };
        let opened = session::open_selected_volumes_encrypted(
            &paths,
            selected_parts,
            output,
            only.as_deref(),
            mode,
            &mut password,
            names,
            &counters.reading,
            secret.ask,
        );
        counters.reading.reset();
        if opened.is_ok()
            && let Some(password) = password
            && Some(&password) != given.as_ref()
        {
            send(Update::Unlocked(password));
        }
        opened
    }?;
    let (mut job, journal) = match opened {
        State::Orphan(mut journal) => {
            let done = engine::finish_orphaned(&mut journal, &paths)?;
            send(Update::Extracted {
                selected: journal.only.is_some(),
                output: journal.output,
                keep: journal.keep,
                warning: done.warning,
                nested: Vec::new(),
                nested_partial: false,
                written: Arc::default(),
                damaged: done.damaged,
                list: done.list,
                freed: 0,
            });
            return Ok(Ran::Ended);
        }
        State::Resume(mut job, mut journal) => {
            resumed = true;
            // The journal remembers the files the person kept or asked to
            // see beside the archive's copy; neither is the run's.
            kept = journal
                .replace
                .as_ref()
                .map(|r| r.keep.iter().chain(r.both.iter()).cloned().collect())
                .unwrap_or_default();
            let keep = session::keeps_archive(&journal, keep_archive)?;
            // Planned with room in the journal for damaged entries.
            if skip_damaged {
                job.plan_skipping_damaged();
            }
            let plan = session::plan(&job, &journal.output, true, keep_free, keep)?;
            if !plan.fits && short {
                // Something else took the space that was freed.
                return Ok(Ran::Short {
                    more: Some((plan.needed + plan.keep_free).saturating_sub(plan.free)),
                    output: journal.output,
                });
            }
            if !plan.fits {
                send(Update::NoSpace(plan));
                return Ok(Ran::Ended);
            }
            send(Update::Planned(plan));
            // The person confirmed this before the request was made, and a
            // run that was not asked again stops at damage as before.
            if skip_damaged {
                session::skip_damaged(&mut job, &mut journal, &paths)?;
            }
            let cleared = session::clear_uncommitted(&job, &journal.output, Some(&counters.stop));
            if cleared.is_err() && counters.stop.load(Ordering::Relaxed) {
                send(Update::Paused);
                return Ok(Ran::Ended);
            }
            cleared?;
            (job, journal)
        }
        State::Fresh(mut job, out) => {
            if merge {
                job.plan_merge();
            }
            let out = match out.parent() {
                Some(next_to) if here && session::single_root(&job) => {
                    session::retarget(&job, next_to)?
                }
                _ => out,
            };
            if !keep_archive && let Some(why) = job.in_place_refusal() {
                anyhow::bail!(
                    "{why}. Turn off \"Remove the archive during extraction\" to extract it and \
                     keep the archive"
                );
            }
            let found = session::existing(&job, &out)?;
            let choices = if merge || found.is_empty() {
                None
            } else {
                match existing {
                    Existing::Ask => {
                        let Some(c) = replace(&found, &out, !keep_archive) else {
                            // Closing the prompt is how to change one's mind; the
                            // window has its own translated sentence for it.
                            send(Update::Failed(Failure {
                                message: String::new(),
                                resumable: false,
                                cancelled: true,
                                appeared: false,
                                damaged: false,
                                recoverable: false,
                                merge_problem: None,
                                damaged_part: None,
                            }));
                            return Ok(Ran::Ended);
                        };
                        Some(c)
                    }
                    Existing::Replace => Some(hatchzip_core::replace::Choices::default()),
                    Existing::Skip => Some(hatchzip_core::replace::Choices {
                        keep: found.clone(),
                        both: Vec::new(),
                    }),
                    Existing::KeepBoth => Some(hatchzip_core::replace::Choices {
                        keep: Vec::new(),
                        both: found.clone(),
                    }),
                }
            };
            kept = if merge {
                found.iter().cloned().collect()
            } else {
                choices
                    .as_ref()
                    .map(|c| c.keep.iter().chain(c.both.iter()).cloned().collect())
                    .unwrap_or_default()
            };
            let plan = session::plan(&job, &out, false, keep_free, keep_archive)?;
            if !plan.fits {
                send(Update::NoSpace(plan));
                return Ok(Ran::Ended);
            }
            send(Update::Planned(plan));
            let sfv = session::check_sfv(&job.storage, &|| counters.stop.load(Ordering::Relaxed));
            if sfv.is_err() && counters.stop.load(Ordering::Relaxed) {
                send(Update::Paused);
                return Ok(Ran::Ended);
            }
            sfv?;
            if verify_first {
                verify(&job, counters, send)
                    .context("the archive is damaged; no files were extracted")?;
                if counters.stop.load(Ordering::Relaxed) {
                    send(Update::Paused);
                    return Ok(Ran::Ended);
                }
            }
            // A file written while the prompt was open or the archive was
            // verified is at the path of an entry but was never offered. It
            // is not in any keep choice, so set_aside would move it and
            // settle would not put it back. Refuse before the journal exists,
            // while nothing has been moved or extracted.
            let now = session::existing(&job, &out)?;
            let offered: HashSet<_> = found.iter().collect();
            if now.iter().any(|path| !offered.contains(path)) {
                send(Update::Failed(Failure {
                    message: String::new(),
                    resumable: false,
                    cancelled: false,
                    appeared: true,
                    damaged: false,
                    recoverable: false,
                    merge_problem: None,
                    damaged_part: None,
                }));
                return Ok(Ran::Ended);
            }
            let journal = if merge {
                session::begin_merge(&job, &paths, out, keep_archive, found)?
            } else {
                session::begin(&job, &paths, out, keep_archive, choices.as_ref())?
            };
            (job, journal)
        }
    };

    // Every file this run may write, before the job moves into the run. A
    // nested archive is one of these: a folder scan would also find archives
    // the person already had there.
    let candidates: Vec<PathBuf> = if nested_run.is_some() {
        Vec::new()
    } else {
        job.units
            .iter()
            .flat_map(|u| &u.items)
            .filter(|i| i.kind == Kind::File)
            .map(|i| i.path.clone())
            .collect()
    };
    let output = journal.output.clone();
    let keep = journal.keep;
    let freed = if keep { 0 } else { job.storage.original_len() };
    let selected = journal.only.is_some();
    counters.total.store(journal.total_size, Ordering::Relaxed);
    counters.done.store(
        journal.total_size.saturating_sub(job.remaining_size()),
        Ordering::Relaxed,
    );
    // A kept archive never shrinks, so there is nothing to count down.
    if !keep {
        counters.original.store(freed, Ordering::Relaxed);
        counters
            .split
            .store(journal.parts.len() > 1, Ordering::Relaxed);
        counters.sample_space(&output);
        counters
            .archive
            .store(journal.committed_len, Ordering::Relaxed);
    }
    job.monitor(counters.activity.clone());
    send(Update::Working {
        output: output.clone(),
        keep,
    });

    let (c1, c2) = (counters.clone(), counters.clone());
    let destination = output.clone();
    let started = std::time::Instant::now();
    let sample = AtomicU64::new(0);
    let run = Run {
        job,
        journal,
        paths,
        stop: &counters.stop,
        progress: Progress {
            on_bytes: Box::new(move |n| {
                c1.done.fetch_add(n, Ordering::Relaxed);
            }),
            on_commit: Box::new(move |len| {
                // The engine reports the length after a cut or punch. Output
                // bytes alone say nothing about how much was released.
                c2.archive.store(len, Ordering::Relaxed);
                let interval = (started.elapsed().as_millis() / 500) as u64;
                if sample.swap(interval, Ordering::Relaxed) != interval {
                    c2.sample_space(&destination);
                }
            }),
        },
        keep_free,
    };
    let outcome = match run.execute() {
        Err(e) => match engine::no_room(&e) {
            Some(more) => return Ok(Ran::Short { more, output }),
            None => return Err(e),
        },
        Ok(outcome) => outcome,
    };
    match outcome {
        Outcome::Finished(done) => {
            counters.archive.store(0, Ordering::Relaxed);
            if !keep {
                counters.sample_space(&output);
            }
            let parent_primary = session::locate(archive).ok().map(|(p, _)| p);
            // A damaged entry is saved as NAME.damaged, so nothing of it is
            // at its own path.
            let lost: HashSet<&Path> = done.damaged.iter().map(|d| d.path.as_path()).collect();
            let written: HashSet<PathBuf> = candidates
                .iter()
                .filter(|path| !kept.contains(*path) && !lost.contains(path.as_path()))
                .filter_map(|path| std::path::absolute(output.join(path)).ok())
                .collect();
            let mut seen = HashSet::new();
            let nested: Vec<PathBuf> = candidates
                .into_iter()
                .filter(|path| !kept.contains(path) && !lost.contains(path.as_path()))
                .filter_map(|path| {
                    // A split set is one archive, named by its first volume,
                    // and only when the run wrote all of it; the parent
                    // archive is never offered back.
                    let primary = session::nested_offer(&output.join(path), &written)?;
                    if parent_primary.as_ref() == Some(&primary) || !seen.insert(primary.clone()) {
                        return None;
                    }
                    Some(primary)
                })
                .collect();
            send(Update::Extracted {
                output,
                keep,
                selected,
                warning: done.warning.clone(),
                nested_partial: resumed && !nested.is_empty(),
                nested,
                written: Arc::new(written),
                damaged: done.damaged.clone(),
                list: done.list.clone(),
                freed,
            });
        }
        Outcome::Paused => send(Update::Paused),
    }
    Ok(Ran::Ended)
}

fn test(
    archive: &Path,
    names: Option<NameEncoding>,
    secret: Secret,
    counters: &Arc<Counters>,
    send: &dyn Fn(Update),
) -> Result<()> {
    send(Update::Checking);
    let (primary, paths) = session::locate(archive)?;
    let job = match open(
        &primary,
        &paths,
        Output::Default,
        None,
        false,
        names,
        secret,
        counters,
        send,
    )? {
        State::Fresh(job, _) => job,
        _ => bail!(
            "this archive is partially extracted and cannot be tested. Resume or restore it first"
        ),
    };
    let sfv = session::check_sfv(&job.storage, &|| counters.stop.load(Ordering::Relaxed));
    if sfv.is_err() && counters.stop.load(Ordering::Relaxed) {
        send(Update::Paused);
        return Ok(());
    }
    sfv?;
    verify(&job, counters, send).context("the archive is damaged")?;
    send(Update::Tested(job.item_count()));
    Ok(())
}

fn test_parts(
    archive: &Path,
    selected: &[PathBuf],
    mut password: Option<String>,
    names: Option<NameEncoding>,
    ask: Ask,
    counters: &Arc<Counters>,
    send: &dyn Fn(Update),
) -> Result<()> {
    send(Update::Checking);
    let (primary, _) = session::locate(archive)?;
    let initial = password.clone();
    let inspection = session::inspect_volumes_encrypted(
        &primary,
        selected,
        &mut password,
        names,
        &counters.reading,
        ask,
    )?;
    if password != initial
        && let Some(used) = password
    {
        send(Update::Unlocked(used));
    }
    let sfv = inspection.check_sfv(&|| counters.stop.load(Ordering::Relaxed));
    if sfv.is_err() && counters.stop.load(Ordering::Relaxed) {
        send(Update::Paused);
        return Ok(());
    }
    sfv?;
    counters
        .total
        .store(inspection.output_size(), Ordering::Relaxed);
    counters.done.store(0, Ordering::Relaxed);
    send(Update::Verifying);
    inspection
        .verify(&|n| {
            counters.done.fetch_add(n, Ordering::Relaxed);
        })
        .context("the archive is damaged")?;
    send(Update::Tested(inspection.entries().count()));
    Ok(())
}

fn restore(
    archive: &Path,
    mut password: Option<String>,
    ask: Ask,
    send: &dyn Fn(Update),
) -> Result<()> {
    send(Update::Checking);
    // As with extracting it: the damaged entries such an extraction went
    // past, and what is lost of them, are said only on the command line.
    // This window would show the restore as an ordinary one.
    if let Ok((_, paths)) = session::locate(archive)
        && paths.exists()
        && Journal::load(&paths).is_ok_and(|(journal, _)| journal.skip_damaged)
    {
        bail!(
            "this extraction was continued from the command line with --skip-damaged, which goes \
             past damaged entries and lists them when it ends. Stop it there, with \
             `hatchzip restore` and the same archive, or complete it with `hatchzip extract`. \
             Nothing was changed here"
        );
    }
    // Asked for only when restore needs it, as the command line does, and
    // proven before anything is touched.
    let initial = password.clone();
    let r = loop {
        let e =
            match hatchzip_core::restore::restore_with_password(archive, None, password.as_deref())
            {
                Ok(r) => break r,
                Err(e) => e,
            };
        let wrong = e.is::<WrongPassword>();
        if !(wrong || e.is::<PasswordNeeded>()) {
            return Err(e);
        }
        match ask(wrong) {
            Some(p) => password = Some(p),
            None => return Err(e),
        }
    };
    if password != initial
        && let Some(used) = password
    {
        send(Update::Unlocked(used));
    }
    send(Update::Restored {
        entries: r.entries,
        output: r.output,
        kept: r.kept,
        nothing_extracted: r.nothing_extracted,
        set_aside: r.set_aside,
        changed: r.changed,
        unchecked: r.unchecked,
    });
    Ok(())
}

fn verify(job: &Job, counters: &Arc<Counters>, send: &dyn Fn(Update)) -> Result<()> {
    counters
        .total
        .store(job.remaining_size(), Ordering::Relaxed);
    counters.done.store(0, Ordering::Relaxed);
    send(Update::Verifying);
    job.verify(&|n| {
        counters.done.fetch_add(n, Ordering::Relaxed);
    })
}

/// The engine's errors are written to follow "error:" on a terminal; on
/// their own they read better as a sentence.
pub fn sentence(message: &str) -> String {
    let mut chars = message.trim_end().chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if out.ends_with(|c: char| c.is_alphanumeric() || c == ')') {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Mutex;

    use super::*;

    fn run(
        request: &Request,
        counters: &Arc<Counters>,
        send: &dyn Fn(Update),
        ask: Ask,
        replace: Confirm,
    ) {
        run_queued(
            request,
            &[request.archive().to_path_buf()],
            counters,
            send,
            ask,
            replace,
        );
    }

    #[test]
    fn lowering_the_reserve_leaves_other_requests_alone() {
        let mut extract = Request::Extract {
            archive: "/games/game.zip".into(),
            output: Output::Default,
            keep_free: 2_000_000_000,
            verify_first: false,
            keep_archive: false,
            password: None,
            merge: false,
            here: false,
            existing: Existing::Ask,
            only: None,
            nested: None,
            selected_parts: Vec::new(),
            skip_damaged: false,
            names: None,
        };
        assert!(extract.set_keep_free(500_000_000));
        match extract {
            Request::Extract { keep_free, .. } => assert_eq!(keep_free, 500_000_000),
            _ => panic!("still an extraction"),
        }
        let mut test = Request::Test {
            archive: "/games/game.zip".into(),
            password: None,
            names: None,
        };
        assert!(!test.set_keep_free(0));
    }

    #[test]
    fn cancelled_sfv_does_not_start_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let before = std::fs::read(&archive).unwrap();
        // A cancellation must be observed before even a wrong checksum is read.
        std::fs::write(dir.path().join("game.sfv"), "game.zip 00000000\n").unwrap();
        let counters = Arc::new(Counters::default());
        counters.stop.store(true, Ordering::Relaxed);
        let request = extract(&archive, Some(dir.path().join("out")), false);
        let updates = collect(&request, &counters);
        assert_eq!(updates, ["checking", "planned", "paused"]);
        assert!(!session::locate(&archive).unwrap().1.exists());
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert!(!dir.path().join("out").exists());
    }

    #[test]
    fn cancelled_sfv_test_pauses_without_reporting_failure_or_success() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let before = std::fs::read(&archive).unwrap();
        std::fs::write(dir.path().join("game.sfv"), "game.zip 00000000\n").unwrap();
        let counters = Arc::new(Counters::default());
        counters.stop.store(true, Ordering::Relaxed);
        let request = Request::Test {
            archive: archive.clone(),
            password: None,
            names: None,
        };
        assert_eq!(collect(&request, &counters), ["checking", "paused"]);
        assert!(!session::locate(&archive).unwrap().1.exists());
        assert_eq!(std::fs::read(&archive).unwrap(), before);
    }

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(sentence("not a zip"), "Not a zip.");
        assert_eq!(
            sentence("pick another folder; or not."),
            "Pick another folder; or not."
        );
        assert_eq!(sentence(""), "");
    }

    fn zip_with(dir: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let path = dir.join(name);
        let mut w = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (file, data) in files {
            w.start_file(*file, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
        path
    }

    fn inner_zip() -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("inside.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"inside").unwrap();
        w.finish().unwrap().into_inner()
    }

    fn person_zip() -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("mine.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"mine").unwrap();
        w.finish().unwrap().into_inner()
    }

    /// Only what this run wrote, and only a real archive with an archive
    /// name: a text file called `.zip` and a real ZIP called `.dat` are not
    /// offers.
    #[test]
    fn a_finished_extraction_reports_the_archives_inside() {
        let dir = tempfile::tempdir().unwrap();
        let inner = inner_zip();
        let archive = zip_with(
            dir.path(),
            "game.zip",
            &[
                ("inner.zip", &inner),
                ("notes.zip", b"not an archive"),
                ("patch.dat", &inner),
            ],
        );
        let out = dir.path().join("out");
        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        let seen = Mutex::new(Vec::new());
        run(
            &request,
            &counters,
            &|u| seen.lock().unwrap().push(u),
            &mut |_| None,
            &mut |_, _, _| panic!("nothing is replaced in a fresh folder"),
        );
        let nested = seen
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted { nested, .. } => Some(nested),
                _ => None,
            })
            .expect("the extraction finished");
        assert_eq!(nested, [out.join("inner.zip")]);
    }

    #[test]
    fn a_merge_excludes_every_existing_file_from_the_nested_offer() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let inner = inner_zip();
        let names: Vec<_> = (0..64).map(|i| format!("part{i}.zip")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), inner.as_slice()))
            .collect();
        let archive = zip_with(dir.path(), "set.zip", &files);
        for name in &names {
            std::fs::write(out.join(name), &inner).unwrap();
        }
        let mut request = extract(&archive, Some(out), false);
        if let Request::Extract { merge, .. } = &mut request {
            *merge = true;
        }
        let (nested, written) = offered(&request, false);
        assert!(nested.is_empty() && written.is_empty());
    }

    /// Keep both leaves the person's file at the entry path and renames the
    /// run's copy beside it. The offer must follow the run's copy, not the
    /// person's file, so the entry path is not offered.
    #[test]
    fn a_kept_both_file_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let inner = inner_zip();
        let archive = zip_with(dir.path(), "game.zip", &[("inner.zip", &inner)]);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let person = person_zip();
        std::fs::write(out.join("inner.zip"), &person).unwrap();

        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        let seen = Mutex::new(Vec::new());
        run(
            &request,
            &counters,
            &|u| seen.lock().unwrap().push(u),
            &mut |_| None,
            &mut |found, _, _| {
                Some(hatchzip_core::replace::Choices {
                    both: found.to_vec(),
                    ..Default::default()
                })
            },
        );
        let nested = seen
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted { nested, .. } => Some(nested),
                _ => None,
            })
            .expect("the extraction finished");
        assert!(nested.is_empty(), "the person's file is not offered");
        assert_eq!(std::fs::read(out.join("inner.zip")).unwrap(), person);
    }

    /// A resumed run only knows the entries it still had, so the offer is
    /// marked partial; the archive left in the output is still offered.
    #[test]
    fn a_resumed_run_offers_the_remaining_archives_as_partial() {
        let dir = tempfile::tempdir().unwrap();
        let inner = inner_zip();
        let archive = zip_with(
            dir.path(),
            "game.zip",
            &[("inner.zip", &inner), ("data/big.bin", &vec![7u8; 200_000])],
        );
        let out = dir.path().join("out");
        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        counters.stop.store(true, Ordering::Relaxed);
        run(
            &request,
            &counters,
            &|_| {},
            &mut |_| None,
            &mut |_, _, _| panic!("nothing is replaced in a fresh folder"),
        );

        counters.reset();
        let updates = Mutex::new(Vec::new());
        run(
            &request,
            &counters,
            &|u| updates.lock().unwrap().push(u),
            &mut |_| None,
            &mut |_, _, _| panic!("nothing is replaced in a fresh folder"),
        );
        let (nested, partial) = updates
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted {
                    nested,
                    nested_partial,
                    ..
                } => Some((nested, nested_partial)),
                _ => None,
            })
            .expect("the resumed extraction finished");
        assert_eq!(nested, [out.join("inner.zip")]);
        assert!(partial, "an earlier run may have left more");
    }

    /// A resume reads the replace choices from the journal: the person's
    /// kept file at a nested archive's path is still not the run's.
    #[test]
    fn a_resumed_run_remembers_the_file_it_kept() {
        let dir = tempfile::tempdir().unwrap();
        let inner = inner_zip();
        let archive = zip_with(
            dir.path(),
            "game.zip",
            &[("inner.zip", &inner), ("data/big.bin", &vec![7u8; 200_000])],
        );
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let person = person_zip();
        std::fs::write(out.join("inner.zip"), &person).unwrap();
        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        counters.stop.store(true, Ordering::Relaxed);
        run(
            &request,
            &counters,
            &|_| {},
            &mut |_| None,
            &mut |found, _, _| {
                Some(hatchzip_core::replace::Choices {
                    keep: found.to_vec(),
                    ..Default::default()
                })
            },
        );

        counters.reset();
        let updates = Mutex::new(Vec::new());
        run(
            &request,
            &counters,
            &|u| updates.lock().unwrap().push(u),
            &mut |_| None,
            &mut |_, _, _| panic!("the journal decides"),
        );
        let nested = updates
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted { nested, .. } => Some(nested),
                _ => None,
            })
            .expect("the resumed extraction finished");
        assert!(nested.is_empty(), "the person's file is not offered");
        assert_eq!(std::fs::read(out.join("inner.zip")).unwrap(), person);
    }

    /// The person's own file at a nested archive's path is not this run's,
    /// so replacing it with Skip must not offer it as if it were.
    #[test]
    fn a_skipped_file_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let inner = inner_zip();
        let archive = zip_with(dir.path(), "game.zip", &[("inner.zip", &inner)]);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let person = person_zip();
        std::fs::write(out.join("inner.zip"), &person).unwrap();

        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        let seen = Mutex::new(Vec::new());
        run(
            &request,
            &counters,
            &|u| seen.lock().unwrap().push(u),
            &mut |_| None,
            &mut |found, _, _| {
                Some(hatchzip_core::replace::Choices {
                    keep: found.to_vec(),
                    ..Default::default()
                })
            },
        );
        let nested = seen
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted { nested, .. } => Some(nested),
                _ => None,
            })
            .expect("the extraction finished");
        assert!(nested.is_empty(), "the person's file is not offered");
        assert_eq!(std::fs::read(out.join("inner.zip")).unwrap(), person);
    }

    /// A `.zip` this run wrote next to the person's own `.z01` names a split
    /// set whose first part is theirs. Extracting it in place would remove
    /// their file, so it is not offered.
    #[test]
    fn a_set_whose_first_part_was_already_there_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let theirs = b"the first part of someone else's set".to_vec();
        std::fs::write(out.join("set.z01"), &theirs).unwrap();

        let inner = inner_zip();
        let archive = zip_with(dir.path(), "game.zip", &[("set.zip", &inner)]);
        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        let seen = Mutex::new(Vec::new());
        run(
            &request,
            &counters,
            &|u| seen.lock().unwrap().push(u),
            &mut |_| None,
            &mut |_, _, _| panic!("nothing is replaced in a fresh folder"),
        );
        let nested = seen
            .into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted { nested, .. } => Some(nested),
                _ => None,
            })
            .expect("the extraction finished");
        assert!(nested.is_empty(), "the person's set is not offered");
        assert_eq!(std::fs::read(out.join("set.z01")).unwrap(), theirs);
        assert_eq!(std::fs::read(out.join("set.zip")).unwrap(), inner);
    }

    /// [`inner_zip`] as a native split ZIP laid out the way `zip -s` starts
    /// one: the split marker and every entry in `set.z01`, and the index
    /// alone in `set.zip`, the second and last disk.
    fn split_inner() -> [(&'static str, Vec<u8>); 2] {
        let zip = inner_zip();
        let short = |b: &[u8], i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
        let word = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let eocd = zip.len() - 22;
        let count = short(&zip, eocd + 10);
        let cd_len = word(&zip, eocd + 12);
        let cd_at = word(&zip, eocd + 16) as usize;
        let mut first = b"PK\x07\x08".to_vec();
        first.extend_from_slice(&zip[..cd_at]);
        let mut index = zip[cd_at..cd_at + cd_len as usize].to_vec();
        let mut at = 0;
        for _ in 0..count {
            // Every entry is on disk 0, behind the marker.
            let offset = word(&index, at + 42) + 4;
            index[at + 42..at + 46].copy_from_slice(&offset.to_le_bytes());
            at += 46 + short(&index, at + 28) + short(&index, at + 30) + short(&index, at + 32);
        }
        let count = u16::try_from(count).unwrap();
        // The end record: this is disk 1, the index starts on it, and it
        // holds every record.
        index.extend_from_slice(b"PK\x05\x06");
        for field in [1u16, 1, count, count] {
            index.extend_from_slice(&field.to_le_bytes());
        }
        index.extend_from_slice(&cd_len.to_le_bytes());
        index.extend_from_slice(&0u32.to_le_bytes());
        index.extend_from_slice(&0u16.to_le_bytes());
        [("set.z01", first), ("set.zip", index)]
    }

    /// What a finished extraction offers to extract inside, and the files it
    /// wrote, keeping the person's file at every path the run finds taken
    /// when `keep` is set.
    fn offered(request: &Request, keep: bool) -> (Vec<PathBuf>, Written) {
        let counters = Arc::new(Counters::default());
        let seen = Mutex::new(Vec::new());
        run(
            request,
            &counters,
            &|u| seen.lock().unwrap().push(u),
            &mut |_| None,
            &mut |found, _, _| {
                assert!(keep, "nothing is replaced in a fresh folder");
                Some(hatchzip_core::replace::Choices {
                    keep: found.to_vec(),
                    ..Default::default()
                })
            },
        );
        seen.into_inner()
            .unwrap()
            .into_iter()
            .find_map(|u| match u {
                Update::Extracted {
                    nested, written, ..
                } => Some((nested, written)),
                _ => None,
            })
            .expect("the extraction finished")
    }

    /// Every one of `files` is in `dir` as it was written.
    fn assert_files(dir: &Path, files: &[(&str, &[u8])]) {
        for (name, bytes) in files {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), *bytes, "{name}");
        }
    }

    /// A native split ZIP the run wrote whole is one archive, offered by its
    /// `.z01`, whose split marker is no ZIP signature, and extracted as a
    /// set: every segment is gone afterwards.
    #[test]
    fn a_split_zip_inside_is_offered_once_and_extracted_as_a_set() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, last)] = split_inner();
        let archive = zip_with(dir.path(), "game.zip", &[(z01, &first), (zip, &last)]);
        let out = dir.path().join("out");
        let (nested, written) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert_eq!(nested, [out.join("set.z01")]);

        let (_, request) = crate::task_window::nested_job(&nested[0], written, false, 0, false);
        let counters = Arc::new(Counters::default());
        let updates = collect(&request, &counters);
        assert_eq!(
            std::fs::read(out.join("set/inside.txt")).unwrap(),
            b"inside",
            "{updates:?}"
        );
        assert!(
            !out.join(z01).exists() && !out.join(zip).exists(),
            "every segment is removed in place"
        );
    }

    /// The set was the run's when it was offered. A segment the person puts
    /// next to it before the job starts would be removed with it, so the job
    /// refuses the set and changes nothing.
    #[test]
    fn a_split_zip_that_gains_a_segment_before_its_job_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, last)] = split_inner();
        let archive = zip_with(dir.path(), "game.zip", &[(z01, &first), (zip, &last)]);
        let out = dir.path().join("out");
        let (nested, written) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert_eq!(nested, [out.join("set.z01")]);
        let theirs: &[u8] = b"the person's own second segment";
        std::fs::write(out.join("set.z02"), theirs).unwrap();

        let (_, request) = crate::task_window::nested_job(&nested[0], written, false, 0, false);
        let counters = Arc::new(Counters::default());
        let updates = collect(&request, &counters);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert!(updates[0].contains("no longer an archive"), "{updates:?}");
        assert_files(&out, &[(z01, &first), ("set.z02", theirs), (zip, &last)]);
        assert!(!out.join("set").exists(), "nothing was extracted");
    }

    /// A segment the person had, kept in place of the run's copy, would be
    /// removed with the set, so the set is not offered.
    #[test]
    fn a_split_zip_with_a_kept_segment_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, last)] = split_inner();
        let archive = zip_with(dir.path(), "game.zip", &[(z01, &first), (zip, &last)]);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let mut theirs = last.clone();
        theirs.extend_from_slice(b"the person's copy");
        std::fs::write(out.join(zip), &theirs).unwrap();

        let (nested, _) = offered(&extract(&archive, Some(out.clone()), false), true);
        assert!(nested.is_empty(), "the person's segment is not offered");
        assert_files(&out, &[(z01, &first), (zip, &theirs)]);
    }

    /// A `.zip` the run wrote that is a ZIP on its own still names the set
    /// of the person's `.z01` next to it, which is not offered.
    #[test]
    fn a_split_zip_whose_first_segment_is_the_persons_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, _)] = split_inner();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join(z01), &first).unwrap();
        let inner = inner_zip();
        let archive = zip_with(dir.path(), "game.zip", &[(zip, &inner)]);

        let (nested, _) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert!(nested.is_empty(), "the person's set is not offered");
        assert_files(&out, &[(z01, &first), (zip, &inner)]);
    }

    /// The person's own `.z02` between the run's `.z01` and `.zip` makes the
    /// set partly theirs, so it is not offered.
    #[test]
    fn a_split_zip_with_the_persons_middle_segment_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, last)] = split_inner();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let theirs: &[u8] = b"the person's own second segment";
        std::fs::write(out.join("set.z02"), theirs).unwrap();
        let archive = zip_with(dir.path(), "game.zip", &[(z01, &first), (zip, &last)]);

        let (nested, _) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert!(
            nested.is_empty(),
            "a set partly the person's is not offered"
        );
        assert_files(&out, &[(z01, &first), ("set.z02", theirs), (zip, &last)]);
    }

    /// `.z01`, `.z03` and `.zip` are a set with a segment missing, not a set
    /// of three, so it is not offered.
    #[test]
    fn a_split_zip_missing_a_middle_segment_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, last)] = split_inner();
        let third: &[u8] = b"the third segment";
        let archive = zip_with(
            dir.path(),
            "game.zip",
            &[(z01, &first), ("set.z03", third), (zip, &last)],
        );
        let out = dir.path().join("out");
        let (nested, _) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert!(nested.is_empty(), "a set with a hole is not offered");
        assert_files(&out, &[(z01, &first), ("set.z03", third), (zip, &last)]);
    }

    /// A `.z01` without its `.zip`, which holds the index, is no set.
    #[test]
    fn a_split_zip_first_segment_alone_is_not_offered_inside() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), _] = split_inner();
        let archive = zip_with(dir.path(), "game.zip", &[(z01, &first)]);
        let out = dir.path().join("out");
        let (nested, _) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert!(nested.is_empty(), "a lone first segment is not offered");
        assert_files(&out, &[(z01, &first)]);
    }

    /// An archive with progress files next to it would resume from what they
    /// say, so neither a set nor a single archive with them is offered. An
    /// archive can't carry such files itself (it is refused), so they are
    /// already in the destination here.
    #[test]
    fn an_archive_with_progress_files_next_to_it_is_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let [(z01, first), (zip, last)] = split_inner();
        let inner = inner_zip();
        let journal: &[u8] = b"{}";
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let planted: [(&str, &[u8]); 2] =
            [("set.z01.hatchzip", journal), ("foo.zip.hatchzip", journal)];
        for (name, bytes) in planted {
            std::fs::write(out.join(name), bytes).unwrap();
        }
        let files: [(&str, &[u8]); 3] = [(z01, &first), (zip, &last), ("foo.zip", &inner)];
        let archive = zip_with(dir.path(), "game.zip", &files);
        let (nested, _) = offered(&extract(&archive, Some(out.clone()), false), false);
        assert!(nested.is_empty(), "{nested:?}");
        assert_files(&out, &files);
        assert_files(&out, &planted);
    }

    /// The file was an archive when it was offered. If it is replaced before
    /// the nested job starts, the job refuses it rather than opening the new
    /// file.
    #[test]
    fn a_nested_archive_replaced_before_it_starts_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inner.zip");
        let replaced = b"no longer an archive".to_vec();
        std::fs::write(&path, &replaced).unwrap();
        let mut request = extract(&path, Some(dir.path().join("out")), false);
        if let Request::Extract { nested, .. } = &mut request {
            *nested = Some(Arc::default());
        }
        let counters = Arc::new(Counters::default());
        let updates = collect(&request, &counters);
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert!(updates[0].contains("no longer an archive"), "{updates:?}");
        assert_eq!(std::fs::read(&path).unwrap(), replaced);
    }

    fn make_zip(dir: &Path, password: Option<&str>) -> PathBuf {
        let path = dir.join("game.zip");
        let mut w = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let mut opts = zip::write::SimpleFileOptions::default();
        if let Some(p) = password {
            opts = opts.with_aes_encryption(zip::AesMode::Aes256, p);
        }
        w.add_directory("data/", zip::write::SimpleFileOptions::default())
            .unwrap();
        for i in 0..20 {
            w.start_file(format!("data/file{i}.bin"), opts).unwrap();
            w.write_all(&vec![i as u8; 10_000 + i * 100]).unwrap();
        }
        w.finish().unwrap();
        path
    }

    fn name(u: Update) -> String {
        match u {
            Update::Checking => "checking".to_string(),
            Update::Unlocked(p) => format!("unlocked {p}"),
            Update::Planned(_) => "planned".to_string(),
            Update::NoSpace(_) => "no space".to_string(),
            Update::Verifying => "verifying".to_string(),
            Update::Working { keep: false, .. } => "working".to_string(),
            Update::Working { keep: true, .. } => "working, keeping the archive".to_string(),
            Update::Paused => "paused".to_string(),
            Update::WaitingForSpace(_) => "waiting for space".to_string(),
            Update::Extracted { keep: false, .. } => "extracted".to_string(),
            Update::Extracted { keep: true, .. } => "extracted, archive kept".to_string(),
            Update::Recovered(_) => "recovered".into(),
            Update::Tested(n) => format!("tested {n}"),
            Update::Restored {
                entries,
                kept: false,
                set_aside: 0,
                ..
            } => format!("restored {entries}"),
            Update::Restored {
                entries,
                kept: false,
                set_aside,
                ..
            } => format!("restored {entries}, {set_aside} set aside"),
            Update::Restored { kept: true, .. } => "progress discarded".to_string(),
            Update::Failed(f) if f.cancelled => "failed: cancelled".to_string(),
            Update::Failed(f) if f.appeared => "failed: appeared".to_string(),
            Update::Failed(f) => format!("failed: {}", f.message),
        }
    }

    #[test]
    fn a_paused_run_gives_the_archive_back() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let counters = Arc::new(Counters::default());
        // Paused before the first batch: the journal exists, so the archive
        // counts as half extracted.
        let request = extract(&archive, Some(dir.path().join("out")), false);
        counters.stop.store(true, Ordering::Relaxed);
        collect(&request, &counters);
        assert!(session::locate(&archive).unwrap().1.exists());

        let restore = Request::Restore {
            archive: archive.clone(),
            password: None,
        };
        assert_eq!(collect(&restore, &counters), ["checking", "restored 21"]);
        assert!(!session::locate(&archive).unwrap().1.exists());
        // A normal archive again: testing it needs no journal.
        counters.reset();
        let test = Request::Test {
            archive,
            password: None,
            names: None,
        };
        assert_eq!(
            collect(&test, &counters),
            ["checking", "verifying", "tested 21"]
        );
    }

    /// Runs `request`, answering password prompts from `answers` in order
    /// and recording whether each prompt said the last one was wrong.
    fn collect_asking(
        request: &Request,
        counters: &Arc<Counters>,
        answers: &[Option<&str>],
    ) -> (Vec<String>, Vec<bool>) {
        let seen = Mutex::new(Vec::new());
        let mut asked = Vec::new();
        let mut answers = answers.iter();
        run(
            request,
            counters,
            &|u| seen.lock().unwrap().push(name(u)),
            &mut |wrong| {
                asked.push(wrong);
                answers.next().copied().flatten().map(str::to_string)
            },
            &mut |found, _, _| panic!("asked to replace {} files", found.len()),
        );
        (seen.into_inner().unwrap(), asked)
    }

    /// Runs `request`, answering the replace prompt with `yes` and recording
    /// how many files each prompt counted.
    fn collect_replacing(
        request: &Request,
        counters: &Arc<Counters>,
        yes: bool,
    ) -> (Vec<String>, Vec<usize>) {
        let seen = Mutex::new(Vec::new());
        let mut asked = Vec::new();
        run(
            request,
            counters,
            &|u| seen.lock().unwrap().push(name(u)),
            &mut |_| None,
            &mut |found, _, _| {
                asked.push(found.len());
                yes.then(Default::default)
            },
        );
        (seen.into_inner().unwrap(), asked)
    }

    fn collect(request: &Request, counters: &Arc<Counters>) -> Vec<String> {
        let (updates, asked) = collect_asking(request, counters, &[]);
        assert!(asked.is_empty(), "a plain archive never asks");
        updates
    }

    fn extract(archive: &Path, out: Option<PathBuf>, verify_first: bool) -> Request {
        Request::Extract {
            archive: archive.to_path_buf(),
            output: out.map_or(Output::Default, Output::Named),
            keep_free: 0,
            verify_first,
            keep_archive: false,
            password: None,
            merge: false,
            here: false,
            existing: Existing::Ask,
            only: None,
            nested: None,
            selected_parts: Vec::new(),
            skip_damaged: false,
            names: None,
        }
    }

    fn keep(archive: &Path, out: Option<PathBuf>) -> Request {
        Request::Extract {
            archive: archive.to_path_buf(),
            output: out.map_or(Output::Default, Output::Named),
            keep_free: 0,
            verify_first: false,
            keep_archive: true,
            password: None,
            merge: false,
            here: false,
            existing: Existing::Ask,
            only: None,
            nested: None,
            selected_parts: Vec::new(),
            skip_damaged: false,
            names: None,
        }
    }

    /// Keeping the archive goes through the same steps, pauses and resumes
    /// the same way, and leaves the archive exactly as it was.
    #[test]
    fn a_kept_archive_pauses_resumes_and_stays_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let before = std::fs::read(&archive).unwrap();
        let out = dir.path().join("out");
        let counters = Arc::new(Counters::default());

        counters.stop.store(true, Ordering::Relaxed);
        assert_eq!(
            collect(&keep(&archive, Some(out.clone())), &counters),
            [
                "checking",
                "planned",
                "working, keeping the archive",
                "paused"
            ]
        );
        assert!(session::locate(&archive).unwrap().1.exists());

        // Resumed without asking to keep it: the journal decides.
        counters.reset();
        assert_eq!(
            collect(&extract(&archive, None, false), &counters),
            [
                "checking",
                "planned",
                "working, keeping the archive",
                "extracted, archive kept"
            ]
        );
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert_eq!(counters.archive.load(Ordering::Relaxed), 0);
        assert_eq!(std::fs::read_dir(out.join("data")).unwrap().count(), 20);
        assert!(!session::locate(&archive).unwrap().1.exists());
    }

    /// An extraction that a command line run allowed to go past damaged
    /// entries is finished here like any other: this window shows the list
    /// of what was damaged, and with none met it ends as an ordinary run.
    #[test]
    fn an_extraction_that_goes_past_damage_is_finished_here() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let out = dir.path().join("out");
        let counters = Arc::new(Counters::default());

        counters.stop.store(true, Ordering::Relaxed);
        let paused = collect(&keep(&archive, Some(out.clone())), &counters);
        assert_eq!(paused.last().map(String::as_str), Some("paused"));
        let (primary, paths) = session::locate(&archive).unwrap();
        {
            let reads = Arc::default();
            let opened = session::open(&primary, &paths, Output::Default, None, true, None, &reads);
            let State::Resume(mut job, mut journal) = opened.unwrap() else {
                panic!("a paused extraction resumes");
            };
            session::skip_damaged(&mut job, &mut journal, &paths).unwrap();
        }

        counters.reset();
        let updates = collect(&extract(&archive, None, false), &counters);
        assert_eq!(
            updates.last().map(String::as_str),
            Some("extracted, archive kept"),
            "{updates:?}"
        );
        assert!(!paths.exists());
    }

    /// A stored entry with one flipped byte, which fails its checksum.
    fn make_damaged_zip(dir: &Path) -> PathBuf {
        let path = dir.join("game.zip");
        let mut w = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..20 {
            w.start_file(format!("data/file{i}.bin"), opts).unwrap();
            w.write_all(&vec![i as u8; 10_000 + i * 100]).unwrap();
        }
        w.finish().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let run = vec![7u8; 200];
        let at = bytes.windows(200).position(|w| w == run).unwrap();
        bytes[at + 100] ^= 0xff;
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// A run that meets a damaged entry stops and offers to go past it. The
    /// offered run saves what decoded as NAME.damaged, extracts the rest,
    /// and reports the entry with the list's place in the output folder.
    #[test]
    fn a_damaged_entry_is_offered_and_then_gone_past() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_damaged_zip(dir.path());
        let out = dir.path().join("out");
        let counters = Arc::new(Counters::default());
        let mut request = extract(&archive, Some(out.clone()), false);

        let seen = Mutex::new(Vec::new());
        let go = |request: &Request, counters: &Arc<Counters>| {
            seen.lock().unwrap().clear();
            run(
                request,
                counters,
                &|u| seen.lock().unwrap().push(u),
                &mut |_| None,
                &mut |_, _, _| None,
            );
        };
        go(&request, &counters);
        let stopped = seen.lock().unwrap().pop();
        let Some(Update::Failed(f)) = stopped else {
            panic!("the run stops at the damaged entry");
        };
        assert!(f.damaged && f.resumable, "{}", f.message);
        assert!(!out.join("data/file7.bin.damaged").exists());

        assert!(request.set_skip_damaged());
        counters.reset();
        go(&request, &counters);
        let done = seen.lock().unwrap().pop();
        let Some(Update::Extracted {
            damaged,
            list,
            nested,
            written,
            ..
        }) = done
        else {
            panic!("the run goes past the damaged entry");
        };
        // Nothing is at the damaged entry's own path, so the files the run
        // wrote, which each nested archive is checked against, leave it out.
        assert!(written.contains(&out.join("data/file6.bin")));
        assert!(!written.contains(&out.join("data/file7.bin")));
        assert!(nested.is_empty());
        let [entry] = &damaged[..] else {
            panic!("{damaged:?}");
        };
        assert_eq!(entry.path, Path::new("data/file7.bin"));
        assert_eq!(list, Some(out.join(engine::DAMAGED_LIST)));
        assert!(out.join("data/file7.bin.damaged").exists());
        assert!(!out.join("data/file7.bin").exists());
        assert!(out.join("data/file6.bin").exists());
        assert!(!session::locate(&archive).unwrap().1.exists());
    }

    /// A restore of an extraction that went past damage is not done here,
    /// where it would end as an ordinary one without a word about the
    /// damaged entries: it fails with a message that names `hatchzip restore`, and stays as it
    /// was.
    #[test]
    fn an_extraction_that_goes_past_damage_is_restored_from_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let counters = Arc::new(Counters::default());

        counters.stop.store(true, Ordering::Relaxed);
        let paused = collect(&extract(&archive, None, false), &counters);
        assert_eq!(paused.last().map(String::as_str), Some("paused"));
        let (primary, paths) = session::locate(&archive).unwrap();
        {
            let reads = Arc::default();
            let opened = session::open(&primary, &paths, Output::Default, None, true, None, &reads);
            let State::Resume(mut job, mut journal) = opened.unwrap() else {
                panic!("a paused extraction resumes");
            };
            session::skip_damaged(&mut job, &mut journal, &paths).unwrap();
        }
        let before = std::fs::read(&archive).unwrap();
        let journal_before = std::fs::read(&paths.journal).unwrap();

        counters.reset();
        let restore = Request::Restore {
            archive: archive.clone(),
            password: None,
        };
        let updates = collect(&restore, &counters);
        let [checking, failed] = &updates[..] else {
            panic!("{updates:?}");
        };
        assert_eq!(checking, "checking");
        assert!(
            failed.starts_with("failed: ")
                && failed.contains("--skip-damaged")
                && failed.contains("hatchzip restore"),
            "{failed}"
        );
        assert!(!updates.iter().any(|u| u.starts_with("restored")));
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert_eq!(std::fs::read(&paths.journal).unwrap(), journal_before);
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.skip_damaged);
    }

    /// Restoring an encrypted archive asks for its password when a file it
    /// would remove came from an encrypted entry, again when it is wrong,
    /// and leaves a file that is not the archive's copy where it is.
    #[test]
    fn restoring_an_encrypted_archive_asks_for_its_password() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), Some("hunter2"));
        let out = dir.path().join("out");
        let counters = Arc::new(Counters::default());
        let mut request = extract(&archive, Some(out.clone()), false);
        request.set_password("hunter2".into());
        counters.stop.store(true, Ordering::Relaxed);
        collect(&request, &counters);
        assert!(session::locate(&archive).unwrap().1.exists());
        // Where an entry the run had not extracted yet goes.
        std::fs::create_dir_all(out.join("data")).unwrap();
        std::fs::write(out.join("data/file19.bin"), b"mine").unwrap();

        counters.reset();
        let restore = Request::Restore {
            archive: archive.clone(),
            password: None,
        };
        let (updates, asked) =
            collect_asking(&restore, &counters, &[Some("wrong"), Some("hunter2")]);
        assert_eq!(asked, [false, true]);
        assert_eq!(updates, ["checking", "unlocked hunter2", "restored 21"]);
        assert_eq!(std::fs::read(out.join("data/file19.bin")).unwrap(), b"mine");
        assert!(!session::locate(&archive).unwrap().1.exists());
    }

    /// Paused while keeping the archive, then stopped for good: nothing to
    /// rebuild, only the progress goes.
    #[test]
    fn giving_up_on_a_kept_archive_discards_the_progress() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let before = std::fs::read(&archive).unwrap();
        let counters = Arc::new(Counters::default());
        counters.stop.store(true, Ordering::Relaxed);
        collect(&keep(&archive, Some(dir.path().join("out"))), &counters);

        let restore = Request::Restore {
            archive: archive.clone(),
            password: None,
        };
        assert_eq!(
            collect(&restore, &counters),
            ["checking", "progress discarded"]
        );
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert!(!session::locate(&archive).unwrap().1.exists());
    }

    #[test]
    fn test_then_extract_a_real_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let counters = Arc::new(Counters::default());

        let updates = collect(
            &Request::Test {
                archive: archive.clone(),
                password: None,
                names: None,
            },
            &counters,
        );
        assert_eq!(updates, ["checking", "verifying", "tested 21"]);
        assert_eq!(
            counters.done.load(Ordering::Relaxed),
            counters.total.load(Ordering::Relaxed)
        );

        counters.reset();
        let out = dir.path().join("out");
        let updates = collect(&extract(&archive, Some(out.clone()), true), &counters);
        assert_eq!(
            updates,
            ["checking", "planned", "verifying", "working", "extracted"]
        );
        assert!(!archive.exists());
        assert_eq!(
            std::fs::read(out.join("data/file3.bin")).unwrap(),
            vec![3u8; 10_300]
        );
        assert_eq!(
            counters.done.load(Ordering::Relaxed),
            counters.total.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn extracts_next_to_other_files_and_over_them_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        std::fs::write(dir.path().join("notes.txt"), b"mine").unwrap();
        let counters = Arc::new(Counters::default());
        // The folder holds the archive and a file of its own: extract here.
        let here = extract(&archive, Some(dir.path().to_path_buf()), false);
        assert_eq!(
            collect(&here, &counters),
            ["checking", "planned", "working", "extracted"]
        );
        assert_eq!(
            std::fs::read(dir.path().join("notes.txt")).unwrap(),
            b"mine"
        );
        assert!(dir.path().join("data/file19.bin").exists());

        // Again, now every file would land on one that is there: asked once,
        // with the real count, and a no changes nothing.
        std::fs::write(dir.path().join("data/file3.bin"), b"old").unwrap();
        let again = make_zip(dir.path(), None);
        let request = extract(&again, Some(dir.path().to_path_buf()), false);
        counters.reset();
        let (updates, asked) = collect_replacing(&request, &counters, false);
        assert_eq!(asked, [20]);
        assert_eq!(updates, ["checking", "failed: cancelled"]);
        assert!(again.exists(), "a refused run leaves the archive alone");
        assert_eq!(
            std::fs::read(dir.path().join("data/file3.bin")).unwrap(),
            b"old"
        );

        counters.reset();
        let (updates, asked) = collect_replacing(&request, &counters, true);
        assert_eq!(asked, [20]);
        assert_eq!(updates, ["checking", "planned", "working", "extracted"]);
        assert!(!again.exists());
        assert_eq!(
            std::fs::read(dir.path().join("data/file3.bin")).unwrap(),
            vec![3u8; 10_300]
        );
        assert!(!hatchzip_core::replace::folder(dir.path()).exists());
    }

    /// "When a file already exists" set to Replace, Skip or Keep both answers
    /// for every file without asking, as `--replace`, `--skip-existing` and
    /// `--keep-both` do.
    #[test]
    fn existing_files_are_replaced_or_kept_without_asking_when_set() {
        for existing in [Existing::Replace, Existing::Skip, Existing::KeepBoth] {
            let dir = tempfile::tempdir().unwrap();
            let archive = make_zip(dir.path(), None);
            let out = dir.path().join("out");
            std::fs::create_dir_all(out.join("data")).unwrap();
            std::fs::write(out.join("data/file3.bin"), b"old").unwrap();
            let mut request = extract(&archive, Some(out.clone()), false);
            if let Request::Extract { existing: e, .. } = &mut request {
                *e = existing;
            }
            let counters = Arc::new(Counters::default());
            let (updates, asked) = collect_replacing(&request, &counters, false);
            assert!(asked.is_empty(), "{existing:?} never asks");
            assert_eq!(updates, ["checking", "planned", "working", "extracted"]);
            let kept = std::fs::read(out.join("data/file3.bin")).unwrap();
            match existing {
                Existing::Skip | Existing::KeepBoth => assert_eq!(kept, b"old"),
                _ => assert_eq!(kept, vec![3u8; 10_300]),
            }
            assert_eq!(
                out.join("data/file3 (2).bin").exists(),
                existing == Existing::KeepBoth
            );
            if existing == Existing::KeepBoth {
                assert_eq!(
                    std::fs::read(out.join("data/file3 (2).bin")).unwrap(),
                    vec![3u8; 10_300]
                );
            }
            assert!(out.join("data/file19.bin").exists());
            assert!(!hatchzip_core::replace::folder(&out).exists());
        }
    }

    /// A file created while the replace prompt is open was never offered. It
    /// must be refused, not moved aside and deleted with no choice covering
    /// it.
    #[test]
    fn a_file_that_appears_while_the_prompt_is_open_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let out = dir.path().join("out");
        std::fs::create_dir_all(out.join("data")).unwrap();
        std::fs::write(out.join("data/file3.bin"), b"old").unwrap();
        let request = extract(&archive, Some(out.clone()), false);
        let counters = Arc::new(Counters::default());
        let seen = Mutex::new(Vec::new());
        let mut asked = 0;
        run(
            &request,
            &counters,
            &|u| seen.lock().unwrap().push(name(u)),
            &mut |_| None,
            &mut |found, _, _| {
                asked += found.len();
                std::fs::write(out.join("data/file4.bin"), b"new").unwrap();
                Some(Default::default())
            },
        );
        assert_eq!(asked, 1);
        assert_eq!(
            seen.into_inner().unwrap(),
            ["checking", "planned", "failed: appeared"]
        );
        assert_eq!(std::fs::read(out.join("data/file3.bin")).unwrap(), b"old");
        assert_eq!(std::fs::read(out.join("data/file4.bin")).unwrap(), b"new");
        assert!(archive.exists(), "nothing was extracted");
        assert!(
            !session::locate(&archive).unwrap().1.exists(),
            "no journal was written"
        );
        assert!(!hatchzip_core::replace::folder(&out).exists());
    }

    #[test]
    fn a_changed_queued_member_stops_the_merge_before_the_first_job() {
        let dir = tempfile::tempdir().unwrap();
        let a = zip_with(dir.path(), "a.zip", &[("first", b"first")]);
        let b = zip_with(dir.path(), "b.zip", &[("last", b"last")]);
        let out = dir.path().join("out");
        let set = [a.clone(), b.clone()];
        session::prepare_merge_set(&set, &Output::Named(out.clone())).unwrap();
        std::fs::rename(&b, dir.path().join("original")).unwrap();
        zip_with(dir.path(), "b.zip", &[("other", b"other")]);
        let mut request = extract(&a, Some(out.clone()), false);
        if let Request::Extract { merge, .. } = &mut request {
            *merge = true;
        }
        let seen = Mutex::new(Vec::new());
        run_queued(
            &request,
            &set,
            &Arc::new(Counters::default()),
            &|u| {
                seen.lock().unwrap().push(matches!(
                    u,
                    Update::Failed(Failure {
                        merge_problem: Some(session::MergeProblem::Changed { archive, .. }),
                        ..
                    }) if archive == b
                ))
            },
            &mut |_| None,
            &mut |_, _, _| None,
        );
        assert_eq!(seen.into_inner().unwrap(), [true]);
        assert!(a.exists() && b.exists() && !out.exists());
    }

    #[test]
    fn reopening_a_single_zip_resumes_in_the_set_folder() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("takeout-002.zip");
        std::fs::rename(make_zip(dir.path(), None), &archive).unwrap();
        let out = dir.path().join("takeout");
        std::fs::create_dir_all(out.join("data")).unwrap();
        std::fs::write(out.join("data/file7.bin"), b"old").unwrap();
        let mut request = extract(&archive, Some(out.clone()), false);
        if let Request::Extract { merge, .. } = &mut request {
            *merge = true;
        }
        let counters = Arc::new(Counters::default());
        counters.stop.store(true, Ordering::Relaxed);
        assert_eq!(collect(&request, &counters).last().unwrap(), "paused");
        counters.reset();
        let (_, single) = crate::task_window::job_for(
            &crate::args::TaskKind::ExtractTo,
            &archive,
            false,
            &Default::default(),
        );
        assert_eq!(collect(&single, &counters).last().unwrap(), "extracted");
        assert_eq!(std::fs::read(out.join("data/file7.bin")).unwrap(), b"old");
        assert!(out.join("data/file7 (2).bin").exists());
        assert!(!dir.path().join("takeout-002").exists());
    }

    /// Paused after the files were moved aside, then stopped for good: they
    /// go back, and the resumed run is not asked again.
    #[test]
    fn a_paused_replacing_run_resumes_without_asking_or_gives_the_files_back() {
        for give_back in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let archive = make_zip(dir.path(), None);
            let out = dir.path().join("out");
            std::fs::create_dir_all(out.join("data")).unwrap();
            std::fs::write(out.join("data/file7.bin"), b"old").unwrap();
            let request = extract(&archive, Some(out.clone()), false);
            let counters = Arc::new(Counters::default());

            counters.stop.store(true, Ordering::Relaxed);
            let (updates, asked) = collect_replacing(&request, &counters, true);
            assert_eq!(asked, [1]);
            assert_eq!(updates, ["checking", "planned", "working", "paused"]);
            assert!(!out.join("data/file7.bin").exists(), "moved aside");

            counters.reset();
            if give_back {
                let restore = Request::Restore {
                    archive,
                    password: None,
                };
                assert_eq!(collect(&restore, &counters), ["checking", "restored 21"]);
                assert_eq!(std::fs::read(out.join("data/file7.bin")).unwrap(), b"old");
            } else {
                let (updates, asked) = collect_replacing(&request, &counters, false);
                assert!(asked.is_empty(), "the journal decides");
                assert_eq!(updates, ["checking", "planned", "working", "extracted"]);
                assert_eq!(
                    std::fs::read(out.join("data/file7.bin")).unwrap(),
                    vec![7u8; 10_700]
                );
            }
            assert!(!hatchzip_core::replace::folder(&out).exists());
        }
    }

    #[test]
    fn a_stop_before_the_first_batch_pauses_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let out = dir.path().join("out");
        let counters = Arc::new(Counters::default());
        let request = extract(&archive, Some(out.clone()), false);

        counters.stop.store(true, Ordering::Relaxed);
        assert_eq!(
            collect(&request, &counters),
            ["checking", "planned", "working", "paused"]
        );
        // Paused before anything was truncated: the journal is there to
        // continue from.
        assert!(archive.exists());
        assert!(session::locate(&archive).unwrap().1.exists());

        counters.reset();
        assert_eq!(
            collect(&request, &counters),
            ["checking", "planned", "working", "extracted"]
        );
        assert!(!archive.exists());
        assert_eq!(std::fs::read_dir(out.join("data")).unwrap().count(), 20);
    }

    /// A stored ZIP of files named by these raw bytes, without the UTF-8
    /// flag.
    fn legacy_zip(path: &Path, names: &[&[u8]]) {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for name in names {
            let offset = out.len() as u32;
            let mut fixed = Vec::new();
            for v in [20u16, 0, 0, 0, 0x21] {
                fixed.extend_from_slice(&v.to_le_bytes());
            }
            fixed.extend_from_slice(&crc32fast::hash(name).to_le_bytes());
            fixed.extend_from_slice(&(name.len() as u32).to_le_bytes());
            fixed.extend_from_slice(&(name.len() as u32).to_le_bytes());
            fixed.extend_from_slice(&(name.len() as u16).to_le_bytes());
            fixed.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&fixed);
            out.extend_from_slice(name);
            out.extend_from_slice(name);
            central.extend_from_slice(b"PK\x01\x02\x14\0");
            central.extend_from_slice(&fixed);
            central.extend_from_slice(&[0; 6]);
            central.extend_from_slice(&0x20u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name);
        }
        let start = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&(names.len() as u16).to_le_bytes());
        out.extend_from_slice(&(names.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(path, out).unwrap();
    }

    /// A test reads the names as the window shows them. Read as Shift JIS,
    /// where a lone 0xFF or 0xFE is no character, these two names are the
    /// same, which is refused; as detected, they test fine.
    #[test]
    fn a_test_reads_names_in_the_encoding_given() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("clash.zip");
        legacy_zip(&archive, &[b"\xff.txt", b"\xfe.txt"]);
        let counters = Arc::new(Counters::default());
        let test = |names| Request::Test {
            archive: archive.clone(),
            password: None,
            names,
        };
        assert_eq!(collect(&test(None), &counters).last().unwrap(), "tested 2");
        let refused = collect(&test(Some(NameEncoding::Cp932)), &counters);
        assert!(
            refused.last().unwrap().contains("more than once"),
            "{refused:?}"
        );
    }

    /// The same for a test of parts picked from several folders: the names
    /// are read as the window shows them there too.
    #[test]
    fn a_test_of_picked_parts_reads_names_in_the_encoding_given() {
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.zip");
        legacy_zip(&whole, &[b"\xff.txt", b"\xfe.txt"]);
        let bytes = std::fs::read(&whole).unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let half = bytes.len() / 2;
        std::fs::write(a.join("clash.zip.001"), &bytes[..half]).unwrap();
        std::fs::write(b.join("clash.zip.002"), &bytes[half..]).unwrap();
        let counters = Arc::new(Counters::default());
        let test = |names| Request::TestParts {
            archive: a.join("clash.zip.001"),
            selected: vec![b.join("clash.zip.002")],
            password: None,
            names,
        };
        assert_eq!(collect(&test(None), &counters).last().unwrap(), "tested 2");
        let refused = collect(&test(Some(NameEncoding::Cp932)), &counters);
        assert!(
            refused.last().unwrap().contains("more than once"),
            "{refused:?}"
        );
    }

    #[test]
    fn not_enough_space_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), None);
        let counters = Arc::new(Counters::default());
        let request = Request::Extract {
            archive: archive.clone(),
            output: Output::Default,
            keep_free: u64::MAX / 4,
            verify_first: false,
            keep_archive: false,
            password: None,
            merge: false,
            here: false,
            existing: Existing::Ask,
            only: None,
            nested: None,
            selected_parts: Vec::new(),
            skip_damaged: false,
            names: None,
        };
        assert_eq!(collect(&request, &counters), ["checking", "no space"]);
        assert!(!session::locate(&archive).unwrap().1.exists());
    }

    #[test]
    fn failures_say_what_happened() {
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("notes.zip");
        std::fs::write(&bogus, b"not an archive").unwrap();
        let counters = Arc::new(Counters::default());
        let request = Request::Test {
            archive: bogus,
            password: None,
            names: None,
        };
        let updates = collect(&request, &counters);
        assert_eq!(updates.len(), 2);
        assert!(updates[1].starts_with("failed: "), "{updates:?}");
    }

    #[test]
    fn asks_for_a_password_until_it_is_right() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), Some("hunter2"));
        let counters = Arc::new(Counters::default());
        let test = Request::Test {
            archive: archive.clone(),
            password: None,
            names: None,
        };
        let (updates, asked) = collect_asking(&test, &counters, &[Some("nope"), Some("hunter2")]);
        assert_eq!(asked, [false, true], "first needed, then wrong");
        assert_eq!(
            updates,
            ["checking", "unlocked hunter2", "verifying", "tested 21"]
        );

        // Closing the prompt gives up without touching anything.
        let mut request = extract(&archive, Some(dir.path().join("out")), false);
        let (updates, _) = collect_asking(&request, &counters, &[None]);
        assert_eq!(updates, ["checking", "failed: cancelled"]);
        assert!(archive.exists());

        // A remembered password isn't asked for again.
        request.set_password("hunter2".into());
        counters.reset();
        let (updates, asked) = collect_asking(&request, &counters, &[]);
        assert!(asked.is_empty());
        assert_eq!(updates, ["checking", "planned", "working", "extracted"]);
        assert_eq!(
            std::fs::read(dir.path().join("out/data/file7.bin")).unwrap(),
            vec![7u8; 10_700]
        );
    }
}
