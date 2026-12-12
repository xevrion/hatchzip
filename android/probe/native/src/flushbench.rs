//! How to flush many files where each flush is a FUSE round trip.
//!
//! On the phones measured so far a small file in shared storage cost about
//! 3 ms whether it was flushed or not, so the engine's per-file flush may be
//! cheap or may be most of the time depending on how it is issued. This
//! times the ways the engine could issue it, on the same files:
//!
//! - `each`: write a file, flush it, close it, next file. What the engine
//!   does on Android today.
//! - `deferred`: write and close every file, then reopen each by name and
//!   flush it. What `DEFER_FILE_SYNC` does at the end of a batch.
//! - `parallel`: as `deferred`, with the flushes spread over a few threads.
//! - `parallel_each`: a few threads, each writing and flushing its share of
//!   the files one by one, as the engine's worker threads would.
//! - `parallel_each_wide`: the same on more threads (8 by default), as the
//!   engine's worker threads write a batch of many small files on a phone
//!   with 8 cores. Against `each`, whether that is slower on FUSE.
//! - `end`: no flush per file, one `syncfs` at the end. Not durable through
//!   FUSE; the floor the others are measured against.
//!
//! Every mode ends with one flush of the folder. Each mode gets a folder of
//! its own inside a `run-...` folder that is removed at the end.
//!
//! Then one large file (64 MiB by default) is written two ways and flushed
//! once: `one_serial`, in 1 MiB chunks one after another, as one thread
//! writes it, and `one_parallel`, the same chunks written at their offsets
//! (`pwrite`) by a few threads, each taking every Nth chunk. Whether several
//! threads writing one file are faster than one is what decides if the
//! engine should split a single large file between writers.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::dircheck::RUN_PREFIX;
use crate::{Ctx, platform};

const SUITE: &str = "flush";
pub const MODES: [&str; 6] = [
    "each",
    "deferred",
    "parallel",
    "parallel_each",
    "parallel_each_wide",
    "end",
];

/// The ways one large file is written.
pub const ONE_MODES: [&str; 2] = ["one_serial", "one_parallel"];

/// The chunk one large file is written in.
const CHUNK: usize = 1 << 20;

pub struct Opts {
    pub small_files: u64,
    pub small_size: usize,
    pub large_files: u64,
    pub large_size: usize,
    pub threads: usize,
    /// Threads for `parallel_each_wide`.
    pub wide: usize,
    /// Size of the one large file; 0 leaves it out.
    pub one_size: u64,
}

/// One set of files: how many and how big.
struct Load {
    name: &'static str,
    files: u64,
    size: usize,
}

/// What one mode took, split where the flushing starts.
struct Timing {
    write: Duration,
    flush: Duration,
    syncfs: Option<io::Result<()>>,
}

pub fn run(ctx: &mut Ctx, dir: &Path, opts: &Opts) {
    if let Err(err) = fs::create_dir(dir)
        && !(err.kind() == io::ErrorKind::AlreadyExists && dir.is_dir())
    {
        ctx.emit(
            ctx.line(SUITE, "scratch_folder")
                .fail(&err)
                .str("path", &dir.to_string_lossy()),
        );
        return;
    }
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let work = dir.join(format!("{RUN_PREFIX}flush-{}-{stamp}", std::process::id()));
    let made = fs::create_dir(&work);
    ctx.emit(
        ctx.line(SUITE, "mkdir")
            .outcome(&made)
            .str("path", &work.to_string_lossy()),
    );
    if made.is_err() {
        return;
    }

    let loads = [
        Load {
            name: "small",
            files: opts.small_files,
            size: opts.small_size,
        },
        Load {
            name: "large",
            files: opts.large_files,
            size: opts.large_size,
        },
    ];
    let mut summary = ctx
        .line(SUITE, "summary")
        .ok()
        .num("threads", opts.threads as u64)
        .num("wide", opts.wide as u64);
    for load in &loads {
        if !fits(ctx, &work, load) {
            for mode in MODES {
                ctx.emit(
                    ctx.line(SUITE, &format!("{}_{mode}", load.name))
                        .skipped("too little free space"),
                );
            }
            continue;
        }
        summary = summary
            .num(&format!("{}_files", load.name), load.files)
            .num(&format!("{}_file_size", load.name), load.size as u64);
        for mode in MODES {
            let threads = match mode {
                "parallel_each_wide" => opts.wide,
                _ => opts.threads,
            };
            let rate = one(ctx, &work, load, mode, threads);
            summary = summary.float(&format!("{}_{mode}", load.name), rate);
        }
    }
    if opts.one_size > 0 {
        let load = Load {
            name: "one",
            files: 1,
            size: opts.one_size as usize,
        };
        if fits(ctx, &work, &load) {
            summary = summary.num("one_size", opts.one_size);
            for mode in ONE_MODES {
                let rate = one_file(ctx, &work, opts.one_size, mode, opts.threads);
                summary = summary.float(&format!("{mode}_mb_per_s"), rate);
            }
        } else {
            for mode in ONE_MODES {
                ctx.emit(ctx.line(SUITE, mode).skipped("too little free space"));
            }
        }
    }
    ctx.emit(summary);

    let removed = fs::remove_dir_all(&work);
    ctx.emit(ctx.line(SUITE, "cleanup").outcome(&removed));
}

