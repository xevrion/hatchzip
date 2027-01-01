//! The life of one run as the windows show it: checking, working, paused,
//! done or failed. Both windows drive the same state, so they never disagree
//! about what a button does.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use hatchzip_core::human;
use hatchzip_core::journal::DamagedEntry;

use crate::text::{Rate, count, plan_view, reading_text};
use crate::work::{Counters, Update, Written};
use crate::{Phase, PlanView, TaskView};

/// Where this archive sits when several were queued from one right-click.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Queue {
    #[default]
    Single,
    Of {
        at: usize,
        of: usize,
    },
    All {
        of: usize,
    },
    /// The queue ended with some archives not completed: they failed, were
    /// refused, or still wait to be resumed.
    Ended {
        done: usize,
        of: usize,
        stopped: Vec<String>,
    },
    Waiting {
        at: usize,
        of: usize,
        left: usize,
        /// The archives after this one, by name: what a stop leaves out.
        rest: Vec<String>,
    },
}

/// What a restore ended with, kept so the window can say it again in
/// another language.
#[derive(Clone, Debug)]
pub struct RestoreResult {
    pub entries: usize,
    pub output: PathBuf,
    pub kept: bool,
    /// See [`crate::work::Update::Restored`].
    pub nothing_extracted: bool,
    pub set_aside: usize,
    /// Files left as they are, relative to `output`: see
    /// [`crate::work::Update::Restored`].
    pub changed: Vec<PathBuf>,
    pub unchecked: Vec<PathBuf>,
}

pub struct Task {
    pub view: TaskView,
    pub plan: PlanView,
    /// The "Required / Available" line, kept from the plan until a run
    /// starts or is given back. `None` hides it.
    pub space: Option<(String, String)>,
    pub output: Option<PathBuf>,
    pub activity: hatchzip_core::engine::Activity,
    pub progress_bytes: Option<(u64, u64)>,
    pub remaining_archive_bytes: Option<u64>,
    pub original: u64,
    pub available: Option<u64>,
    pub combine_space: bool,
    pub reading_percent: Option<i32>,
    pub tested_entries: Option<usize>,
    pub rate_estimate: Option<(u64, u64)>,
    pub restore_result: Option<RestoreResult>,
    pub resumable_failure: Option<String>,
    /// What the finished run could not do, shown after its result.
    pub warning: Option<String>,
    /// Archives among the files the run left, to offer extracting next.
    pub nested: Vec<PathBuf>,
    /// The run resumed, so `nested` covers only the entries it still had.
    pub nested_partial: bool,
    /// The files the run wrote, which each job for `nested` checks its
    /// archive against again.
    pub written: Written,
    pub recovery: Option<crate::recovery::Report>,
    /// The entries a run that went past damage saved as far as they
    /// decoded, and where the list of them was left.
    pub damaged: Vec<DamagedEntry>,
    pub damaged_list: Option<PathBuf>,
    /// The person closed the password or replace prompt, so the run never
    /// started.
    pub cancelled: bool,
    /// Files appeared in the destination after HatchZip listed them, so the
    /// run refused instead of replacing one nobody chose for. The window has
    /// its own translated sentence.
    pub appeared: bool,
    pub merge_problem: Option<hatchzip_core::session::MergeProblem>,
    /// The part of a split set that holds the damaged data the run stopped
    /// at, where it lies in one part.
    pub damaged_part: Option<String>,
    /// The reserve the no-space state offers to go on with, when lowering it
    /// would fit. The window shows it in the button.
    pub lower_reserve: Option<u64>,
    /// Where this one sits among several, for "Archive 2 of 3".
    pub queue: Queue,
    /// Bytes of archive the finished run freed.
    pub freed: u64,
    /// How much more has to be free before a run that filled the disk goes
    /// on, while it waits.
    pub space_missing: u64,
    /// The window chose to show the support line under the result.
    pub thanks: bool,
    /// The run read the whole archive before extracting, so the bar goes
    /// through twice and each pass is named (issue #154).
    pub checked_first: bool,
    name: String,
    is_test: bool,
    restoring: bool,
    /// The last failure left a journal, so the archive is partly out.
    resumable: bool,
    /// The extraction keeps the archive: nothing to count down, nothing to
    /// restore.
    keep: bool,
    /// Only the entries chosen in the tree are extracted.
    selected: bool,
    rate: Rate,
    /// When the current check began, as the ticks saw it.
    checking_since: Option<Instant>,
}

const CHECKING: &str = "Checking disk space…";

/// Opening reads through the archive; a read this short doesn't need a
/// number.
const READING_AFTER: Duration = Duration::from_millis(500);

