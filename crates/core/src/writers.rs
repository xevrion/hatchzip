//! Several threads writing the large files that one decoder hands over in
//! order: the files of a solid 7z block, of a batch of RAR files, or of a
//! stream (a compressed tar, a streamed 7z block).
//!
//! A decoder of those can only go front to back on one thread, and every
//! file it hands over costs a create, a flush and a rename besides its
//! bytes. Where each of those is a round trip, as on Android's shared
//! storage (a FUSE file system), one thread doing all of them in turn leaves
//! the storage idle. The flush bench of `android/probe` measured four threads
//! each writing and flushing their own 1 MiB files at 325 files a second on a
//! OnePlus 15 and 472 on a Samsung S25, against 168 and 210 on one thread.
//! With 100 byte files four threads were slower on both, so small files stay
//! on the decoder's thread.
//!
//! One writer owns a file from its creation to its rename and does exactly
//! what the decoder's thread does for a file it writes itself, in the same
//! order. The decoder only hands over the bytes, in chunks, through a
//! channel of [`DEPTH`] chunks per file, and a file goes to a writer only
//! when one is free. So each writer has at most [`DEPTH`] chunks waiting and
//! one in hand, each of at most 1.25 MiB (a read gathers up to that): about
//! 25 MiB with 4 writers, 100 MiB with 16.
//!
//! Nothing here changes what a commit finds: [`run`] returns only once every
//! writer has finished every file it was given, so a batch's files are all
//! written, flushed where the system flushes each file, and named before the
//! batch can be flushed, read back and journaled. A stream's resume point
//! waits the same way, with [`Handle::sync`] and [`Finished::wait`].

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};

use crate::archive::Item;
use crate::download_mark::Mark;
use crate::engine::{self, Unflushed};
use crate::platform;

/// Files smaller than this are written by the decoder's own thread. The
/// phones were measured at 100 bytes, slower on four threads, and at 1 MiB,
/// about twice as fast; nothing in between was measured.
pub const MIN_SIZE: u64 = 1024 * 1024;

/// Chunks of one file waiting for its writer.
const DEPTH: usize = 4;

/// The most writer threads a run may be given.
pub const MAX_WRITERS: usize = 16;

/// How many threads write the large files of a unit decoded on one thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Writers {
    /// As many as the output folder's file system was measured to gain
    /// from: 4 on Android's shared storage, none elsewhere.
    #[default]
    Auto,
    /// The decoder's thread writes every file, as before.
    Off,
    /// This many writer threads, from 2 to [`MAX_WRITERS`].
    Count(usize),
}

impl Writers {
    /// The number of writer threads for output to `out`; below 2 means none.
    pub(crate) fn width(self, out: &Path) -> usize {
        match self {
            Writers::Auto => auto_for_test()
                .or_else(|| platform::parallel_writers(out))
                .unwrap_or(0),
            Writers::Off => 0,
            Writers::Count(n) => n.min(MAX_WRITERS),
        }
    }
}

/// Lets the test suite give `auto` a number of writers on a system where it
/// has none: `HATCHZIP_WRITERS_AUTO=<n>`. Debug builds only.
fn auto_for_test() -> Option<usize> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("HATCHZIP_WRITERS_AUTO").ok()?.parse().ok()
}

impl FromStr for Writers {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Writers::Auto),
            "off" | "0" | "1" => Ok(Writers::Off),
            n => match n.parse::<usize>() {
                Ok(n @ 2..=MAX_WRITERS) => Ok(Writers::Count(n)),
                _ => Err(format!(
                    "expected auto, off or a number from 2 to {MAX_WRITERS}"
                )),
            },
        }
    }
}

/// Bytes handed to a writer. Counted in [`Pool::in_flight`] from when they
/// are handed over until they are dropped: once written, or with a writer
/// that failed or went away before writing them.
struct Chunk {
    data: Vec<u8>,
    queued: Arc<AtomicU64>,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        self.queued
            .fetch_sub(self.data.len() as u64, Ordering::Relaxed);
    }
}

