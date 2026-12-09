//! Android. The kernel is Linux, so everything not here comes from
//! `linux.rs`; what is here is what bionic or Android's storage does
//! differently.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

pub use super::linux::*;

/// Opens the archive for writing and makes sure no other HatchZip run has it.
/// The lock is advisory, so it never gets in the way of our own readers.
/// The standard library's `File::try_lock` is unsupported on Android, so
/// this asks for the same `flock` itself. Shared storage (`/sdcard`) has
/// no locks and answers `ENOSYS`, so the archive is opened unlocked there
/// rather than refused; two runs on one archive at once go unnoticed there.
pub fn open_exclusive(path: &Path) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    loop {
        // SAFETY: the descriptor is open for as long as `file` is.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => Err(io::ErrorKind::WouldBlock.into()),
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL) => Ok(file),
            _ => Err(e),
        };
    }
}

pub use super::unix::android_name_problem as name_problem;

/// Shared storage is a FUSE file system that refuses symbolic links, and
/// they are made last, after the archive is gone, so an archive holding one
/// is refused up front instead.
pub const SYMLINKS: bool = false;

/// An app has no home folder to keep state in, and nothing should be
/// written before the app has said where with `session::set_state_dir`,
/// so there is none yet.
pub fn state_dir() -> Option<std::path::PathBuf> {
    None
}

/// Shared storage is a FUSE file system, where `syncfs` does not reach the
/// disk, so each file is flushed on its own.
pub const SYNC_EACH_FILE: bool = true;

pub fn sync_batch(_output: &Path) -> io::Result<()> {
    Ok(())
}

/// Frees `len` bytes at `offset` without changing the file's length. Returns
/// `Ok(false)` when the filesystem can't, as Android 11's shared storage
/// can't. The kernel zeroes partial blocks at either end and frees the
/// whole ones in between, so the range needs no alignment.
///
/// `fallocate64` rather than `fallocate`, whose `off_t` is 32 bits on 32-bit
/// Android and would stop at 2 GiB.
pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    if len == 0 {
        return Ok(true);
    }
    let (Ok(off), Ok(len)) = (i64::try_from(offset), i64::try_from(len)) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    loop {
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        // SAFETY: the descriptor is open for as long as `file` is.
        if unsafe { libc::fallocate64(file.as_raw_fd(), mode, off, len) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EOPNOTSUPP | libc::ENOSYS) => return Ok(false),
            _ => return Err(e),
        }
    }
}
