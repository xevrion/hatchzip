//! Runs one request at a time on a worker thread and keeps a [`Task`] up to
//! date for whichever window shows it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use slint::{Timer, TimerMode};

use crate::task::{Queue, Task};
use crate::work::{self, Counters, Request, Update};
use crate::{password, replace};

/// About ten refreshes a second: smooth to the eye, and cheap however fast
/// the disk is, since the worker only bumps counters.
const TICK: Duration = Duration::from_millis(100);

thread_local! {
    // Updates come from the worker thread through the event loop, and only
    // `Send` data can make that trip, so they find the runner here.
    static RUNNER: RefCell<Option<Rc<Runner>>> = const { RefCell::new(None) };
}

type Finished = Box<dyn Fn(&Task, &std::path::Path)>;

pub struct Runner {
    finished: RefCell<Option<Finished>>,
    pub task: RefCell<Option<Task>>,
    request: RefCell<Option<Request>>,
    counters: Arc<Counters>,
    timer: Timer,
    quit_when_stopped: Cell<bool>,
    show: Box<dyn Fn(&Task)>,
    /// Archives still to do after the current one, from a right-click on
    /// several. The next starts only once the current one is done.
    queue: RefCell<VecDeque<(Task, Request)>>,
    /// A queued archive that fails or is refused makes way for the next,
    /// instead of holding the rest until it is resumed.
    go_on: Cell<bool>,
    /// How each queued archive that already ran last ended, for the summary
    /// once the queue ends. One queued again after a failure has one entry,
    /// its latest.
    outcomes: RefCell<Vec<Outcome>>,
    /// Called once every queued archive is extracted.
    when_extracted: RefCell<Option<Box<dyn Fn()>>>,
    /// Called whenever a run stops and nothing queued starts after it.
    when_ended: RefCell<Option<Box<dyn Fn()>>>,
    /// Asked, with the bytes the finished run freed, whether to show the
    /// support line under its result.
    thanks: RefCell<Option<Thanks>>,
}

#[derive(Clone)]
struct Outcome {
    archive: std::path::PathBuf,
    name: String,
    done: bool,
}

/// Given the bytes a finished run freed, whether to show the support line.
type Thanks = Box<dyn Fn(u64) -> bool>;

impl Runner {
    pub fn install(show: impl Fn(&Task) + 'static) -> Rc<Self> {
        let runner = Rc::new(Self {
            task: RefCell::new(None),
            request: RefCell::new(None),
            counters: Arc::new(Counters::default()),
            timer: Timer::default(),
            quit_when_stopped: Cell::new(false),
            show: Box::new(show),
            queue: RefCell::default(),
            go_on: Cell::new(false),
            outcomes: RefCell::default(),
            when_extracted: RefCell::new(None),
            when_ended: RefCell::new(None),
            finished: RefCell::new(None),
            thanks: RefCell::new(None),
        });
        RUNNER.with(|r| *r.borrow_mut() = Some(runner.clone()));
        runner
    }

    /// Lets a queued archive that fails or is refused make way for the next,
    /// as the right-click window does: the person asked for all of them, and
    /// one that can't be done shouldn't keep the rest from starting. A pause
    /// still holds the rest, since the person asked for that too.
    pub fn go_on_after_failure(&self) {
        self.go_on.set(true);
    }

    /// Runs `f` when the last queued archive is extracted and none before it
    /// was left incomplete. Not after a test, a restore, a pause or a
    /// failure, whose outcome is still on screen.
    pub fn when_extracted(&self, f: impl Fn() + 'static) {
        *self.when_extracted.borrow_mut() = Some(Box::new(f));
    }

    /// Called before advancing the queue, including a pause on close.
    pub fn on_result(&self, f: impl Fn(&Task, &std::path::Path) + 'static) {
        *self.finished.borrow_mut() = Some(Box::new(f));
    }

    /// Runs `f` each time a run stops, however it stopped, unless the next
    /// queued archive starts or the app is quitting.
    pub fn when_ended(&self, f: impl Fn() + 'static) {
        *self.when_ended.borrow_mut() = Some(Box::new(f));
    }