enum Msg {
    Data(Chunk),
    /// Every byte is sent: finish the file and give it its name.
    Done,
    /// The decoder stopped inside the file. The writer writes what it has,
    /// closes the file under its part name and says so on `held`, and the
    /// decoder's thread then deals with it as with a file it wrote itself.
    Hold,
    /// A resume point lies inside the file: write what was sent, flush the
    /// file to disk, answer, and go on writing it.
    Sync(SyncSender<io::Result<()>>),
}

/// A file handed to a writer.
struct Task {
    item: Item,
    dest: PathBuf,
    part: PathBuf,
    out: PathBuf,
    shared: bool,
    flush: bool,
    /// Leave the part file whatever happens. In a stream, a part file can
    /// hold bytes a resume point claims, whose archive bytes are freed.
    keep_part: bool,
    /// The archive's download mark; see [`crate::download_mark`].
    mark: Arc<Mark>,
    chunks: Receiver<Msg>,
    held: SyncSender<()>,
    /// Told once the writer is done with the file, however it went.
    finished: SyncSender<()>,
}

/// What the writers failed at.
#[derive(Default)]
struct Failures {
    /// Each failure with the entry it happened to, until it is returned.
    list: Vec<(PathBuf, anyhow::Error)>,
    /// The kind of the first, for errors that stand in for it: a full disk
    /// stays a full disk whichever error the batch stops with.
    kind: Option<io::ErrorKind>,
}

type Failure = Mutex<Failures>;

fn failures(failed: &Failure) -> std::sync::MutexGuard<'_, Failures> {
    failed.lock().unwrap_or_else(|e| e.into_inner())
}

/// The decoder's side of the writers.
pub(crate) struct Pool<'a> {
    tasks: SyncSender<Task>,
    failed: &'a Failure,
    /// Bytes handed to writers and not written yet.
    queued: &'a Arc<AtomicU64>,
    mark: Arc<Mark>,
}

/// The decoder's side of one file being written.
pub(crate) struct Handle<'a> {
    chunks: SyncSender<Msg>,
    held: Receiver<()>,
    finished: Receiver<()>,
    queued: &'a Arc<AtomicU64>,
    failed: &'a Failure,
    path: PathBuf,
    /// The writer stopped and dropped the file.
    gone: bool,
}

/// A file handed over whole, whose writer may still be finishing it.
pub(crate) struct Finished(Receiver<()>);

impl Finished {
    /// Waits until the writer is done with the file. Whether that went well
    /// is for [`Pool::check`] or [`run`] to say.
    pub(crate) fn wait(self) {
        // A writer that went away is done with it as well.
        let _ = self.0.recv();
    }
}

