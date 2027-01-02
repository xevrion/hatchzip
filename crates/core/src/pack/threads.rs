//! Work done on several threads whose results are taken in the order it was
//! given.
//!
//! A pack keeps one thread for everything whose order matters: opening,
//! reading and checking the sources, and writing the archive. What it hands
//! to the others is only bytes in and bytes out, so what the archive holds,
//! and when a source is looked at, does not depend on how many there are.
//!
//! Memory is bounded by [`in_order`]'s `room`: no more work is given out
//! while what is waiting to be taken holds that much.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use anyhow::{Result, anyhow};

/// One thread reads and writes for all of them, so more would mostly wait,
/// and each holds a compressor and its buffers.
const MAX_THREADS: usize = 16;

/// What every result waiting its turn is counted as besides its bytes, so
/// that folders and empty files can't pile up behind a slow one.
const SLOT: u64 = 1024;

thread_local! {
    static LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_THREADS) };
}

/// Limit compression for packs started on this thread during `run`.
pub fn with_thread_limit<T>(limit: usize, run: impl FnOnce() -> T) -> T {
    struct Reset(usize);
    impl Drop for Reset {
        fn drop(&mut self) {
            LIMIT.set(self.0);
        }
    }
    let _reset = Reset(LIMIT.replace(limit.clamp(1, LIMIT.get())));
    run()
}

/// How many threads a pack compresses on.
pub(super) fn threads() -> usize {
    crate::engine::cores().clamp(1, LIMIT.get())
}

type Job<'a> = Box<dyn FnOnce() + Send + 'a>;

enum Slot<T> {
    Ready(Result<T>),
    Running(Receiver<Result<T>>),
}

/// What was given out and not taken yet, oldest first.
pub(super) struct Queue<'a, T> {
    /// `None` runs every job on the calling thread as it is given.
    jobs: Option<Sender<Job<'a>>>,
    slots: VecDeque<(Slot<T>, u64)>,
    held: u64,
}

impl<'a, T: Send + 'a> Queue<'a, T> {
    /// Queues a result that needs no work, to be taken in its turn.
    pub fn ready(&mut self, result: T) {
        self.ready_holding(0, result);
    }

    /// Queues a result that takes `bytes` of memory once it is taken, so
    /// that nothing more is given out ahead of it.
    pub fn ready_holding(&mut self, bytes: u64, result: T) {
        self.push(Slot::Ready(Ok(result)), bytes);
    }

    /// Gives out a job that holds about `bytes` of memory until its result
    /// is taken.
    pub fn run(&mut self, bytes: u64, job: impl FnOnce() -> T + Send + 'a) {
        // A panic escaping the scope would skip the caller's archive cleanup.
        // Each job owns its encoder and buffers. Discard them on failure and
        // report the error in order, even when running on the calling thread.
        let run = move || {
            catch_unwind(AssertUnwindSafe(job)).map_err(|_| anyhow!("a compression job panicked"))
        };
        let slot = match &self.jobs {
            None => Slot::Ready(run()),
            Some(jobs) => {
                let (done, result) = mpsc::sync_channel(1);
                // Refused only when every thread is gone. The job is dropped
                // with `done` then, and taking its result says so.
                let _ = jobs.send(Box::new(move || {
                    let _ = done.send(run());
                }));
                Slot::Running(result)
            }
        };
        self.push(slot, bytes);
    }

    fn push(&mut self, slot: Slot<T>, bytes: u64) {
        self.slots.push_back((slot, bytes + SLOT));
        self.held += bytes + SLOT;
    }

    fn take(&mut self) -> Option<Result<T>> {
        let (slot, bytes) = self.slots.pop_front()?;
        let result = match slot {
            Slot::Ready(result) => result,
            Slot::Running(result) => result.recv().unwrap_or_else(|_| {
                Err(anyhow!("a thread compressing files stopped unexpectedly"))
            }),
        };
        self.held -= bytes;
        Some(result)
    }
}

/// Both ends of the queue, on the calling thread.
pub(super) trait Work<'a, T> {
    /// Adds the next piece of work to `queue`, or returns false when there
    /// is none left.
    fn give(&mut self, queue: &mut Queue<'a, T>) -> Result<bool>;

    /// Takes one result, in the order the work was given.
    fn take(&mut self, result: T) -> Result<()>;
}