/// Each mode writes the whole load once and deletes it before the next, so
/// it needs the load once, plus room to spare.
fn fits(ctx: &mut Ctx, work: &Path, load: &Load) -> bool {
    const SPARE: u64 = 256 << 20;
    let need = load.files.saturating_mul(load.size.max(4096) as u64);
    let available = File::open(work)
        .and_then(|handle| platform::space(&handle))
        .map(|space| space.blocks_available.saturating_mul(space.fragment_size));
    match available {
        Ok(available) if available < need.saturating_add(SPARE) => {
            ctx.emit(
                ctx.line(SUITE, &format!("{}_space", load.name))
                    .wrong("too little free space")
                    .num("needed", need.saturating_add(SPARE))
                    .num("available", available),
            );
            false
        }
        // No figure: go ahead, the writes report their own errors.
        _ => true,
    }
}

/// Runs one mode on one load, emits its line and returns files per second
/// (0 when it failed).
fn one(ctx: &mut Ctx, work: &Path, load: &Load, mode: &str, threads: usize) -> f64 {
    let folder = work.join(format!("{}_{mode}", load.name));
    let data = vec![0x5au8; load.size];
    let started = Instant::now();
    let result = timed(&folder, load.files, &data, mode, threads);
    let took = started.elapsed();
    let deleting = Instant::now();
    let removed = fs::remove_dir_all(&folder);
    let delete = deleting.elapsed();

    let check = format!("{}_{mode}", load.name);
    let secs = took.as_secs_f64();
    let (rate, line) = match &result {
        Ok(timing) => {
            let rate = if secs > 0.0 {
                load.files as f64 / secs
            } else {
                0.0
            };
            let bytes = load.files as f64 * load.size as f64;
            let line = ctx
                .line(SUITE, &check)
                .ok()
                .ms("write_ms", timing.write)
                .ms("flush_ms", timing.flush)
                .float("files_per_s", rate)
                .float(
                    "mb_per_s",
                    if secs > 0.0 { bytes / secs / 1e6 } else { 0.0 },
                );
            let line = match &timing.syncfs {
                Some(Ok(())) => line.flag("syncfs_ok", true),
                Some(Err(err)) => line
                    .flag("syncfs_ok", false)
                    .str("syncfs_err", &err.to_string()),
                None => line,
            };
            (rate, line)
        }
        Err(err) => (0.0, ctx.line(SUITE, &check).fail(err)),
    };
    let line = line
        .str("mode", mode)
        .num("files", load.files)
        .num("file_size", load.size as u64)
        .num(
            "threads",
            if mode.starts_with("parallel") {
                threads as u64
            } else {
                1
            },
        )
        .ms("ms", took)
        .float(
            "ms_per_file",
            if load.files > 0 {
                secs * 1000.0 / load.files as f64
            } else {
                0.0
            },
        )
        .ms("delete_ms", delete)
        .flag("delete_ok", removed.is_ok());
    ctx.emit(line);
    rate
}