/// Runs `body` with `width` writer threads, then waits for every one of
/// them to finish what it was given. Every file they write gets `mark`. A writer's failure is returned when
/// `body` succeeded, or failed only with the error standing in for that
/// failure ([`earlier`]); any other error of `body`'s is returned as it is.
pub(crate) fn run<R>(
    width: usize,
    unflushed: Unflushed,
    mark: Arc<Mark>,
    on_bytes: &(dyn Fn(u64) + Sync),
    body: impl FnOnce(&Pool) -> Result<R>,
) -> Result<R> {
    let (tasks, queue) = mpsc::sync_channel::<Task>(0);
    let queue = Mutex::new(queue);
    let failed: Failure = Mutex::default();
    let queued = Arc::new(AtomicU64::new(0));
    let (result, panicked) = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..width)
            .map(|_| {
                let unflushed = unflushed.clone();
                let (queue, failed) = (&queue, &failed);
                scope.spawn(move || writer(queue, failed, &unflushed, on_bytes))
            })
            .collect();
        let pool = Pool {
            tasks,
            failed: &failed,
            queued: &queued,
            mark,
        };
        let result = body(&pool);
        // No more files: each writer ends once it has finished its own.
        drop(pool);
        // Every one is joined, also after one that panicked.
        let mut panicked = false;
        for handle in handles {
            panicked |= handle.join().is_err();
        }
        (result, panicked)
    });
    let left = failed.into_inner().unwrap_or_else(|e| e.into_inner()).list;
    let failure = left
        .into_iter()
        .next()
        .map(|(path, e)| e.context(format!("extracting '{}'", path.display())));
    match (result, failure) {
        // An error that only stands in for a writer's gives way to it.
        (Err(e), Some(failure)) if stands_in(&e) => Err(failure),
        // Any other error of the body's is what stopped it. A writer's
        // failure met after it belongs to the same batch or stretch, which
        // nothing claims, and the next run writes those files again and
        // meets it then. So a stream that stopped for space keeps its
        // NoRoom, which says how much more it needs, even over an EIO a
        // writer met after it.
        (Err(e), _) => Err(e),
        (Ok(_), Some(failure)) => Err(failure),
        (Ok(_), None) if panicked => Err(anyhow!(
            "a thread writing the extracted files stopped unexpectedly"
        )),
        (done, None) => done,
    }
}

impl Pool<'_> {
    /// Hands `item`, to be written at `dest` through `part`, to the next
    /// writer that is free, waiting for one. `keep_part`: see [`Task`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        &self,
        item: &Item,
        dest: &Path,
        part: &Path,
        out: &Path,
        shared: bool,
        flush: bool,
        keep_part: bool,
    ) -> Result<Handle<'_>> {
        // A file whose writer failed stops the batch anyway; nothing more
        // is started behind it. The failure itself is left for its own
        // file, or for `run`.
        if let Some(kind) = self.failed_as() {
            return Err(earlier(kind));
        }
        let (chunks, rx) = mpsc::sync_channel(DEPTH);
        let (held, held_rx) = mpsc::sync_channel(1);
        let (finished, finished_rx) = mpsc::sync_channel(1);
        let task = Task {
            item: item.clone(),
            dest: dest.to_path_buf(),
            part: part.to_path_buf(),
            out: out.to_path_buf(),
            shared,
            flush,
            keep_part,
            mark: Arc::clone(&self.mark),
            chunks: rx,
            held,
            finished,
        };
        self.tasks
            .send(task)
            .map_err(|_| anyhow!("no thread is left to write the extracted files"))?;
        Ok(Handle {
            chunks,
            held: held_rx,
            finished: finished_rx,
            queued: self.queued,
            failed: self.failed,
            path: item.path.clone(),
            gone: false,
        })
    }

    /// Bytes handed to writers that are not on disk yet, and so not in the
    /// free space the system reports either.
    pub(crate) fn in_flight(&self) -> u64 {
        self.queued.load(Ordering::Relaxed)
    }

    /// A writer's failure, if one failed, taken so that it is returned once.
    /// The caller has waited for the files it needs to be [`Finished`].
    pub(crate) fn check(&self) -> Result<()> {
        let mut f = failures(self.failed);
        if f.list.is_empty() {
            return Ok(());
        }
        let (path, e) = f.list.remove(0);
        Err(e.context(format!("extracting '{}'", path.display())))
    }

    /// Whether a writer failed, and the kind of its error if it was one of
    /// the system's.
    fn failed_as(&self) -> Option<Option<io::ErrorKind>> {
        let f = failures(self.failed);
        (!f.list.is_empty()).then_some(f.kind)
    }
}

/// Stands in for a writer's failure in the error of another file.
#[derive(Debug)]
struct Earlier;

impl std::fmt::Display for Earlier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an earlier file of this batch could not be written")
    }
}

impl std::error::Error for Earlier {}