    /// Lets `f` decide, once a run is extracted, whether its result shows
    /// the support line. Without it the line never shows.
    pub fn offer_thanks(&self, f: impl Fn(u64) -> bool + 'static) {
        *self.thanks.borrow_mut() = Some(Box::new(f));
    }

    /// Takes the support line away from the result on screen.
    pub fn hide_thanks(&self) {
        self.update(|t| t.thanks = false);
    }

    /// Asks the window whether the finished run earns the support line.
    fn thank(&self) {
        let freed = self.task.borrow().as_ref().map_or(0, |t| t.freed);
        let show = self.thanks.borrow().as_ref().is_some_and(|f| f(freed));
        if show {
            self.update(|t| t.thanks = true);
        }
    }

    /// The archive the last request works on, which a nested run's window
    /// needs instead of the parent it no longer has.
    pub fn archive(&self) -> Option<std::path::PathBuf> {
        self.request
            .borrow()
            .as_ref()
            .map(|r| r.archive().to_path_buf())
    }

    /// The archives still queued, and the one running, if one is. What a
    /// right-click adds is left out when it is already among them, and runs
    /// again when it is not, such as after it failed.
    pub fn pending_archives(&self) -> Vec<std::path::PathBuf> {
        let mut archives: Vec<_> = self
            .queue
            .borrow()
            .iter()
            .map(|(_, r)| r.archive().to_path_buf())
            .collect();
        if self.running()
            && let Some(r) = self.request.borrow().as_ref()
        {
            archives.push(r.archive().to_path_buf());
        }
        archives
    }

    /// Forgets the last request, so the window that opens another archive
    /// does not answer for the one before it.
    pub fn forget_request(&self) {
        *self.request.borrow_mut() = None;
    }

    /// Forgets the archives still queued after the current one. A run that
    /// is not a step of the queue calls this before it starts.
    pub fn clear_queue(&self) {
        self.queue.borrow_mut().clear();
        self.outcomes.borrow_mut().clear();
    }

    /// The reserve the last request runs with, after a lowered offer.
    pub fn keep_free(&self) -> Option<u64> {
        match self.request.borrow().as_ref()? {
            Request::Extract { keep_free, .. } => Some(*keep_free),
            _ => None,
        }
    }

    /// The password the last request opened its archive with, if any.
    pub fn password(&self) -> Option<String> {
        self.request
            .borrow()
            .as_ref()?
            .password()
            .map(str::to_string)
    }

    /// Stops a paused or failed extraction for good, giving the archive
    /// back. The engine's journal makes this safe at any point that isn't
    /// mid-run.
    pub fn give_back(&self) {
        if self.running() {
            return;
        }
        let Some(archive) = self
            .request
            .borrow()
            .as_ref()
            .map(|r| r.archive().to_path_buf())
        else {
            return;
        };
        let name = self
            .task
            .borrow()
            .as_ref()
            .map_or_else(String::new, |t| t.name().to_string());
        // Stopping one archive for good stops the rest too; nothing more
        // starts behind the person's back.
        self.clear_queue();
        let password = self.password();
        self.start(Task::restore(&name), Request::Restore { archive, password });
    }

    /// Shows the task again as it stands, such as after the language
    /// changed, without touching it.
    pub fn redraw(&self) {
        if let Some(t) = self.task.borrow().as_ref() {
            (self.show)(t);
        }
    }

    pub fn running(&self) -> bool {
        self.task.borrow().as_ref().is_some_and(Task::running)
    }

    pub fn recover(&self, archive: std::path::PathBuf, keep_free: u64, suffix: String) {
        if self.running() {
            return;
        }
        let mut task = Task::extract(
            &archive.file_name().unwrap_or_default().to_string_lossy(),
            None,
            true,
        );
        task.view.recovering = true;
        self.clear_queue();
        self.start(
            task,
            Request::Recover {
                archive,
                keep_free,
                suffix,
            },
        );
    }

    pub fn start(&self, task: Task, request: Request) {
        self.start_after(|_| {}, task, request);
    }

    /// Runs each in turn, the next once the last is done. One that pauses,
    /// fails or doesn't fit holds the rest until it is resumed and done.
    pub fn start_queue(&self, jobs: Vec<(Task, Request)>) {
        let mut jobs = VecDeque::from(jobs);
        let Some((task, request)) = jobs.pop_front() else {
            return;
        };
        *self.queue.borrow_mut() = jobs;
        self.outcomes.borrow_mut().clear();
        self.start(task, request);
    }