/// Writes one file of `size` bytes in `mode` and flushes it once; emits its
/// line and returns MB per second (0 when it failed).
fn one_file(ctx: &mut Ctx, work: &Path, size: u64, mode: &str, threads: usize) -> f64 {
    let path = work.join(format!("{mode}.bin"));
    let threads = match mode {
        "one_parallel" => threads.max(1),
        _ => 1,
    };
    let started = Instant::now();
    let result = write_one(&path, size, threads);
    let took = started.elapsed();
    let removed = fs::remove_file(&path);
    let secs = took.as_secs_f64();
    let rate = match (&result, secs > 0.0) {
        (Ok(_), true) => size as f64 / secs / 1e6,
        _ => 0.0,
    };
    let line = match &result {
        Ok(flush) => ctx
            .line(SUITE, mode)
            .ok()
            .ms("write_ms", took.saturating_sub(*flush))
            .ms("flush_ms", *flush)
            .float("mb_per_s", rate),
        Err(err) => ctx.line(SUITE, mode).fail(err),
    };
    ctx.emit(
        line.str("mode", mode)
            .num("file_size", size)
            .num("chunk", CHUNK as u64)
            .num("threads", threads as u64)
            .ms("ms", took)
            .flag("delete_ok", removed.is_ok()),
    );
    rate
}

/// Creates `path` and writes `size` bytes to it in [`CHUNK`]s, chunk `i` by
/// thread `i % threads` at its own offset, then flushes it and its folder.
/// Returns how long the flush took.
fn write_one(path: &Path, size: u64, threads: usize) -> io::Result<Duration> {
    use std::os::unix::fs::FileExt as _;

    let file = File::create(path)?;
    let data = vec![0x5au8; CHUNK];
    let chunks = size.div_ceil(CHUNK as u64);
    let file = &file;
    let data = &data;
    spread(chunks, threads, &|index| {
        let at = index * CHUNK as u64;
        let len = (size - at).min(CHUNK as u64) as usize;
        file.write_all_at(&data[..len], at)
    })?;
    let flushing = Instant::now();
    file.sync_all()?;
    File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(flushing.elapsed())
}

fn name(folder: &Path, index: u64) -> PathBuf {
    folder.join(format!("f{index:07}.bin"))
}

fn write(path: &Path, data: &[u8], flush: bool) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(data)?;
    if flush {
        file.sync_all()?;
    }
    Ok(())
}

/// Reopens a closed file by name and flushes it, as a deferred flush does.
fn reflush(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Runs `job` on every index, split into `threads` interleaved shares.
fn spread(
    files: u64,
    threads: usize,
    job: &(dyn Fn(u64) -> io::Result<()> + Sync),
) -> io::Result<()> {
    let threads = threads.max(1) as u64;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|first| {
                scope.spawn(move || {
                    let mut index = first;
                    while index < files {
                        job(index)?;
                        index += threads;
                    }
                    Ok(())
                })
            })
            .collect();
        handles.into_iter().try_for_each(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("panicked")))
        })
    })
}

fn timed(folder: &Path, files: u64, data: &[u8], mode: &str, threads: usize) -> io::Result<Timing> {
    fs::create_dir(folder)?;
    let started = Instant::now();
    let flush_each = matches!(mode, "each" | "parallel_each" | "parallel_each_wide");
    if mode.starts_with("parallel_each") {
        spread(files, threads, &|index| {
            write(&name(folder, index), data, true)
        })?;
    } else {
        for index in 0..files {
            write(&name(folder, index), data, flush_each)?;
        }
    }
    let write_took = started.elapsed();

    let flushing = Instant::now();
    let mut syncfs = None;
    match mode {
        "deferred" => {
            for index in 0..files {
                reflush(&name(folder, index))?;
            }
        }
        "parallel" => spread(files, threads, &|index| reflush(&name(folder, index)))?,
        "end" => syncfs = Some(platform::syncfs(&File::open(folder)?)),
        _ => {}
    }
    File::open(folder)?.sync_all()?;
    Ok(Timing {
        write: write_took,
        flush: flushing.elapsed(),
        syncfs,
    })
}