/// An error standing in for a writer's failure that another file returns,
/// with the kind of that failure, so a full disk still reads as one.
fn earlier(kind: Option<io::ErrorKind>) -> anyhow::Error {
    match kind {
        Some(kind) => io::Error::new(kind, Earlier).into(),
        None => anyhow::Error::new(Earlier),
    }
}

/// Keeps in `kept` the error a batch stops with, of `e` and what it holds:
/// the first, unless that only stands in for a writer's failure and `e` is
/// the failure itself, or any other error.
pub(crate) fn keep_failure(kept: &mut Option<anyhow::Error>, e: anyhow::Error) {
    if kept.as_ref().is_none_or(|k| stands_in(k) && !stands_in(&e)) {
        *kept = Some(e);
    }
}

/// Whether `e` is only [`earlier`]'s stand-in.
fn stands_in(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<Earlier>()
            || c.downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
                .is_some_and(|inner| inner.is::<Earlier>())
    })
}

/// The failure of the writer of `path`, taken so that it is returned once,
/// by the caller, which names the file.
fn take_failure(failed: &Failure, path: &Path) -> anyhow::Error {
    let mut f = failures(failed);
    match f.list.iter().position(|(at, _)| at == path) {
        Some(i) => f.list.remove(i).1,
        None => earlier(f.kind),
    }
}

impl Handle<'_> {
    /// Hands `data` to the file's writer, waiting while it is [`DEPTH`]
    /// chunks behind. An error is the writer's failure.
    pub(crate) fn send(&mut self, data: Vec<u8>) -> Result<()> {
        let len = data.len() as u64;
        self.queued.fetch_add(len, Ordering::Relaxed);
        let chunk = Chunk {
            data,
            queued: Arc::clone(self.queued),
        };
        // A chunk that does not go is handed back and dropped, uncounted.
        if self.chunks.send(Msg::Data(chunk)).is_err() {
            self.gone = true;
            return Err(take_failure(self.failed, &self.path));
        }
        Ok(())
    }

    /// Every byte is sent. The writer finishes and names the file on its
    /// own; a failure there is returned by [`Pool::check`] or [`run`].
    pub(crate) fn done(mut self) -> Result<Finished> {
        if self.chunks.send(Msg::Done).is_err() {
            self.gone = true;
            return Err(take_failure(self.failed, &self.path));
        }
        Ok(Finished(self.finished))
    }

    /// Waits until the writer has written everything sent so far and
    /// flushed the file to disk. The writer then goes on with the file.
    pub(crate) fn sync(&mut self) -> Result<()> {
        let (reply, answer) = mpsc::sync_channel(1);
        if self.chunks.send(Msg::Sync(reply)).is_err() {
            self.gone = true;
            return Err(take_failure(self.failed, &self.path));
        }
        match answer.recv() {
            Ok(flushed) => Ok(flushed?),
            Err(_) => {
                self.gone = true;
                Err(take_failure(self.failed, &self.path))
            }
        }
    }

    /// Waits until the writer has written everything sent and closed the
    /// file under its part name. `true`: the part file is the caller's now.
    /// `false`: the writer failed first, and the error the caller holds is
    /// its own; it removed the part file if it had created one, and only
    /// then. An error is the writer's failure, met here.
    pub(crate) fn hold(self) -> Result<bool> {
        if self.gone {
            return Ok(false);
        }
        if self.chunks.send(Msg::Hold).is_err() || self.held.recv().is_err() {
            return Err(take_failure(self.failed, &self.path));
        }
        Ok(true)
    }
}

/// How a writer left a file.
enum Ended {
    /// Finished and named, or failed doing so.
    Done(Result<()>),
    /// Closed under its part name for the decoder's thread.
    Held,
    /// Failed before the decoder was done with it.
    Failed(anyhow::Error),
    /// The decoder went away without finishing it.
    Dropped,
}