/// Runs `work` to its end with `threads` threads besides this one, or on
/// this one alone when that is 1 or no thread can be started. Work is given
/// out until what is not taken yet holds `room` bytes. Every thread has
/// ended when this returns, and after an error what was not begun is
/// dropped.
pub(super) fn in_order<'a, T: Send + 'a>(
    threads: usize,
    room: u64,
    work: &mut impl Work<'a, T>,
) -> Result<()> {
    let (give, jobs) = mpsc::channel::<Job<'a>>();
    let jobs = Mutex::new(jobs);
    let over = AtomicBool::new(false);
    let worker = || {
        loop {
            // The lock is let go before the job runs, and nothing panics
            // while it is held.
            let job = jobs.lock().expect("never poisoned").recv();
            let Ok(job) = job else {
                return;
            };
            if !over.load(Ordering::Relaxed) {
                job();
            }
        }
    };
    thread::scope(|scope| {
        let mut started = 0;
        while threads > 1 && started < threads {
            let builder = thread::Builder::new().name("hatchzip-pack".into());
            if builder.spawn_scoped(scope, worker).is_err() {
                break;
            }
            started += 1;
        }
        let mut queue = Queue {
            jobs: (started > 0).then_some(give),
            slots: VecDeque::new(),
            held: 0,
        };
        let result = drive(&mut queue, room, work);
        // Dropping the queue lets the threads end; the flag keeps them from
        // working through what an error left in it.
        over.store(true, Ordering::Relaxed);
        drop(queue);
        result
    })
}

fn drive<'a, T: Send + 'a>(
    queue: &mut Queue<'a, T>,
    room: u64,
    work: &mut impl Work<'a, T>,
) -> Result<()> {
    let mut more = true;
    loop {
        while more && (queue.slots.is_empty() || queue.held < room) {
            more = work.give(queue)?;
        }
        match queue.take() {
            Some(result) => work.take(result?)?,
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    /// Hands out the numbers below `count`, each squared by a job that
    /// takes longer the earlier it was given, and notes how much was held.
    struct Squares<'a> {
        next: u64,
        count: u64,
        held: &'a AtomicU64,
        most: &'a AtomicU64,
        taken: Vec<u64>,
        fail_at: Option<u64>,
    }

    const BYTES: u64 = 1 << 20;

    impl<'a> Work<'a, u64> for Squares<'a> {
        fn give(&mut self, queue: &mut Queue<'a, u64>) -> Result<bool> {
            if self.next == self.count {
                return Ok(false);
            }
            let n = self.next;
            self.next += 1;
            if n % 5 == 4 {
                queue.ready(n * n);
                return Ok(true);
            }
            let now = self.held.fetch_add(BYTES, Ordering::Relaxed) + BYTES;
            self.most.fetch_max(now, Ordering::Relaxed);
            queue.run(BYTES, move || {
                std::thread::sleep(Duration::from_micros(300 * (3 - n % 4)));
                n * n
            });
            Ok(true)
        }

        fn take(&mut self, result: u64) -> Result<()> {
            let n = self.taken.len() as u64;
            if n % 5 != 4 {
                self.held.fetch_sub(BYTES, Ordering::Relaxed);
            }
            if self.fail_at == Some(n) {
                anyhow::bail!("told to fail");
            }
            self.taken.push(result);
            Ok(())
        }
    }

    #[test]
    fn results_come_in_order_and_no_more_is_held_than_there_is_room_for() {
        for threads in [1, 2, 3, 8] {
            let (held, most) = (AtomicU64::new(0), AtomicU64::new(0));
            let mut work = Squares {
                next: 0,
                count: 200,
                held: &held,
                most: &most,
                taken: Vec::new(),
                fail_at: None,
            };
            in_order(threads, 5 * BYTES, &mut work).unwrap();
            let want: Vec<u64> = (0..200).map(|n| n * n).collect();
            assert_eq!(work.taken, want, "{threads} threads");
            assert_eq!(most.load(Ordering::Relaxed), 5 * BYTES, "{threads} threads");
        }
    }

    #[test]
    fn an_error_ends_the_run_with_work_still_waiting() {
        for threads in [1, 4] {
            let (held, most) = (AtomicU64::new(0), AtomicU64::new(0));
            let mut work = Squares {
                next: 0,
                count: 1000,
                held: &held,
                most: &most,
                taken: Vec::new(),
                fail_at: Some(7),
            };
            let err = in_order(threads, 20 * BYTES, &mut work).unwrap_err();
            assert_eq!(err.to_string(), "told to fail");
            assert_eq!(work.taken.len(), 7);
            assert!(work.next < 1000);
        }
    }

    #[test]
    fn a_thread_limit_only_applies_to_the_current_pack() {
        let before = threads();
        with_thread_limit(1, || {
            assert_eq!(threads(), 1);
            with_thread_limit(8, || assert_eq!(threads(), 1));
        });
        assert_eq!(threads(), before);
    }

    struct Panics(bool);

    impl<'a> Work<'a, ()> for Panics {
        fn give(&mut self, queue: &mut Queue<'a, ()>) -> Result<bool> {
            if !self.0 {
                queue.run(1, || panic!("told to panic"));
            }
            Ok(!std::mem::replace(&mut self.0, true))
        }

        fn take(&mut self, (): ()) -> Result<()> {
            unreachable!("the job never finished")
        }
    }

    /// Both paths must return to the caller so it can clean up.
    #[test]
    fn a_panic_in_a_job_ends_the_run() {
        for threads in [1, 2] {
            let err = in_order(threads, BYTES, &mut Panics(false)).unwrap_err();
            assert_eq!(err.to_string(), "a compression job panicked");
        }
    }
}
