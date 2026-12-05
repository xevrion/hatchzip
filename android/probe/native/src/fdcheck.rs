//! The checks on one open descriptor: what an extractor does to an archive.
//! It reads from it, cuts it shorter, frees ranges inside it, flushes it and
//! locks it. The descriptor is either a scratch file the folder checks made,
//! or one the probe app got from the Storage Access Framework.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Instant;

use crate::{Ctx, platform, sys};

pub const CHUNK: usize = 1 << 20;
const CHUNK_BYTES: u64 = CHUNK as u64;

/// How far the checks may go with a descriptor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Look only: nothing is written and nothing changes.
    Identity,
    /// Also truncate the file to the length it already has, which changes no
    /// byte and shows whether the descriptor may be written at all.
    WriteProbe,
    /// Overwrite the file, shrink it, punch it and leave it empty.
    Destructive,
}

pub struct Opts {
    /// How much to write; a whole number of mebibytes.
    pub bytes: u64,
    pub mode: Mode,
    /// The file outlives this run (a picked document, not our scratch file),
    /// so its inode number is worth comparing with a later run's.
    pub persistent: bool,
}

pub fn run(ctx: &mut Ctx, suite: &str, file: &File, opts: &Opts) {
    stat(ctx, suite, "fstat", file, opts.persistent);
    filesystem(ctx, suite, "fs", file);
    open_flags(ctx, suite, file);
    proc_link(ctx, suite, file, opts.persistent);
    read_head(ctx, suite, file);
    if opts.mode == Mode::Identity {
        return;
    }
    truncate_same(ctx, suite, file);
    if opts.mode == Mode::WriteProbe {
        return;
    }
    large_write(ctx, suite, file, opts.bytes);
    truncate_shrink(ctx, suite, file, opts.bytes);
    read_verify(ctx, suite, file, opts.bytes);
    flush(ctx, suite, file);
    punch(ctx, suite, file, opts.bytes);
    read_past_end(ctx, suite, file);
    lock(ctx, suite, file);
    reopen(ctx, suite, file);
    truncate_zero(ctx, suite, file);
    stat(ctx, suite, "fstat_end", file, opts.persistent);
}

pub fn stat(ctx: &mut Ctx, suite: &str, check: &str, file: &File, persistent: bool) {
    let line = ctx.line(suite, check);
    let line = match file.metadata() {
        Ok(meta) => {
            let kind = meta.file_type();
            let kind = if kind.is_file() {
                "file"
            } else if kind.is_dir() {
                "folder"
            } else if kind.is_fifo() {
                "pipe"
            } else if kind.is_socket() {
                "socket"
            } else {
                "other"
            };
            line.ok()
                .str("kind", kind)
                .id("st_dev", meta.dev())
                .id("st_ino", meta.ino())
                .num("st_size", meta.size())
                .num("st_blocks", meta.blocks())
                .num("st_nlink", meta.nlink())
                .num("st_uid", u64::from(meta.uid()))
                .str("st_mode", &format!("{:o}", meta.mode()))
                .flag("persistent", persistent)
        }
        Err(err) => line.fail(&err),
    };
    ctx.emit(line);
}

/// Free space as `statvfs` reports it, and which filesystem answers: FUSE
/// (MediaProvider) or the filesystem under it.
pub fn filesystem(ctx: &mut Ctx, suite: &str, check: &str, file: &File) {
    let line = ctx.line(suite, check);
    let line = match platform::space(file) {
        Ok(space) => {
            let line = match space.magic {
                Some(magic) => line
                    .ok()
                    .str("fs_type", &format!("{magic:#x}"))
                    .str("fs_name", fs_name(magic)),
                None => line.ok(),
            };
            line.str("fsid", &space.fsid)
                .num("f_bsize", space.block_size)
                .num("f_frsize", space.fragment_size)
                .num(
                    "bytes_total",
                    space.blocks.saturating_mul(space.fragment_size),
                )
                .num(
                    "bytes_free",
                    space.blocks_free.saturating_mul(space.fragment_size),
                )
                .num(
                    "bytes_available",
                    space.blocks_available.saturating_mul(space.fragment_size),
                )
                .num("name_max", space.name_max)
        }
        Err(err) => line.fail(&err),
    };
    ctx.emit(line);
}

fn fs_name(magic: u64) -> &'static str {
    match magic {
        0x6573_5546 => "fuse",
        0xf2f5_2010 => "f2fs",
        0xef53 => "ext4",
        0x5dca_2df5 => "sdcardfs",
        0x2011_bab0 => "exfat",
        0x4d44 => "vfat",
        0x0102_1994 => "tmpfs",
        0x794c_7630 => "overlayfs",
        0xe0f5_e1e2 => "erofs",
        0x9123_683e => "btrfs",
        0x5846_5342 => "xfs",
        0xf15f => "ecryptfs",
        0x0102_1997 => "9p",
        _ => "",
    }
}