    /// Adds archives to the end of a queue that is still going, such as
    /// ones handed over by a later right-click.
    pub fn extend_queue(&self, jobs: Vec<(Task, Request)>) {
        if jobs.is_empty() {
            return;
        }
        self.queue.borrow_mut().extend(jobs);
        self.update(|_| {});
    }

    /// "Archive 2 of 3" while several are queued, and what is left when one
    /// stops them. The window turns it into a sentence, in its language.
    fn step(&self, task: &Task) -> Queue {
        let (at, of, left) = self.counts(task);
        if of < 2 {
            return Queue::Single;
        }
        let paused = task.view.phase == crate::Phase::Paused;
        if task.running() || (left == 0 && paused) {
            return Queue::Of { at, of };
        }
        if left == 0 {
            let outcomes = self.outcomes_with(task);
            let total = outcomes.len();
            let stopped: Vec<String> = outcomes
                .into_iter()
                .filter(|o| !o.done)
                .map(|o| o.name)
                .collect();
            if stopped.is_empty() {
                return Queue::All { of: total };
            }
            return Queue::Ended {
                done: total - stopped.len(),
                of: total,
                stopped,
            };
        }
        Queue::Waiting {
            at,
            of,
            left,
            rest: self
                .queue
                .borrow()
                .iter()
                .map(|(task, _)| task.name().to_string())
                .collect(),
        }
    }

    /// Where the queue stands, counting archives, not runs: one queued again
    /// after a failure is still the same archive. `at` is how many have
    /// started, the one on screen included, `of` those and the ones queued
    /// that never ran, and `left` the runs still queued.
    fn counts(&self, task: &Task) -> (usize, usize, usize) {
        let started: Vec<std::path::PathBuf> = self
            .outcomes_with(task)
            .into_iter()
            .map(|o| o.archive)
            .collect();
        let queue = self.queue.borrow();
        let mut new: Vec<&std::path::Path> = Vec::new();
        for (_, r) in queue.iter() {
            let a = r.archive();
            if !started.iter().any(|s| s == a) && !new.contains(&a) {
                new.push(a);
            }
        }
        (started.len(), started.len() + new.len(), queue.len())
    }

    /// Every archive that ran, each with how it last ended, the one on
    /// screen counted as it stands now.
    fn outcomes_with(&self, task: &Task) -> Vec<Outcome> {
        let mut outcomes = self.outcomes.borrow().clone();
        record(&mut outcomes, self.current(task));
        outcomes
    }

    fn current(&self, task: &Task) -> Outcome {
        let archive = self.request.borrow().as_ref().map_or_else(
            || std::path::PathBuf::from(task.name()),
            |r| r.archive().to_path_buf(),
        );
        Outcome {
            archive,
            name: task.name().to_string(),
            done: task.view.phase == crate::Phase::Done,
        }
    }

    /// Starts the next queued archive if the current one is done, or, when
    /// failures make way, ended any way but a pause.
    fn next_in_queue(&self) -> bool {
        let (phase, outcome) = match self.task.borrow().as_ref() {
            Some(t) => (t.view.phase, self.current(t)),
            None => return false,
        };
        let done = phase == crate::Phase::Done;
        let makes_way = self.go_on.get() && phase != crate::Phase::Paused;
        if !done && !makes_way {
            return false;
        }
        let next = self.queue.borrow_mut().pop_front();
        let Some((task, request)) = next else {
            return false;
        };
        record(&mut self.outcomes.borrow_mut(), outcome);
        self.start(task, request);
        true
    }

    /// Like [`Self::start`], with `before` run first on the worker thread,
    /// for cleanup that may have to wait on the disk. It gets the run's
    /// counters, which is where a scan of the archive is handed on.
    pub fn start_after(
        &self,
        before: impl FnOnce(&Counters) + Send + 'static,
        task: Task,
        request: Request,
    ) {
        *self.task.borrow_mut() = Some(task);
        *self.request.borrow_mut() = Some(request);
        self.launch(before);
    }