impl Task {
    /// Stopping for good: the archive goes back to normal, holding what
    /// wasn't extracted.
    pub fn restore(name: &str) -> Self {
        let mut task = Self::new(false, name);
        task.restoring = true;
        task.view.detail =
            "Converting it back to a standard archive. Extracted files are kept.".into();
        task.view.heading = task.heading().into();
        task
    }

    /// `keep` is what was asked for; a half-extracted archive goes on the
    /// way it started, which the run reports once it is working.
    pub fn extract(name: &str, output: Option<&Path>, keep: bool) -> Self {
        let mut task = Self::new(false, name);
        task.keep = keep;
        if let Some(o) = output {
            task.set_output(o);
        }
        task
    }

    /// An extraction of the entries chosen in the tree, which always keeps
    /// the archive.
    pub fn selecting(mut self) -> Self {
        self.selected = true;
        self.keep = true;
        self
    }

    pub fn extracts_selection(&self) -> bool {
        self.selected
    }

    pub fn test(name: &str) -> Self {
        let mut task = Self::new(true, name);
        task.view.detail = "Verifying every entry. No files are written.".into();
        task
    }

    fn new(is_test: bool, name: &str) -> Self {
        let mut task = Self {
            view: TaskView {
                phase: Phase::Checking,
                is_test,
                busy: CHECKING.into(),
                ..Default::default()
            },
            plan: PlanView::default(),
            space: None,
            output: None,
            activity: Default::default(),
            progress_bytes: None,
            remaining_archive_bytes: None,
            original: 0,
            available: None,
            combine_space: false,
            reading_percent: None,
            tested_entries: None,
            rate_estimate: None,
            restore_result: None,
            resumable_failure: None,
            warning: None,
            nested: Vec::new(),
            nested_partial: false,
            written: Written::default(),
            damaged: Vec::new(),
            damaged_list: None,
            cancelled: false,
            appeared: false,
            recovery: None,
            merge_problem: None,
            damaged_part: None,
            lower_reserve: None,
            queue: Queue::Single,
            freed: 0,
            space_missing: 0,
            thanks: false,
            checked_first: false,
            name: name.to_string(),
            is_test,
            restoring: false,
            resumable: false,
            keep: false,
            selected: false,
            rate: Rate::default(),
            checking_since: None,
        };
        task.view.heading = task.heading().into();
        task
    }