fn open_flags(ctx: &mut Ctx, suite: &str, file: &File) {
    let line = ctx.line(suite, "open_flags");
    let line = match sys::open_flags(file) {
        Ok(flags) => {
            let access = match flags & libc::O_ACCMODE {
                libc::O_RDONLY => "r",
                libc::O_WRONLY => "w",
                libc::O_RDWR => "rw",
                _ => "",
            };
            line.ok()
                .str("access", access)
                .flag("append", flags & libc::O_APPEND != 0)
                .str("flags", &format!("{flags:#o}"))
        }
        Err(err) => line.fail(&err),
    };
    ctx.emit(line);
}

/// Where the descriptor really points: a FUSE path under `/storage`, the
/// lower filesystem under `/data/media`, or not a file at all.
fn proc_link(ctx: &mut Ctx, suite: &str, file: &File, persistent: bool) {
    let Some(link) = platform::fd_path(file.as_raw_fd()) else {
        ctx.emit(
            ctx.line(suite, "proc_link")
                .skipped("no /proc/self/fd on this system"),
        );
        ctx.emit(
            ctx.line(suite, "mount")
                .skipped("no mount table on this system"),
        );
        return;
    };
    match std::fs::read_link(&link) {
        Ok(target) => {
            let line = ctx
                .line(suite, "proc_link")
                .ok()
                .str("proc_path", &target.to_string_lossy())
                .flag("persistent", persistent);
            ctx.emit(line);
            mount(ctx, suite, &target);
        }
        Err(err) => {
            ctx.emit(ctx.line(suite, "proc_link").fail(&err));
            ctx.emit(
                ctx.line(suite, "mount")
                    .skipped("the descriptor's path is not known"),
            );
        }
    }
}

pub fn mount(ctx: &mut Ctx, suite: &str, path: &Path) {
    let line = ctx.line(suite, "mount");
    let line = match platform::mount_of(path) {
        Some(mount) => line
            .ok()
            .str("mount_point", &mount.point)
            .str("mount_fs", &mount.fs)
            .str("mount_source", &mount.source)
            .str("mount_device", &mount.device)
            .str("mount_options", &mount.options),
        None => line.skipped("no mount table readable here"),
    };
    ctx.emit(line);
}

fn read_head(ctx: &mut Ctx, suite: &str, file: &File) {
    let mut buf = [0u8; 4096];
    let started = Instant::now();
    let result = file.read_at(&mut buf, 0);
    let line = ctx
        .line(suite, "pread")
        .outcome(&result)
        .ms("ms", started.elapsed());
    let line = match result {
        Ok(n) => line.num("bytes", n as u64),
        Err(_) => line,
    };
    ctx.emit(line);
}

/// The check `hatchzip-core` would make before planning: cutting a file to
/// the length it already has changes nothing and proves the call is allowed.
fn truncate_same(ctx: &mut Ctx, suite: &str, file: &File) {
    let result = file.metadata().and_then(|meta| {
        file.set_len(meta.size())?;
        Ok(meta.size())
    });
    let line = ctx.line(suite, "ftruncate_same").outcome(&result);
    let line = match result {
        Ok(size) => line.num("size", size),
        Err(_) => line,
    };
    ctx.emit(line);
}

/// Repeatable data that does not compress, so a filesystem cannot store it
/// as nothing and `st_blocks` means what it says.
fn fill(buf: &mut [u8], chunk: u64) {
    let mut x = (chunk + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    for word in buf.chunks_exact_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        word.copy_from_slice(&x.to_le_bytes());
    }
}

/// Writes `bytes` of data and one more mebibyte for `truncate_shrink` to cut
/// off, then flushes. The figure is megabytes per second including the
/// flush, which is what a batch of an extraction costs.
fn large_write(ctx: &mut Ctx, suite: &str, file: &File, bytes: u64) {
    let mut buf = vec![0u8; CHUNK];
    let started = Instant::now();
    let written = (|| {
        for chunk in 0..=bytes / CHUNK_BYTES {
            fill(&mut buf, chunk);
            file.write_all_at(&buf, chunk * CHUNK_BYTES)?;
        }
        Ok(())
    })();
    let write = started.elapsed();
    let flushed = Instant::now();
    let result = written.and_then(|()| file.sync_all());
    let fsync = flushed.elapsed();
    let total = bytes + CHUNK_BYTES;
    let line = ctx
        .line(suite, "large_write")
        .outcome(&result)
        .num("bytes", total)
        .ms("write_ms", write)
        .ms("fsync_ms", fsync)
        .float("mb_per_s", mb_per_s(total, started.elapsed().as_secs_f64()));
    ctx.emit(line);
}