    /// Runs the last request again: after a pause, a failure or freeing
    /// space. The engine picks up from its journal.
    pub fn retry(&self) {
        // A later download may now open cleanly. Never replay an in-place
        // extraction from a read-only recovery offer.
        if self.running()
            || self.request.borrow().is_none()
            || self
                .task
                .borrow()
                .as_ref()
                .is_some_and(|t| t.view.recoverable || t.view.recovering)
        {
            return;
        }
        self.launch(|_| {});
    }

    /// Runs the last extraction again with less reserved space, as the
    /// no-space state offers when the plan fits without it. Only this run:
    /// the saved default does not change.
    pub fn lower_reserve(&self) {
        if self.running() {
            return;
        }
        let Some(offer) = self.task.borrow().as_ref().and_then(|t| t.lower_reserve) else {
            return;
        };
        let lowered = self
            .request
            .borrow_mut()
            .as_mut()
            .is_some_and(|r| r.set_keep_free(offer));
        if lowered {
            self.launch(|_| {});
        }
    }

    /// Runs the last extraction again, this time going past damaged entries,
    /// as the failed state offers once the person has confirmed. Only this
    /// window's run: nothing is saved, and a run started later stops at
    /// damage again.
    pub fn skip_damaged(&self) {
        if self.running() {
            return;
        }
        let offered = self
            .task
            .borrow()
            .as_ref()
            .is_some_and(|t| t.view.damaged_offer);
        let allowed = offered
            && self
                .request
                .borrow_mut()
                .as_mut()
                .is_some_and(Request::set_skip_damaged);
        if allowed {
            self.launch(|_| {});
        }
    }