fn writer(
    queue: &Mutex<Receiver<Task>>,
    failed: &Failure,
    unflushed: &Unflushed,
    on_bytes: &(dyn Fn(u64) + Sync),
) {
    loop {
        // One writer waits on the queue at a time; the others wait for it.
        let next = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
        let Ok(task) = next else {
            return;
        };
        let fail = |e: anyhow::Error| {
            let mut f = failures(failed);
            if f.kind.is_none() {
                f.kind = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<io::Error>())
                    .map(io::Error::kind);
            }
            f.list.push((task.item.path.clone(), e));
        };
        // A writer that panicked would leave the decoder waiting for a free
        // one, once every writer had: the file fails instead, and the
        // writer takes the next. Its channels close with the task, which
        // stops a decoder sending to it.
        let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write(&task, unflushed, on_bytes)
        }));
        let ended = written.unwrap_or_else(|_| {
            Ended::Failed(anyhow!(
                "a thread writing the extracted files stopped unexpectedly"
            ))
        });
        match ended {
            Ended::Done(Ok(())) => {}
            Ended::Done(Err(e)) | Ended::Failed(e) => fail(e),
            Ended::Held => {
                let _ = task.held.send(());
            }
            // Whatever made the decoder go has its own error. A stream's
            // part file is left: a resume cuts it back to the point that
            // claims its start. Any other is removed, as the decoder's
            // thread removes its own on a failure.
            Ended::Dropped => {
                if !task.keep_part {
                    let _ = fs::remove_file(&task.part);
                }
            }
        }
        // The task goes first, with any chunks still queued in it, so that
        // whoever waits for the file finds nothing of it in flight.
        let finished = task.finished.clone();
        drop(task);
        let _ = finished.send(());
    }
}

/// Writes one file as `DiskSink::write` in `engine.rs` does on the
/// decoder's thread: create the part file, write, set the time and mode,
/// flush where each file is flushed, then name it. Only a part file this
/// created is removed when it fails.
fn write(task: &Task, unflushed: &Unflushed, on_bytes: &(dyn Fn(u64) + Sync)) -> Ended {
    part_appears_for_test(task);
    let created = task
        .dest
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .map_err(anyhow::Error::from)
        .and_then(|()| engine::create_part(&task.part));
    let mut file = match created {
        Ok(file) => file,
        Err(e) => return Ended::Failed(e),
    };
    let lost = |e: anyhow::Error| {
        if !task.keep_part {
            let _ = fs::remove_file(&task.part);
        }
        e
    };
    let mut chunks = 0;
    for msg in task.chunks.iter() {
        match msg {
            Msg::Data(chunk) => {
                drag_for_test(task);
                let written = match full_for_test(task, chunks) {
                    Some(e) => Err(e),
                    None => file.write_all(&chunk.data),
                };
                let len = chunk.data.len() as u64;
                // Written or failed, these bytes no longer wait for a writer;
                // the chunks behind it go with the task.
                drop(chunk);
                if let Err(e) = written {
                    drop(file);
                    return Ended::Failed(lost(e.into()));
                }
                engine::slow_disk_for_test(len as usize);
                on_bytes(len);
                chunks += 1;
            }
            Msg::Hold => {
                drop(file);
                return Ended::Held;
            }
            Msg::Sync(reply) => {
                let _ = reply.send(engine::flush_so_far(&file));
            }
            Msg::Done => return Ended::Done(finish(file, task, unflushed).map_err(lost)),
        }
    }
    drop(file);
    Ended::Dropped
}

/// Lets the test suite make a writer panic at every file whose name starts
/// with `HATCHZIP_WRITER_PANIC`. Debug builds only.
fn panic_for_test(task: &Task) {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(start) = std::env::var_os("HATCHZIP_WRITER_PANIC")
        && let Some(name) = task.dest.file_name()
        && name
            .to_string_lossy()
            .starts_with(&*start.to_string_lossy())
    {
        panic!("HATCHZIP_WRITER_PANIC");
    }
}