fn mb_per_s(bytes: u64, seconds: f64) -> f64 {
    if seconds > 0.0 {
        bytes as f64 / CHUNK_BYTES as f64 / seconds
    } else {
        0.0
    }
}

fn truncate_shrink(ctx: &mut Ctx, suite: &str, file: &File, bytes: u64) {
    let before = file.metadata().map(|meta| meta.size()).unwrap_or(0);
    let started = Instant::now();
    let result = file.set_len(bytes).and_then(|()| file.metadata());
    let line = ctx.line(suite, "ftruncate_shrink");
    let line = match &result {
        Ok(meta) if meta.size() != bytes => line.wrong("the file did not get shorter"),
        other => line.outcome(other),
    };
    let line = line.ms("ms", started.elapsed()).num("size_before", before);
    let line = match result {
        Ok(meta) => line
            .num("size_after", meta.size())
            .num("st_blocks", meta.blocks()),
        Err(_) => line,
    };
    ctx.emit(line);
}

/// Reads every chunk back and compares it, with `hole` expected to be zeros.
fn verify(file: &File, bytes: u64, hole: Option<(u64, u64)>) -> io::Result<bool> {
    let mut want = vec![0u8; CHUNK];
    let mut got = vec![0u8; CHUNK];
    for chunk in 0..bytes / CHUNK_BYTES {
        let start = chunk * CHUNK_BYTES;
        fill(&mut want, chunk);
        if let Some((offset, len)) = hole {
            let from = offset.max(start);
            let to = (offset + len).min(start + CHUNK_BYTES);
            if from < to {
                want[(from - start) as usize..(to - start) as usize].fill(0);
            }
        }
        file.read_exact_at(&mut got, start)?;
        if got != want {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Speed here is from the page cache, which the probe cannot drop; the point
/// of the check is that what was written is what comes back.
fn read_verify(ctx: &mut Ctx, suite: &str, file: &File, bytes: u64) {
    let started = Instant::now();
    let result = verify(file, bytes, None);
    let line = ctx.line(suite, "read_verify");
    let line = match &result {
        Ok(false) => line.wrong("the data read back differs from what was written"),
        other => line.outcome(other),
    };
    let line = line
        .num("bytes", bytes)
        .ms("ms", started.elapsed())
        .float("mb_per_s", mb_per_s(bytes, started.elapsed().as_secs_f64()))
        .flag("cached", true);
    ctx.emit(line);
}

fn flush(ctx: &mut Ctx, suite: &str, file: &File) {
    let started = Instant::now();
    let result = file.sync_all();
    ctx.emit(
        ctx.line(suite, "fsync")
            .outcome(&result)
            .ms("ms", started.elapsed()),
    );
    let started = Instant::now();
    let result = file.sync_data();
    ctx.emit(
        ctx.line(suite, "fdatasync")
            .outcome(&result)
            .ms("ms", started.elapsed()),
    );
}

/// The question behind partial extraction of a solid block: does punching a
/// hole give the blocks back, or only pretend to.
fn punch(ctx: &mut Ctx, suite: &str, file: &File, bytes: u64) {
    if !platform::CAN_PUNCH {
        ctx.emit(
            ctx.line(suite, "punch_hole")
                .skipped("no fallocate on this system"),
        );
        return;
    }
    // Whole filesystem blocks, with data left on both sides.
    const UNIT: u64 = 64 * 1024;
    let offset = (bytes / 4 / UNIT).max(1) * UNIT;
    let len = (bytes / 2 / UNIT).max(1) * UNIT;
    let before = file.metadata().map(|meta| meta.blocks()).unwrap_or(0);
    let started = Instant::now();
    let result = platform::punch_hole(file, offset, len);
    let took = started.elapsed();
    let line = ctx
        .line(suite, "punch_hole")
        .outcome(&result)
        .ms("ms", took);
    if result.is_err() {
        ctx.emit(
            line.num("offset", offset)
                .num("len", len)
                .num("blocks_before", before),
        );
        return;
    }
    // Flushed before looking, so a filesystem that frees lazily has had its
    // chance.
    let flushed = file.sync_all();
    let after = file.metadata();
    let content = verify(file, bytes, Some((offset, len)));
    let line = line
        .num("offset", offset)
        .num("len", len)
        .num("blocks_before", before)
        .flag("fsync_ok", flushed.is_ok())
        .flag("content_ok", matches!(content, Ok(true)));
    let line = match after {
        Ok(meta) => line
            .num("blocks_after", meta.blocks())
            .flag("blocks_dropped", meta.blocks() < before)
            .num("freed_bytes", before.saturating_sub(meta.blocks()) * 512)
            .flag("size_kept", meta.size() == bytes),
        Err(_) => line,
    };
    ctx.emit(line);
}

/// The zip reader scans from the end of the archive and relies on a read
/// past the end returning nothing, not an error.
fn read_past_end(ctx: &mut Ctx, suite: &str, file: &File) {
    let size = file.metadata().map(|meta| meta.size()).unwrap_or(0);
    let mut buf = [0u8; 4096];
    let result = file.read_at(&mut buf, size + CHUNK_BYTES);
    let line = ctx.line(suite, "pread_past_end");
    let line = match &result {
        Ok(n) if *n != 0 => line.wrong("a read past the end returned data"),
        other => line.outcome(other),
    };
    ctx.emit(line);
}

fn lock(ctx: &mut Ctx, suite: &str, file: &File) {
    let result = sys::flock(file, libc::LOCK_EX | libc::LOCK_NB);
    ctx.emit(ctx.line(suite, "flock").outcome(&result));
    if result.is_ok() {
        let _ = sys::flock(file, libc::LOCK_UN);
    }
}

/// UnRAR opens archives by name, so the only way to hand it a descriptor is
/// the path `/proc/self/fd/N`. A second open is also what shows whether
/// `flock` keeps another opener out.
fn reopen(ctx: &mut Ctx, suite: &str, file: &File) {
    let checks = [
        "proc_fd_reopen_read",
        "proc_fd_reopen_write",
        "flock_conflict",
    ];
    let Some(path) = platform::fd_path(file.as_raw_fd()) else {
        for check in checks {
            ctx.emit(
                ctx.line(suite, check)
                    .skipped("no /proc/self/fd on this system"),
            );
        }
        return;
    };
    let read = OpenOptions::new().read(true).open(&path);
    reopened(ctx, suite, checks[0], file, &read);
    let write = OpenOptions::new().read(true).write(true).open(&path);
    reopened(ctx, suite, checks[1], file, &write);

    let Some(second) = write.ok().or(read.ok()) else {
        ctx.emit(
            ctx.line(suite, checks[2])
                .skipped("the descriptor could not be reopened"),
        );
        return;
    };
    let line = ctx.line(suite, checks[2]);
    let line = match sys::flock(file, libc::LOCK_EX | libc::LOCK_NB) {
        Err(err) => line.fail(&err),
        Ok(()) => {
            let result = sys::flock(&second, libc::LOCK_EX | libc::LOCK_NB);
            let line = match &result {
                Err(err) if err.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                    line.ok().flag("second_blocked", true)
                }
                Err(err) => line.fail(err).flag("second_blocked", false),
                Ok(()) => line
                    .wrong("a second open took the same lock")
                    .flag("second_blocked", false),
            };
            if result.is_ok() {
                let _ = sys::flock(&second, libc::LOCK_UN);
            }
            let _ = sys::flock(file, libc::LOCK_UN);
            line
        }
    };
    ctx.emit(line);
}

fn reopened(ctx: &mut Ctx, suite: &str, check: &str, file: &File, second: &io::Result<File>) {
    let line = ctx.line(suite, check).outcome(second);
    let line = match second {
        Ok(second) => {
            let same = match (file.metadata(), second.metadata()) {
                (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
                _ => false,
            };
            let mut buf = [0u8; 16];
            line.flag("same_file", same)
                .flag("reads", second.read_at(&mut buf, 0).is_ok())
        }
        Err(_) => line,
    };
    ctx.emit(line);
}

/// How a finished volume ends: cut to nothing by the engine, then deleted by
/// whoever is allowed to delete it.
fn truncate_zero(ctx: &mut Ctx, suite: &str, file: &File) {
    let started = Instant::now();
    let result = file
        .set_len(0)
        .and_then(|()| file.sync_all())
        .and_then(|()| file.metadata());
    let line = ctx.line(suite, "ftruncate_zero");
    let line = match &result {
        Ok(meta) if meta.size() != 0 => line.wrong("the file is not empty"),
        other => line.outcome(other),
    };
    let line = line.ms("ms", started.elapsed());
    let line = match result {
        Ok(meta) => line
            .num("size_after", meta.size())
            .num("st_blocks", meta.blocks()),
        Err(_) => line,
    };
    ctx.emit(line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_differ_and_repeat() {
        let mut a = vec![0u8; 4096];
        let mut b = vec![0u8; 4096];
        fill(&mut a, 0);
        fill(&mut b, 1);
        assert_ne!(a, b);
        fill(&mut b, 0);
        assert_eq!(a, b);
        assert!(a.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn known_filesystems_have_names() {
        assert_eq!(fs_name(0x6573_5546), "fuse");
        assert_eq!(fs_name(0xf2f5_2010), "f2fs");
        assert_eq!(fs_name(0xef53), "ext4");
        assert_eq!(fs_name(1), "");
    }
}