    /// The archive's name, as the prompts and headings show it.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_restoring(&self) -> bool {
        self.restoring
    }

    /// Whether the current run keeps the archive, as the engine reported: a
    /// resumed run goes on the way its journal started.
    pub fn keeps_archive(&self) -> bool {
        self.keep
    }

    pub fn waiting_for_disk(&self) -> bool {
        self.rate.per_second().is_some_and(|r| r < 1.0)
    }

    fn heading(&self) -> String {
        let n = &self.name;
        if self.restoring {
            return match self.view.phase {
                Phase::Done => "Restore complete".to_string(),
                Phase::Failed => "Restore failed".to_string(),
                _ => format!("Restoring {n}"),
            };
        }
        match (self.is_test, self.view.phase) {
            (true, Phase::Done) => "Test complete".to_string(),
            (true, Phase::Failed) => "Test failed".to_string(),
            (true, _) => format!("Testing {n}"),
            (false, Phase::Done) => "Extraction complete".to_string(),
            (false, Phase::Paused) => "Extraction paused".to_string(),
            (false, Phase::Failed) => "Extraction failed".to_string(),
            (false, Phase::NoSpace) => "Insufficient disk space".to_string(),
            (false, _) => format!("Extracting {n}"),
        }
    }

    pub(crate) fn set_output(&mut self, output: &Path) {
        self.view.detail = format!("Destination: {}", output.display()).into();
        self.output = Some(output.to_path_buf());
    }

    /// While this is true a worker thread owns the archive.
    pub fn running(&self) -> bool {
        matches!(
            self.view.phase,
            Phase::Checking
                | Phase::Verifying
                | Phase::Working
                | Phase::Pausing
                | Phase::WaitingSpace
        )
    }

    /// An extraction that finished. A test's or a restore's result is what
    /// the person is waiting to read, so neither counts.
    pub fn extracted(&self) -> bool {
        !self.view.recovering && !self.is_test && !self.restoring && self.view.phase == Phase::Done
    }

    /// Only a run that is writing, or waiting for space to write, can
    /// pause; checking and testing only read, so closing the window is how
    /// to stop those.
    pub fn request_pause(&mut self) -> bool {
        if self.view.recovering && self.view.phase == Phase::Checking {
            self.view.cancelling = true;
            return true;
        }
        if !matches!(self.view.phase, Phase::Working | Phase::WaitingSpace) {
            return false;
        }
        self.view.phase = Phase::Pausing;
        self.view.message = "Pausing after the current batch…".into();
        true
    }

    pub fn apply(&mut self, update: Update) {
        // The wait reports once more after a pause was asked for; going back
        // to waiting would offer Pause again.
        if matches!(update, Update::WaitingForSpace(_))
            && matches!(self.view.phase, Phase::Pausing | Phase::Paused)
        {
            return;
        }
        let v = &mut self.view;
        v.message = "".into();
        v.can_retry = false;
        v.damaged_offer = false;
        v.recoverable = false;
        v.can_open_folder = false;
        v.lower_reserve = false;
        v.reserve_amount = "".into();
        self.lower_reserve = None;
        match update {
            Update::Checking => {
                v.phase = Phase::Checking;
                v.busy = CHECKING.into();
                self.checking_since = None;
                self.progress_bytes = None;
                self.remaining_archive_bytes = None;
                self.original = 0;
                self.available = None;
                self.combine_space = false;
                self.reading_percent = None;
                self.tested_entries = None;
                self.rate_estimate = None;
                self.restore_result = None;
                self.resumable_failure = None;
                self.warning = None;
                self.space = None;
                self.nested = Vec::new();
                self.nested_partial = false;
                self.written = Written::default();
                self.damaged = Vec::new();
                self.damaged_list = None;
                self.cancelled = false;
                // A retry starts over: the refusal belongs to the run that
                // stopped, not to this one or its result.
                self.appeared = false;
                self.merge_problem = None;
                self.damaged_part = None;
                self.checked_first = false;
                v.fraction = 0.0;
                v.amounts = "".into();
                v.rate = "".into();
                v.archive_left = "".into();
            }
            // The runner keeps the password; nothing to show.
            Update::Unlocked(_) => {}
            Update::Planned(plan) => {
                self.combine_space = plan.reclaims;
                self.plan = plan_view(&plan);
                self.space = Some((self.plan.needed.to_string(), self.plan.free.to_string()));
            }
            Update::NoSpace(plan) => {
                self.plan = plan_view(&plan);
                // The space panel carries the shortfall; a second heading
                // with the same numbers would only repeat it.
                self.space = None;
                v.phase = Phase::NoSpace;
                // The verdict is shown from the plan itself, where it can be
                // translated; nothing left for the message.
                v.can_retry = true;
                // The reserve is the only thing in the way: offer the largest
                // one that still fits, in round numbers a person would type.
                if !self.is_test && plan.free >= plan.needed {
                    const STEP: u64 = 100_000_000;
                    let offer = (plan.free - plan.needed) / STEP * STEP;
                    self.lower_reserve = Some(offer);
                    v.lower_reserve = true;
                    // Empty means none at all: the button says so in words.
                    v.reserve_amount = if offer == 0 {
                        "".into()
                    } else {
                        human(offer).into()
                    };
                }
            }
            Update::Verifying => {
                v.phase = Phase::Verifying;
                if !self.is_test {
                    self.checked_first = true;
                    v.message = "Step 1 of 2: checking the archive. Nothing is changed yet.".into();
                }
                self.rate.clear();
            }
            Update::Working { output, keep } => {
                v.phase = Phase::Working;
                self.activity = Default::default();
                if self.checked_first {
                    v.message = "Step 2 of 2: extracting. The archive passed the check.".into();
                }
                self.keep = keep;
                self.rate.clear();
                self.set_output(&output);
            }
            Update::WaitingForSpace(missing) => {
                v.phase = Phase::WaitingSpace;
                v.rate = "".into();
                // No bytes move while it waits; a rate from before would
                // read as a stalled disk once it is paused.
                self.rate.clear();
                self.space_missing = missing;
                // The plan's numbers are from before the disk filled.
                self.space = None;
                v.message = format!(
                    "Waiting for free space: free {} more to continue. Progress is saved.",
                    human(missing)
                )
                .into();
            }
            Update::Paused => {
                v.phase = Phase::Paused;
                v.rate = "".into();
                v.message = "Progress is saved. The extraction can be resumed now or later.".into();
            }
            Update::Extracted {
                output,
                keep,
                selected,
                warning,
                nested,
                nested_partial,
                written,
                damaged,
                list,
                freed,
            } => {
                self.keep = keep;
                self.freed = freed;
                self.thanks = false;
                self.damaged = damaged;
                self.damaged_list = list;
                // A right-click resume of a selection learns it only here.
                self.selected |= selected;
                self.warning = warning;
                self.nested = nested;
                self.nested_partial = nested_partial;
                self.written = written;
                v.phase = Phase::Done;
                v.fraction = 1.0;
                v.rate = "".into();
                v.archive_left = "".into();
                v.message = if self.selected {
                    "The selected entries were extracted. The archive was kept."
                } else if keep {
                    "All entries were extracted. The archive was kept."
                } else {
                    "All entries were extracted. The archive was removed."
                }
                .into();
                v.can_open_folder = true;
                self.set_output(&output);
            }
            Update::Recovered(done) => {
                v.phase = Phase::Done;
                v.can_open_folder = true;
                self.output = Some(done.output.clone());
                self.recovery = Some(done);
            }
            Update::Tested(entries) => {
                self.tested_entries = Some(entries);
                v.phase = Phase::Done;
                v.fraction = 1.0;
                v.rate = "".into();
                v.message = match entries {
                    1 => "Test passed: 1 entry verified.".to_string(),
                    n => format!("Test passed: {} entries verified.", count(n)),
                }
                .into();
            }
            Update::Restored {
                entries,
                output,
                kept,
                nothing_extracted,
                set_aside,
                changed,
                unchecked,
            } => {
                let result = RestoreResult {
                    entries,
                    output: output.clone(),
                    kept,
                    nothing_extracted,
                    set_aside,
                    changed,
                    unchecked,
                };
                v.phase = Phase::Done;
                v.fraction = 0.0;
                v.amounts = "".into();
                v.rate = "".into();
                v.archive_left = "".into();
                self.space = None;
                let held = match entries {
                    1 => "the 1 entry".to_string(),
                    n => format!("the {} entries", count(n)),
                };
                let mut message = if nothing_extracted {
                    "Extraction progress discarded. The archive was not modified, since \
                     nothing had been extracted from it yet."
                        .to_string()
                } else if kept {
                    format!(
                        "Extraction progress discarded. The archive was not modified. \
                         Extracted files remain in {}.",
                        output.display()
                    )
                } else {
                    format!(
                        "Archive restored. It contains {held} not yet extracted. Extracted \
                         files remain in {}.",
                        output.display()
                    )
                };
                for more in crate::text::restore_left(&result) {
                    message.push(' ');
                    message.push_str(&more);
                }
                self.restore_result = Some(result);
                v.message = message.into();
            }
            Update::Failed(f) => {
                self.cancelled = f.cancelled;
                self.appeared = f.appeared;
                self.merge_problem = f.merge_problem;
                self.damaged_part = f.damaged_part.clone();
                v.damaged_offer = f.damaged;
                v.recoverable = f.recoverable;
                self.resumable_failure = f.resumable.then(|| f.message.clone());
                v.phase = Phase::Failed;
                v.rate = "".into();
                v.message = if f.resumable {
                    format!(
                        "{} Progress is saved; the extraction can be resumed.",
                        f.message
                    )
                } else {
                    f.message
                }
                .into();
                v.can_retry = !self.is_test && !f.recoverable && !v.recovering;
                self.resumable = f.resumable;
            }
        }
        self.view.heading = self.heading().into();
        // Half extracted and not running: the archive can be put back. A
        // kept archive was never taken apart.
        self.view.can_give_back = !self.restoring
            && !self.is_test
            && !self.keep
            && (self.view.phase == Phase::Paused
                || (self.view.phase == Phase::Failed && self.resumable));
    }

    /// Reads the counters the worker bumps and refreshes the numbers.
    pub fn tick(&mut self, now: Instant, counters: &Counters) {
        if self.view.phase == Phase::Checking {
            let since = *self.checking_since.get_or_insert(now);
            self.view.busy = match counters.reading.fraction() {
                Some(f) if f < 1.0 && now.duration_since(since) >= READING_AFTER => {
                    self.reading_percent = Some((f * 100.0).floor() as i32);
                    reading_text(f).into()
                }
                _ => {
                    self.reading_percent = None;
                    CHECKING.into()
                }
            };
            return;
        }
        if !matches!(
            self.view.phase,
            Phase::Verifying | Phase::Working | Phase::Pausing
        ) {
            return;
        }
        let done = counters.done.load(Ordering::Relaxed);
        let total = counters.total.load(Ordering::Relaxed).max(1);
        self.activity = counters.activity.current();
        self.rate.add(now, done);
        self.rate_estimate = self.rate.per_second().filter(|&r| r >= 1.0).map(|r| {
            (
                r as u64,
                Duration::from_secs_f64(total.saturating_sub(done) as f64 / r).as_secs(),
            )
        });
        self.progress_bytes = Some((done, total));
        let v = &mut self.view;
        v.fraction = (done as f64 / total as f64).min(1.0) as f32;
        v.amounts = format!("{} of {}", human(done), human(total)).into();
        v.rate = self.rate.describe(total.saturating_sub(done)).into();
        if !self.is_test && !self.keep && v.phase != Phase::Verifying {
            let left = counters.archive.load(Ordering::Relaxed);
            self.remaining_archive_bytes = Some(left);
            self.original = counters.original.load(Ordering::Relaxed);
            self.available = counters.available.load(Ordering::Relaxed).checked_sub(1);
            self.combine_space &= !counters.split.load(Ordering::Relaxed);
            v.archive_left = format!("Archive remaining: {}", human(left)).into();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hatchzip_core::session::SpacePlan;

    use super::*;
    use crate::work::Failure;

    fn space(free: u64, needed: u64, keep_free: u64, normal: u64) -> SpacePlan {
        SpacePlan {
            free,
            needed,
            keep_free,
            fits: free >= needed + keep_free,
            freed: 0,
            free_after: free.saturating_sub(needed),
            keep_archive: false,
            normal_needs: normal,
            in_place_needs: needed,
            either: true,
            reclaims: true,
            solid_block_bound: false,
            archive_kept_whole: false,
            file_bound: None,
            in_place_estimated: false,
            shared: 0,
            snapshot: 0,
            shared_bound: false,
        }
    }

    fn working(keep: bool) -> Update {
        Update::Working {
            output: "/games/game".into(),
            keep,
        }
    }

    #[test]
    fn a_run_waiting_for_space_says_how_much_and_can_pause() {
        let mut t = Task::extract("game.zip", None, false);
        t.apply(working(false));
        t.apply(Update::WaitingForSpace(1_500_000_000));
        assert_eq!(t.view.phase, Phase::WaitingSpace);
        assert_eq!(
            t.view.message,
            "Waiting for free space: free 1.5 GB more to continue. Progress is saved."
        );
        assert_eq!(t.view.heading, "Extracting game.zip");
        assert!(t.running(), "the worker owns the archive while it waits");
        assert!(!t.view.can_give_back);
        t.apply(Update::WaitingForSpace(400_000_000));
        assert_eq!(t.space_missing, 400_000_000);

        assert!(t.request_pause());
        assert_eq!(t.view.phase, Phase::Pausing);
        t.apply(Update::WaitingForSpace(400_000_000));
        assert_eq!(t.view.phase, Phase::Pausing, "a late report is ignored");
        t.apply(Update::Paused);
        assert_eq!(t.view.phase, Phase::Paused);
        assert!(t.view.can_give_back);
    }

    #[test]
    fn an_extraction_runs_pauses_and_finishes() {
        let mut t = Task::extract("game.zip", None, false);
        assert_eq!(t.view.phase, Phase::Checking);
        assert_eq!(t.view.heading, "Extracting game.zip");
        assert!(t.running());
        assert!(!t.request_pause(), "nothing to pause while checking");

        t.apply(Update::Planned(space(
            7_800_000_000,
            3_500_000,
            2_000_000_000,
            41_500_000,
        )));
        assert_eq!(t.space, Some(("3.5 MB".to_string(), "7.8 GB".to_string())));
        assert_eq!(t.plan.needed, "3.5 MB");
        assert_eq!(t.plan.free, "7.8 GB");
        assert_eq!(t.view.phase, Phase::Checking, "it fits, so it carries on");

        t.apply(working(false));
        assert_eq!(t.view.detail, "Destination: /games/game");
        let counters = Counters::default();
        counters.total.store(4_000_000_000, Ordering::Relaxed);
        counters.archive.store(3_000_000_000, Ordering::Relaxed);
        counters.original.store(5_000_000_000, Ordering::Relaxed);
        counters.available.store(1, Ordering::Relaxed);
        let start = Instant::now();
        t.tick(start, &counters);
        counters.done.store(1_000_000_000, Ordering::Relaxed);
        t.tick(start + Duration::from_secs(10), &counters);
        assert_eq!(t.view.fraction, 0.25);
        assert_eq!(
            t.original - t.remaining_archive_bytes.unwrap(),
            2_000_000_000
        );
        assert_eq!(t.available, Some(0));
        assert_eq!(t.view.amounts, "1.0 GB of 4.0 GB");
        assert_eq!(t.view.rate, "100.0 MB/s, about 30 seconds remaining");
        assert_eq!(t.view.archive_left, "Archive remaining: 3.0 GB");

        assert!(t.request_pause());
        assert_eq!(t.view.phase, Phase::Pausing);
        assert!(
            t.running(),
            "the worker still owns the archive until it stops"
        );
        assert!(!t.request_pause());
        t.apply(Update::Paused);
        assert_eq!(t.view.phase, Phase::Paused);
        assert!(!t.running());
        assert!(t.view.can_give_back);

        t.apply(Update::Checking);
        assert!(!t.view.can_give_back);
        t.apply(working(false));
        t.apply(Update::Extracted {
            output: "/games/game".into(),
            keep: false,
            selected: false,
            warning: None,
            nested: Vec::new(),
            nested_partial: false,
            freed: 0,
            written: Written::default(),
            damaged: Vec::new(),
            list: None,
        });
        assert_eq!(t.view.phase, Phase::Done);
        assert_eq!(t.view.heading, "Extraction complete");
        assert!(t.view.can_open_folder);
        assert_eq!(
            t.view.message,
            "All entries were extracted. The archive was removed."
        );
        assert_eq!(t.output.as_deref(), Some(Path::new("/games/game")));
    }

    /// Nothing counts down and nothing needs restoring when the archive is
    /// kept, whatever the run was asked: a resumed run reports its mode.
    #[test]
    fn keeping_the_archive_shows_no_countdown_and_no_restore() {
        let mut t = Task::extract("game.zip", None, false);
        t.apply(working(true));
        let counters = Counters::default();
        counters.total.store(4_000_000_000, Ordering::Relaxed);
        counters.done.store(1_000_000_000, Ordering::Relaxed);
        t.tick(Instant::now(), &counters);
        assert_eq!(t.view.archive_left, "");
        assert!(t.request_pause());
        t.apply(Update::Paused);
        assert!(!t.view.can_give_back);
        t.apply(Update::Failed(Failure {
            message: "Disk full.".into(),
            resumable: true,
            cancelled: false,
            appeared: false,
            damaged: false,
            recoverable: false,
            merge_problem: None,
            damaged_part: None,
        }));
        assert!(!t.view.can_give_back);
        assert!(t.view.can_retry);
        t.apply(Update::Extracted {
            output: "/games/game".into(),
            keep: true,
            selected: false,
            warning: None,
            nested: Vec::new(),
            nested_partial: false,
            freed: 0,
            written: Written::default(),
            damaged: Vec::new(),
            list: None,
        });
        assert_eq!(
            t.view.message,
            "All entries were extracted. The archive was kept."
        );
    }

    #[test]
    fn a_long_open_says_how_far_it_has_read() {
        // Keeping the archive opens it the same way.
        let mut t = Task::extract("data.tar.gz", None, true);
        assert_eq!(t.view.busy, "Checking disk space…");
        let counters = Counters::default();
        counters.reading.total.store(1000, Ordering::Relaxed);
        counters.reading.done.store(370, Ordering::Relaxed);
        let start = Instant::now();
        t.tick(start, &counters);
        assert_eq!(t.view.busy, "Checking disk space…", "too soon for a number");
        t.tick(start + Duration::from_secs(1), &counters);
        assert_eq!(t.view.busy, "Reading archive… 37%");
        counters.reading.done.store(999, Ordering::Relaxed);
        t.tick(start + Duration::from_secs(2), &counters);
        assert_eq!(t.view.busy, "Reading archive… 99%");
        // The open is done; the rest of the check reads nothing.
        counters.reading.reset();
        t.tick(start + Duration::from_secs(3), &counters);
        assert_eq!(t.view.busy, "Checking disk space…");

        t.apply(Update::Working {
            output: "/data".into(),
            keep: true,
        });
        t.apply(Update::Checking);
        assert_eq!(t.view.busy, "Checking disk space…");
    }

    #[test]
    fn giving_the_archive_back_says_what_stays_where() {
        let mut t = Task::restore("game.zip");
        assert_eq!(t.view.heading, "Restoring game.zip");
        t.apply(Update::Restored {
            entries: 12,
            output: "/games/game".into(),
            kept: false,
            nothing_extracted: false,
            set_aside: 0,
            changed: Vec::new(),
            unchecked: Vec::new(),
        });
        assert_eq!(t.view.phase, Phase::Done);
        assert_eq!(t.view.heading, "Restore complete");
        assert!(!t.view.can_open_folder);
        assert_eq!(
            t.view.message,
            "Archive restored. It contains the 12 entries not yet extracted. Extracted files \
             remain in /games/game."
        );

        let mut t = Task::restore("game.zip");
        t.apply(Update::Restored {
            entries: 12,
            output: "/games/game".into(),
            kept: true,
            nothing_extracted: false,
            set_aside: 0,
            changed: Vec::new(),
            unchecked: Vec::new(),
        });
        assert_eq!(
            t.view.message,
            "Extraction progress discarded. The archive was not modified. Extracted files \
             remain in /games/game."
        );

        // Stopped before anything was extracted: no files are left to point to.
        for kept in [false, true] {
            let mut t = Task::restore("game.zip");
            t.apply(Update::Restored {
                entries: 12,
                output: "/games/game".into(),
                kept,
                nothing_extracted: true,
                set_aside: 0,
                changed: vec!["a.txt".into()],
                unchecked: Vec::new(),
            });
            assert_eq!(
                t.view.message,
                format!(
                    "Extraction progress discarded. The archive was not modified, since \
                     nothing had been extracted from it yet. 1 file that changed after the \
                     run was left as it is: {}.",
                    Path::new("/games/game").join("a.txt").display()
                )
            );
        }

        let mut t = Task::restore("game.zip");
        t.apply(Update::Restored {
            entries: 12,
            output: "/games/game".into(),
            kept: false,
            nothing_extracted: false,
            set_aside: 2,
            changed: Vec::new(),
            unchecked: Vec::new(),
        });
        assert!(
            t.view.message.ends_with(&format!(
                "remain in /games/game. 2 replaced files remain in {}, since the files \
                 extracted at their paths are no longer in the archive.",
                Path::new("/games/game")
                    .join(".hatchzip-replaced")
                    .display()
            )),
            "{}",
            t.view.message
        );

        // Files restore left as they are are named, and so is why a
        // replaced file stays aside.
        let mut t = Task::restore("game.zip");
        t.apply(Update::Restored {
            entries: 12,
            output: "/games/game".into(),
            kept: true,
            nothing_extracted: false,
            set_aside: 1,
            changed: vec!["a.txt".into()],
            unchecked: vec!["b.txt".into(), "c.txt".into()],
        });
        let at = |rel: &str| Path::new("/games/game").join(rel).display().to_string();
        assert!(
            t.view.message.ends_with(&format!(
                "remain in /games/game. 1 file that changed after the run was left as it is: \
                 {}. 2 files could not be checked against the archive, so they were left as \
                 they are: {}, {}. 1 replaced file remains in {}, since the file at its path \
                 was left as it is.",
                at("a.txt"),
                at("b.txt"),
                at("c.txt"),
                at(".hatchzip-replaced")
            )),
            "{}",
            t.view.message
        );
    }

    #[test]
    fn no_space_offers_a_recheck() {
        let mut t = Task::extract("game.zip", Some(Path::new("/games")), false);
        let mut plan = space(1_000_000_000, 5_000_000_000, 2_000_000_000, 9_000_000_000);
        plan.solid_block_bound = true;
        t.apply(Update::NoSpace(plan));
        assert_eq!(t.view.phase, Phase::NoSpace);
        assert!(t.view.can_retry);
        // The plan carries the verdict now, and the window shows it from there.
        assert_eq!(t.view.message, "");
        assert_eq!(t.plan.short, "6.0 GB");
        assert!(t.plan.note_solid);
        assert!(!t.running());
    }

    /// The Required/Available line belongs to the plan the run started
    /// with: a new check or a give-back drops it, and a no-space stop shows
    /// the shortfall once, in the panel.
    #[test]
    fn the_space_line_lives_until_the_run_starts_or_is_given_back() {
        let mut t = Task::extract("game.zip", None, false);
        let plan = || space(7_800_000_000, 3_500_000, 2_000_000_000, 41_500_000);
        t.apply(Update::Planned(plan()));
        assert_eq!(t.space, Some(("3.5 MB".to_string(), "7.8 GB".to_string())));

        t.apply(Update::Checking);
        assert_eq!(t.space, None, "a retry checks again before it plans");

        t.apply(Update::Planned(plan()));
        t.apply(Update::NoSpace(space(
            1_000_000_000,
            5_000_000_000,
            2_000_000_000,
            9_000_000_000,
        )));
        assert_eq!(t.space, None, "the panel already says the shortfall");

        t.apply(Update::Planned(plan()));
        t.apply(Update::Restored {
            entries: 12,
            output: "/games/game".into(),
            kept: false,
            nothing_extracted: false,
            set_aside: 0,
            changed: Vec::new(),
            unchecked: Vec::new(),
        });
        assert_eq!(t.space, None, "the run it described is gone");
    }

    #[test]
    fn a_plan_short_only_of_its_reserve_offers_a_smaller_one() {
        let mut t = Task::extract("game.zip", Some(Path::new("/games")), false);
        // 842.5 MB needed, 1.4 GB free, 2 GB reserved: 557.5 MB of room.
        t.apply(Update::NoSpace(space(
            1_400_000_000,
            842_500_000,
            2_000_000_000,
            900_000_000,
        )));
        assert_eq!(t.view.phase, Phase::NoSpace);
        assert_eq!(t.lower_reserve, Some(500_000_000));
        assert!(t.view.lower_reserve);
        assert_eq!(t.view.reserve_amount, "500.0 MB");

        // Less than a step of room left: run without a reserve instead.
        t.apply(Update::NoSpace(space(
            842_500_001,
            842_500_000,
            2_000_000_000,
            900_000_000,
        )));
        assert_eq!(t.lower_reserve, Some(0));
        assert!(t.view.lower_reserve);
        assert_eq!(t.view.reserve_amount, "");

        // The space itself is short, so lowering the reserve is no help.
        t.apply(Update::NoSpace(space(
            500_000_000,
            842_500_000,
            2_000_000_000,
            900_000_000,
        )));
        assert_eq!(t.lower_reserve, None);
        assert!(!t.view.lower_reserve);
        assert_eq!(t.view.reserve_amount, "");

        // The offer belongs to the state that showed it.
        t.apply(Update::NoSpace(space(
            1_400_000_000,
            842_500_000,
            2_000_000_000,
            900_000_000,
        )));
        assert!(t.lower_reserve.is_some());
        t.apply(Update::Working {
            output: "/games/game".into(),
            keep: false,
        });
        assert_eq!(t.lower_reserve, None);
        assert!(!t.view.lower_reserve);
    }

    /// Retrying after files appeared starts a new run, so the translated
    /// refusal must not stay over its progress or its result.
    #[test]
    fn retrying_after_files_appeared_clears_the_refusal() {
        let mut t = Task::extract("game.zip", None, false);
        t.apply(Update::Failed(Failure {
            message: "Files appeared in the destination.".into(),
            resumable: false,
            cancelled: false,
            appeared: true,
            damaged: false,
            recoverable: false,
            merge_problem: None,
            damaged_part: None,
        }));
        assert!(t.appeared);
        assert!(t.view.can_retry);

        t.apply(Update::Checking);
        assert!(!t.appeared);

        t.apply(working(false));
        t.apply(Update::Extracted {
            output: "/games/game".into(),
            keep: false,
            selected: false,
            warning: None,
            nested: Vec::new(),
            nested_partial: false,
            freed: 0,
            written: Written::default(),
            damaged: Vec::new(),
            list: None,
        });
        assert_eq!(t.view.phase, Phase::Done);
        assert_eq!(
            t.view.message,
            "All entries were extracted. The archive was removed."
        );
    }

    #[test]
    fn failures_say_whether_progress_is_kept() {
        let mut t = Task::extract("game.zip", None, false);
        t.apply(Update::Failed(Failure {
            message: "Disk full.".into(),
            resumable: true,
            cancelled: false,
            appeared: false,
            damaged: false,
            recoverable: false,
            merge_problem: None,
            damaged_part: None,
        }));
        assert_eq!(t.view.phase, Phase::Failed);
        assert_eq!(t.view.heading, "Extraction failed");
        assert!(t.view.can_retry);
        assert_eq!(
            t.view.message,
            "Disk full. Progress is saved; the extraction can be resumed."
        );

        let mut t = Task::test("game.zip");
        t.apply(Update::Failed(Failure {
            message: "The archive is damaged".into(),
            resumable: false,
            cancelled: false,
            appeared: false,
            damaged: false,
            recoverable: false,
            merge_problem: None,
            damaged_part: None,
        }));
        assert!(!t.view.can_retry);
        assert_eq!(t.view.message, "The archive is damaged");
    }

    #[test]
    fn a_test_reports_entries_and_no_archive_size() {
        let mut t = Task::test("game.7z");
        t.apply(Update::Verifying);
        let counters = Counters::default();
        counters.total.store(100, Ordering::Relaxed);
        counters.done.store(50, Ordering::Relaxed);
        t.tick(Instant::now(), &counters);
        assert_eq!(t.view.amounts, "50 B of 100 B");
        assert_eq!(t.view.archive_left, "");
        assert!(!t.request_pause());
        t.apply(Update::Tested(1));
        assert_eq!(t.view.message, "Test passed: 1 entry verified.");
    }

    /// Issue #154: with the check first, the bar fills twice, so each pass
    /// says which it is.
    #[test]
    fn a_run_that_checks_first_names_both_passes() {
        let mut t = Task::extract("game.zip", None, false);
        t.apply(Update::Verifying);
        assert!(t.view.message.starts_with("Step 1 of 2"));
        t.apply(Update::Working {
            output: "out".into(),
            keep: false,
        });
        assert!(t.view.message.starts_with("Step 2 of 2"));

        let mut plain = Task::extract("game.zip", None, false);
        plain.apply(Update::Working {
            output: "out".into(),
            keep: false,
        });
        assert_eq!(plain.view.message, "");

        // Resuming after a pause skips verification, so Step 2 of 2 must clear.
        t.apply(Update::Checking);
        t.apply(Update::Working {
            output: "out".into(),
            keep: false,
        });
        assert_eq!(t.view.message, "");
    }

    #[test]
    fn completion_uses_the_reported_archive_policy() {
        for keep in [false, true] {
            let mut task = Task::extract("test.zip", None, !keep);
            task.apply(Update::Extracted {
                output: "out".into(),
                keep,
                selected: false,
                warning: None,
                nested: Vec::new(),
                nested_partial: false,
                freed: 0,
                written: Written::default(),
                damaged: Vec::new(),
                list: None,
            });
            assert_eq!(task.keeps_archive(), keep);
        }
    }
}