    fn launch(&self, before: impl FnOnce(&Counters) + Send + 'static) {
        let Some(request) = self.request.borrow().clone() else {
            return;
        };
        self.counters.reset();
        self.update(|t| t.apply(Update::Checking));
        let counters = self.counters.clone();
        let name = self
            .task
            .borrow()
            .as_ref()
            .map_or_else(String::new, |t| t.name().to_string());
        let merge_set = if matches!(request, Request::Extract { merge: true, .. }) {
            self.pending_archives()
        } else {
            Vec::new()
        };
        std::thread::spawn(move || {
            before(&counters);
            let asker = std::cell::RefCell::new(password::Asker::new(&name));
            let send = |u: Update| {
                if let Update::Unlocked(p) = &u {
                    asker.borrow_mut().proven(p);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(r) = RUNNER.with(|r| r.borrow().clone()) {
                        r.on_update(u);
                    }
                });
            };
            work::run_queued(
                &request,
                &merge_set,
                &counters,
                &send,
                &mut |wrong| asker.borrow_mut().ask(wrong),
                &mut replace::ask,
            );
        });
        self.timer.start(TimerMode::Repeated, TICK, || {
            if let Some(r) = RUNNER.with(|r| r.borrow().clone()) {
                r.tick();
            }
        });
    }

    pub fn pause(&self) {
        let mut asked = false;
        self.update(|t| asked = t.request_pause());
        if asked {
            self.counters.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Whether the window may close now. A run that is writing is paused
    /// first, and the app quits once the engine has stopped cleanly.
    pub fn may_close(&self) -> bool {
        if !self.running() {
            return true;
        }
        // A wait for space ends through a pause too, so the window can say
        // the progress is saved before it closes.
        let writing = self.task.borrow().as_ref().is_some_and(|t| {
            t.view.recovering
                || matches!(
                    t.view.phase,
                    crate::Phase::Working | crate::Phase::Pausing | crate::Phase::WaitingSpace
                )
        });
        if !writing {
            // Checking and testing write nothing, or nothing a rerun doesn't
            // already recover from, so cutting them short is safe.
            return true;
        }
        self.quit_when_stopped.set(true);
        self.pause();
        false
    }

    fn tick(&self) {
        let now = Instant::now();
        self.update(|t| t.tick(now, &self.counters));
    }

    fn on_update(&self, u: Update) {
        if let Update::Unlocked(p) = &u
            && let Some(r) = self.request.borrow_mut().as_mut()
        {
            r.set_password(p.clone());
        }
        // One last read so a pause shows exactly where it stopped.
        self.tick();
        self.update(|t| t.apply(u));
        if !self.running() {
            if let Some(record) = self.finished.borrow().as_ref()
                && let Some(archive) = self.archive()
                && let Some(task) = self.task.borrow().as_ref()
            {
                record(task, &archive);
            }
            if !self.quit_when_stopped.get() && self.next_in_queue() {
                return;
            }
            self.timer.stop();
            if self.quit_when_stopped.get() {
                if self.queue.borrow().is_empty() {
                    let _ = slint::quit_event_loop();
                } else {
                    // Keep the stopped run on screen so the archives that
                    // never started are named; closing again quits.
                    self.quit_when_stopped.set(false);
                }
            } else {
                if let Some(f) = self.when_ended.borrow().as_ref() {
                    f();
                }
                if self.task.borrow().as_ref().is_some_and(Task::extracted) {
                    self.thank();
                    let all_done = self
                        .task
                        .borrow()
                        .as_ref()
                        .is_some_and(|t| self.outcomes_with(t).iter().all(|o| o.done));
                    if all_done && let Some(f) = self.when_extracted.borrow().as_ref() {
                        f();
                    }
                }
            }
        }
    }

    fn update(&self, f: impl FnOnce(&mut Task)) {
        let mut task = self.task.borrow_mut();
        if let Some(t) = task.as_mut() {
            f(t);
            t.queue = self.step(t);
            (self.show)(t);
        }
    }
}

/// Keeps one outcome per archive: a later run of the same one replaces it.
fn record(outcomes: &mut Vec<Outcome>, outcome: Outcome) {
    match outcomes.iter_mut().find(|o| o.archive == outcome.archive) {
        Some(o) => *o = outcome,
        None => outcomes.push(outcome),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_or_closing_recovery_signals_the_worker() {
        for close in [false, true] {
            let runner = Runner::install(|_| {});
            let mut task = Task::extract("a.zip", None, true);
            task.view.recovering = true;
            *runner.task.borrow_mut() = Some(task);
            if close {
                assert!(!runner.may_close());
            } else {
                runner.pause();
            }
            assert!(runner.counters.stop.load(Ordering::Relaxed));
            assert!(runner.task.borrow().as_ref().unwrap().view.cancelling);
            assert_eq!(runner.quit_when_stopped.get(), close);
        }
    }

    #[test]
    fn clearing_the_queue_forgets_the_rest() {
        let runner = Runner::install(|_| {});
        runner.queue.borrow_mut().push_back((
            Task::test("a.zip"),
            Request::Test {
                archive: "game.zip".into(),
                password: None,
                names: None,
            },
        ));
        runner.clear_queue();
        assert!(runner.queue.borrow().is_empty());
    }

    #[test]
    fn a_stopped_queue_names_the_archives_left() {
        let runner = Runner::install(|_| {});
        runner.queue.borrow_mut().push_back((
            Task::test("b.zip"),
            Request::Test {
                archive: "b.zip".into(),
                password: None,
                names: None,
            },
        ));
        let mut task = Task::test("a.zip");
        task.view.phase = crate::Phase::Paused;
        match runner.step(&task) {
            Queue::Waiting { rest, .. } => assert_eq!(rest, ["b.zip"]),
            other => panic!("a stopped queue is waiting, not {other:?}"),
        }
    }

    fn test_job(name: &str) -> (Task, Request) {
        (
            Task::test(name),
            Request::Test {
                archive: name.into(),
                password: None,
                names: None,
            },
        )
    }

    fn ended(name: &str, phase: crate::Phase) -> Task {
        let mut task = Task::test(name);
        task.view.phase = phase;
        task
    }

    /// The end of a queue that went past a failure says how many completed
    /// and names the rest, wherever in the queue they failed.
    #[test]
    fn the_end_of_a_queue_names_what_did_not_complete() {
        let runner = Runner::install(|_| {});
        runner.go_on_after_failure();
        let ran = |name: &str, done| Outcome {
            archive: name.into(),
            name: name.into(),
            done,
        };
        runner.outcomes.borrow_mut().push(ran("a.zip", true));
        runner.outcomes.borrow_mut().push(ran("b.zip", true));
        assert_eq!(
            runner.step(&ended("c.zip", crate::Phase::Done)),
            Queue::All { of: 3 }
        );
        record(&mut runner.outcomes.borrow_mut(), ran("a.zip", false));
        assert_eq!(
            runner.step(&ended("c.zip", crate::Phase::Done)),
            Queue::Ended {
                done: 2,
                of: 3,
                stopped: vec!["a.zip".into()],
            }
        );
        assert_eq!(
            runner.step(&ended("c.zip", crate::Phase::NoSpace)),
            Queue::Ended {
                done: 1,
                of: 3,
                stopped: vec!["a.zip".into(), "c.zip".into()],
            }
        );
        // A pause is the person's own; it is still that archive's turn.
        assert_eq!(
            runner.step(&ended("c.zip", crate::Phase::Paused)),
            Queue::Of { at: 3, of: 3 }
        );
        // a.zip queued again after it failed, and done this time: it counts
        // once, as completed, not as a second attempt.
        record(&mut runner.outcomes.borrow_mut(), ran("c.zip", true));
        assert_eq!(
            runner.step(&ended("a.zip", crate::Phase::Done)),
            Queue::All { of: 3 }
        );
        // Failing again, it is named once.
        assert_eq!(
            runner.step(&ended("a.zip", crate::Phase::Failed)),
            Queue::Ended {
                done: 2,
                of: 3,
                stopped: vec!["a.zip".into()],
            }
        );
        // Starting another queue forgets this one's summary.
        runner.clear_queue();
        assert!(runner.outcomes.borrow().is_empty());
    }

    /// Archives handed over while the queue runs go to its end.
    #[test]
    fn a_running_queue_takes_more_archives() {
        let runner = Runner::install(|_| {});
        let a = Task::test("a.zip");
        runner.queue.borrow_mut().push_back(test_job("b.zip"));
        assert_eq!(runner.counts(&a), (1, 2, 1));
        runner.extend_queue(vec![test_job("c.zip"), test_job("d.zip")]);
        assert_eq!(runner.counts(&a), (1, 4, 3));
        let names: Vec<String> = runner
            .queue
            .borrow()
            .iter()
            .map(|(t, _)| t.name().to_string())
            .collect();
        assert_eq!(names, ["b.zip", "c.zip", "d.zip"]);
        runner.extend_queue(Vec::new());
        assert_eq!(runner.counts(&a), (1, 4, 3));
    }

    /// a.zip failed, b.zip ran, and a.zip was asked for again: its second
    /// run is still one of two archives, not a third.
    #[test]
    fn a_retried_archive_is_counted_once_while_it_runs() {
        let runner = Runner::install(|_| {});
        runner.outcomes.borrow_mut().push(Outcome {
            archive: "a.zip".into(),
            name: "a.zip".into(),
            done: false,
        });
        let b = Task::test("b.zip");
        runner.queue.borrow_mut().push_back(test_job("a.zip"));
        assert_eq!(runner.counts(&b), (2, 2, 1));
        runner.queue.borrow_mut().clear();
        runner.outcomes.borrow_mut().push(Outcome {
            archive: "b.zip".into(),
            name: "b.zip".into(),
            done: true,
        });
        let mut a = Task::test("a.zip");
        a.view.phase = crate::Phase::Working;
        assert_eq!(runner.counts(&a), (2, 2, 0));
        assert_eq!(runner.step(&a), Queue::Of { at: 2, of: 2 });
    }

    #[test]
    fn closing_during_a_queue_does_not_start_the_next_archive() {
        for update in [
            Update::Tested(1),
            Update::Failed(crate::work::Failure {
                message: "boom".into(),
                resumable: false,
                cancelled: false,
                appeared: false,
                damaged: false,
                recoverable: false,
                merge_problem: None,
                damaged_part: None,
            }),
        ] {
            let runner = Runner::install(|_| {});
            runner.go_on_after_failure();
            let mut a = Task::test("a.zip");
            a.view.phase = crate::Phase::Working;
            *runner.task.borrow_mut() = Some(a);
            runner.queue.borrow_mut().push_back(test_job("b.zip"));
            assert!(!runner.may_close());
            runner.on_update(update);
            assert_eq!(runner.queue.borrow().len(), 1);
            assert!(!runner.running());
            assert!(!runner.quit_when_stopped.get());
        }
    }
}