/// Lets the test suite put another program's file at a part file's name
/// just before its writer creates it, which the check before the run can't
/// see: `HATCHZIP_PART_APPEARS=<file name>`. Debug builds only.
fn part_appears_for_test(task: &Task) {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(name) = std::env::var_os("HATCHZIP_PART_APPEARS")
        && task.dest.file_name() == Some(&name)
    {
        let _ = fs::write(&task.part, b"not this run's");
    }
}

/// Lets the test suite slow the writer of the file named
/// `HATCHZIP_WRITER_DRAG` by 20 ms a chunk, so that it is still several
/// chunks behind its decoder at a resume point. Debug builds only.
fn drag_for_test(task: &Task) {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(name) = std::env::var_os("HATCHZIP_WRITER_DRAG")
        && task.dest.file_name() == Some(&name)
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Lets the test suite hold a writer back for 300 ms before it names the
/// file named `HATCHZIP_WRITER_SLOW`, so that a batch that did not wait for
/// its writers would reach its commit first. Debug builds only.
fn slow_for_test(task: &Task) {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(name) = std::env::var_os("HATCHZIP_WRITER_SLOW")
        && task.dest.file_name() == Some(&name)
    {
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// Lets the test suite fail a writer as a full disk would, at the file
/// named `HATCHZIP_WRITER_FULL`, once it has written as many chunks of it
/// as `HATCHZIP_WRITER_FULL_AFTER` says (none by default). Debug builds
/// only.
fn full_for_test(task: &Task, chunks: usize) -> Option<io::Error> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let name = std::env::var_os("HATCHZIP_WRITER_FULL")?;
    let after = std::env::var("HATCHZIP_WRITER_FULL_AFTER")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    (task.dest.file_name() == Some(&name) && chunks >= after)
        .then(|| io::ErrorKind::StorageFull.into())
}

fn finish(file: File, task: &Task, unflushed: &Unflushed) -> Result<()> {
    engine::crash_point("writers-in-flight");
    // Once the decoder has handed over the whole file and gone on.
    panic_for_test(task);
    platform::give_back_ahead(&file)?;
    task.mark.give(&file, &task.part);
    if let Some(t) = task.item.mtime {
        file.set_modified(t)?;
    }
    platform::apply_mode(&file, task.item.mode)?;
    let defer = platform::defers_flush(task.item.mode);
    if platform::SYNC_EACH_FILE && !defer {
        // Durable once the commit has run `platform::sync_batch`.
        platform::stage_file(&file, &task.out)
            .with_context(|| format!("flushing {}", platform::shown_path(&task.part)))?;
    }
    drop(file);
    slow_for_test(task);
    // A deferred flush reopens the file by its new name, which flushes
    // that name as well.
    engine::place(&task.part, &task.dest, task.shared, task.flush && !defer)?;
    if defer {
        engine::defer_flush(unflushed, &task.item, &task.dest);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::Kind;

    /// Bytes queued for a writer that failed before taking them are no
    /// longer counted once it is done with the file, so a room check after
    /// it does not count them as taken.
    #[test]
    fn a_failed_writer_leaves_nothing_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the entry's folder should be: the writer cannot
        // create its part file, and fails before it takes a chunk.
        fs::write(dir.path().join("in-the-way"), b"").unwrap();
        let dest = dir.path().join("in-the-way").join("big.bin");
        let part = dest.with_extension("bin.hatchzip-part");
        let item = Item {
            path: PathBuf::from("in-the-way/big.bin"),
            size: 3 << 20,
            kind: Kind::File,
            mode: None,
            mtime: None,
        };
        let seen = AtomicU64::new(u64::MAX);
        let ran = run(2, Unflushed::default(), Arc::default(), &|_| {}, |pool| {
            let mut file = pool.start(&item, &dest, &part, dir.path(), false, false, false)?;
            // A send or `done` that fails says only that the writer let go
            // of the file's channel; the chunks queued in it may still be
            // dropping on the writer's thread. So the count is read once the
            // writer is done with the file, whichever way the file ended.
            let finished = std::mem::replace(&mut file.finished, mpsc::sync_channel(1).1);
            // A send after the writer failed returns its failure.
            let mut met = false;
            for _ in 0..3 {
                if file.send(vec![0; 1 << 20]).is_err() {
                    met = true;
                    break;
                }
            }
            if file.done().is_err() {
                met = true;
            }
            Finished(finished).wait();
            seen.store(pool.in_flight(), Ordering::Relaxed);
            Ok(met)
        });
        // Met here, or left for `run` to return.
        assert!(ran.as_ref().is_ok_and(|met| *met) || ran.is_err());
        assert_eq!(seen.load(Ordering::Relaxed), 0);
    }

    /// Units decoded side by side: the one whose writer failed returns the
    /// failure, the others stand-ins, in whatever order they come.
    #[test]
    fn the_failure_itself_is_kept_over_stand_ins() {
        let real = || {
            anyhow::Error::from(io::Error::from(io::ErrorKind::StorageFull))
                .context("extracting 'game/b/large2.bin'")
        };
        let stand_in =
            || earlier(Some(io::ErrorKind::StorageFull)).context("extracting 'game/a/large1.bin'");
        for order in [
            [false, true, false],
            [true, false, false],
            [false, false, true],
        ] {
            let mut kept = None;
            for is_real in order {
                keep_failure(&mut kept, if is_real { real() } else { stand_in() });
            }
            let kept = format!("{:#}", kept.unwrap());
            assert!(kept.contains("large2.bin"), "{order:?}: {kept}");
        }
        // With no failure itself among them, the first stand-in is kept.
        let mut kept = None;
        keep_failure(&mut kept, stand_in());
        keep_failure(&mut kept, earlier(None).context("other"));
        assert!(format!("{:#}", kept.unwrap()).contains("large1.bin"));
        // Two errors of the units' own: the first is kept, as before.
        let mut kept = None;
        keep_failure(&mut kept, anyhow!("first"));
        keep_failure(&mut kept, real());
        assert_eq!(format!("{:#}", kept.unwrap()), "first");
    }

    #[test]
    fn a_stand_in_keeps_the_kind_and_gives_way() {
        let full = earlier(Some(io::ErrorKind::StorageFull));
        assert!(stands_in(&full));
        let kind = full
            .chain()
            .find_map(|c| c.downcast_ref::<io::Error>())
            .map(io::Error::kind);
        assert_eq!(kind, Some(io::ErrorKind::StorageFull));
        assert!(stands_in(&earlier(None).context("extracting 'b'")));
        let own = anyhow::Error::from(io::Error::from(io::ErrorKind::StorageFull));
        assert!(!stands_in(&own));
    }

    #[test]
    fn keep_failure_keeps_the_first_real_error() {
        // A later real error doesn't replace the first.
        let mut kept = None;
        keep_failure(&mut kept, anyhow!("first"));
        keep_failure(&mut kept, anyhow!("second"));
        assert_eq!(format!("{:#}", kept.unwrap()), "first");
        // A real error replaces a kept stand-in, and a stand-in after it
        // doesn't take its place back.
        let mut kept = None;
        keep_failure(&mut kept, earlier(None));
        keep_failure(&mut kept, anyhow!("real"));
        keep_failure(&mut kept, earlier(Some(io::ErrorKind::StorageFull)));
        let kept = kept.unwrap();
        assert!(!stands_in(&kept));
        assert_eq!(format!("{kept:#}"), "real");
    }

    #[test]
    fn writer_counts_are_capped() {
        let out = Path::new(".");
        assert_eq!(Writers::Off.width(out), 0);
        assert_eq!(Writers::Count(2).width(out), 2);
        assert_eq!(Writers::Count(MAX_WRITERS).width(out), MAX_WRITERS);
        // Only the command line refuses more than the cap; a count built
        // in code is cut down to it.
        assert_eq!(Writers::Count(MAX_WRITERS + 1).width(out), MAX_WRITERS);
        assert_eq!(Writers::Count(usize::MAX).width(out), MAX_WRITERS);
        // The threshold the phones were measured at: 1 MiB files gained
        // from writers, 100 byte ones lost.
        assert_eq!(MIN_SIZE, 1 << 20);
    }

    /// A file in a shared folder whose writer fails at its last step, after
    /// `done`: another file is at its name, and is not written over.
    fn in_the_way(dir: &Path) -> (Item, PathBuf, PathBuf) {
        let dest = dir.join("big.bin");
        fs::write(&dest, b"the person's").unwrap();
        let part = dir.join("big.bin.hatchzip-part");
        let item = Item {
            path: PathBuf::from("big.bin"),
            size: MIN_SIZE,
            kind: Kind::File,
            mode: None,
            mtime: None,
        };
        (item, dest, part)
    }

    fn assert_in_the_way(e: &anyhow::Error, dest: &Path) {
        assert!(!stands_in(e), "{e:#}");
        let found = e.chain().find_map(|c| c.downcast_ref::<engine::InTheWay>());
        assert_eq!(found.map(|w| w.0.as_path()), Some(dest), "{e:#}");
        assert!(
            format!("{e:#}").starts_with("extracting 'big.bin': "),
            "{e:#}"
        );
        assert_eq!(fs::read(dest).unwrap(), b"the person's");
    }

    /// A body that never meets the writer's failure gets it from `run`, as
    /// the writer met it, with the entry it happened to.
    #[test]
    fn run_returns_a_writer_failure_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (item, dest, part) = in_the_way(dir.path());
        let ran = run(2, Unflushed::default(), Arc::default(), &|_| {}, |pool| {
            let mut file = pool.start(&item, &dest, &part, dir.path(), true, false, false)?;
            file.send(vec![7; 16])?;
            file.done()?.wait();
            Ok(())
        });
        assert_in_the_way(&ran.unwrap_err(), &dest);
    }

    /// A body that stops with the stand-in for a writer's failure gives way
    /// to the failure itself; one that stops with its own error keeps it.
    #[test]
    fn run_puts_the_failure_before_its_stand_in() {
        let dir = tempfile::tempdir().unwrap();
        let (item, dest, part) = in_the_way(dir.path());
        let ran: Result<()> = run(2, Unflushed::default(), Arc::default(), &|_| {}, |pool| {
            let file = pool.start(&item, &dest, &part, dir.path(), true, false, false)?;
            file.done()?.wait();
            // The next file is refused with a stand-in.
            let next = pool.start(&item, &dest, &part, dir.path(), true, false, false);
            let e = next.err().expect("a start after a failure is refused");
            assert!(stands_in(&e), "{e:#}");
            Err(e.context("extracting 'other.bin'"))
        });
        assert_in_the_way(&ran.unwrap_err(), &dest);

        let dir = tempfile::tempdir().unwrap();
        let (item, dest, part) = in_the_way(dir.path());
        let ran: Result<()> = run(2, Unflushed::default(), Arc::default(), &|_| {}, |pool| {
            pool.start(&item, &dest, &part, dir.path(), true, false, false)?
                .done()?
                .wait();
            Err(anyhow!("the decoder's own error"))
        });
        assert_eq!(format!("{:#}", ran.unwrap_err()), "the decoder's own error");
    }

    #[test]
    fn writers_parse_from_the_command_line() {
        assert_eq!("auto".parse(), Ok(Writers::Auto));
        assert_eq!("off".parse(), Ok(Writers::Off));
        assert_eq!("1".parse(), Ok(Writers::Off));
        assert_eq!("4".parse(), Ok(Writers::Count(4)));
        assert_eq!("16".parse(), Ok(Writers::Count(16)));
        assert!("17".parse::<Writers>().is_err());
        assert!("many".parse::<Writers>().is_err());
    }
}
