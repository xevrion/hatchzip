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
/// no locks and answers `ENOSYS`, so there the lock is taken on a file in
/// the state folder named after the archive's device and inode. That stops
/// two runs on the archive that share a state folder; the app and the command
/// line keep theirs in different folders, so it doesn't stop one of each.
pub fn open_exclusive(path: &Path) -> io::Result<super::Exclusive> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    hold_exclusive(file)
}

/// [`open_exclusive`] on an archive the caller already opened, such as a
/// document picked through the system picker: `flock` where the storage has
/// it, the stand-in lock in the state folder where it answers `ENOSYS`.
pub fn hold_exclusive(file: File) -> io::Result<super::Exclusive> {
    super::unix::refuse_append(&file)?;
    match lock(&file) {
        // A caller's copy of the descriptor shares this lock and may
        // outlive the run.
        Ok(()) => Ok(super::Exclusive::from(file).released_by(super::unix::unlock)),
        // The stand-in is a file of its own, closed with the run.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP)) => {
            let stand_in = lock_in_state_dir(&file)?;
            Ok(super::Exclusive::new(file, Some(stand_in)))
        }
        Err(e) => Err(e),
    }
}

/// `flock` without waiting; `WouldBlock` when another run holds it.
fn lock(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: the descriptor is open for as long as `file` is.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => Err(io::ErrorKind::WouldBlock.into()),
            _ => Err(e),
        };
    }
}

pub use super::unix::android_name_problem as name_problem;

/// A volume's name as UnRAR takes it. Its bindings pass a wide name on every
/// system but Linux proper, Android included, where `linux.rs`'s narrow one
/// does not fit. Names here are UTF-8, so nothing is lost.
#[cfg(feature = "rar")]
pub struct RarName(Vec<unrar_ng_sys::WCHAR>);

#[cfg(feature = "rar")]
impl RarName {
    pub fn new(path: &Path) -> io::Result<Self> {
        let text = path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        if text.contains('\0') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut wide: Vec<unrar_ng_sys::WCHAR> =
            text.chars().map(|c| c as unrar_ng_sys::WCHAR).collect();
        wide.push(0);
        Ok(Self(wide))
    }

    pub fn open_data(&self, mode: std::ffi::c_uint) -> unrar_ng_sys::OpenArchiveDataEx {
        unrar_ng_sys::OpenArchiveDataEx::new(self.0.as_ptr(), mode)
    }
}

/// Shared storage refuses names other systems take, so an entry with one is
/// extracted under a name it takes ([`crate::renames::Renames`]).
pub fn safe_name(name: &str, n: u32) -> Option<String> {
    Some(super::unix::android_safe_name(name, n))
}

/// Never known to keep apart names that differ only in case. Samsung's
/// `Download` folder treats `a.txt` and `A.TXT` as one file, and the FUSE
/// layer in front of shared storage hides the casefold flag `linux.rs` reads.
/// Deciding by path (`/storage/emulated`, a FUSE mount) was left out: SD cards
/// and USB drives mount elsewhere and may fold case too, and only the app's
/// private folder is known to keep it, which costs nothing to give up, since
/// all it loses is an archive whose names differ only in case, refused before
/// anything is touched instead of extracted.
///
/// `ignores_case` stays as `linux.rs` has it (unknown, so no): it decides
/// whether two archive paths are one record, and on a phone whose `Download`
/// keeps case, `a.zip` and `A.zip` are two archives.
pub fn case_sensitive(_dir: &Path) -> bool {
    false
}

/// The identity to hold a file to once it is read, given the one it was
/// listed with. Reading a file just written to shared storage can move its
/// change time by a few milliseconds, with nothing having edited it: 8 of
/// 24,000 files on a Samsung S25. So a byte is read here, and a new change
/// time is taken when everything else is as listed. An edit after this still
/// moves it again.
pub fn settled_identity(file: &File, listed: super::Identity) -> super::Identity {
    use std::os::unix::fs::FileExt;
    let _ = file.read_at(&mut [0], 0);
    match file_identity(file) {
        Ok(now)
            if now
                == (super::Identity {
                    ctime: now.ctime,
                    ..listed
                }) =>
        {
            now
        }
        _ => listed,
    }
}

/// Whether `file` is on the file system `path` is on. A document picked
/// through the system picker comes opened on the file system under shared
/// storage (`/data/media`), while the output path goes through the FUSE
/// mount over it (`/storage/emulated`), so their device numbers differ on
/// one and the same disk, and nothing cut from the archive would count as
/// freed for the output. Where they differ, the file is looked up again on
/// that mount by the path its descriptor names
/// ([`super::unix::android_fuse_path`]): when that is a file with the
/// descriptor's inode number (the FUSE daemon passes them through) and is on
/// the device of `path`, both are on that one mount and so on the one volume
/// behind it. An SD card or USB drive is a mount of its own, with its own
/// device number. The length is not compared: the daemon keeps a file's
/// attributes for as long as it likes, and a cut made through the descriptor
/// leaves the old length showing on the mount. FUSE gives no `f_fsid` to
/// compare instead: it is 0 on every mount.
pub fn file_on_filesystem_of(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if super::unix::file_on_filesystem_of(file, path) {
        return true;
    }
    let (Ok(held), Ok(out)) = (file.metadata(), std::fs::metadata(path)) else {
        return false;
    };
    let named = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let Some(on_mount) = named.ok().and_then(|p| super::unix::android_fuse_path(&p)) else {
        return false;
    };
    std::fs::metadata(on_mount).is_ok_and(|m| {
        m.is_file() && held.is_file() && m.ino() == held.ino() && m.dev() == out.dev()
    })
}

/// Shared storage is a FUSE file system that refuses symbolic links, and
/// they are made last, after the archive is gone, so an archive holding one
/// is refused up front instead.
pub const SYMLINKS: bool = false;

/// Locks `locks/<device>-<inode>` in the state folder for `archive`. The
/// file stays behind when the run ends; only the lock on it goes.
fn lock_in_state_dir(archive: &File) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    let dir = crate::chosen::state_dir()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "this storage can't lock the archive and there is no state folder to lock it in",
            )
        })?
        .join("locks");
    std::fs::create_dir_all(&dir)?;
    let meta = archive.metadata()?;
    let stand_in = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{:x}-{:x}", meta.dev(), meta.ino())))?;
    lock(&stand_in)?;
    Ok(stand_in)
}

/// An app has no home folder to keep state in, and nothing should be
/// written before the app has said where with `session::set_state_dir`,
/// so there is none yet.
pub fn state_dir() -> Option<std::path::PathBuf> {
    None
}

/// Shared storage is a FUSE file system, where `syncfs` does not reach the
/// disk, so each file is flushed on its own.
pub const SYNC_EACH_FILE: bool = true;

/// A phone shares its memory with every other app, and the system ends a
/// background app that takes too much, so blocks decoded ahead get half
/// of what a desktop gives them: three xz `-6` blocks (24 MiB of output and
/// an 8 MiB dictionary each), the one being handed out included.
pub const DECODE_AHEAD_BYTES: u64 = 96 << 20;

/// The largest LZMA2 dictionary a resume point inside an xz block saves:
/// checking a saved state holds up to four copies of it in memory for a
/// moment, about 64 MiB at this size, where a desktop allows 64 MiB each.
pub const SNAPSHOT_DICT_MAX: u32 = 16 << 20;

/// The largest dictionary a solid RAR may have to be extracted in place: a
/// resume point holds two in memory while it is checked, where a desktop
/// allows 1 GiB each.
#[cfg(feature = "rar")]
pub const RAR_DICT_MAX: u64 = 32 << 20;

pub fn sync_batch(_output: &Path) -> io::Result<()> {
    Ok(())
}

/// Never needed: ext4 and F2FS, which hold a phone's storage, answer
/// `held_elsewhere` without a flush, and FUSE has no answer.
pub fn flush_to_ask(_dir: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Four on the primary shared storage (`/storage/emulated`), a FUSE file
/// system where every create and flush is a round trip: four threads each
/// writing their own 1 MiB files were about twice as fast as one there on a
/// OnePlus 15 and a Samsung S25. Four is the only number of threads
/// measured. SD cards and USB drives are FUSE too, but were not measured,
/// so none there. In app-private storage, plain f2fs, four were slower on
/// the OnePlus and faster on the S25, so none there either.
pub fn parallel_writers(out: &Path) -> Option<usize> {
    let primary = std::fs::canonicalize(out).is_ok_and(|p| p.starts_with("/storage/emulated"));
    (primary && unreliable_filesystem(out) == Some(super::FUSE)).then_some(4)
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

/// As on Linux (see `linux.rs`), with `posix_fadvise64` for the same reason
/// as `fallocate64` above: 32-bit Android's `off_t` would leave any range
/// past 2 GiB in the cache.
pub fn drop_cached(file: &File, offset: u64, len: u64) -> io::Result<()> {
    super::linux::droppable(file)?;
    let (start, end) = super::linux::folio_bounds(offset, len);
    let (Ok(at), Ok(span)) = (i64::try_from(start), i64::try_from(end - start)) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if len == 0 {
        return Ok(());
    }
    // SAFETY: plain call on an open descriptor.
    match unsafe { libc::posix_fadvise64(file.as_raw_fd(), at, span, libc::POSIX_FADV_DONTNEED) } {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

/// Android keeps no saved password list; the app has its own prompt.
#[cfg(feature = "keychain")]
pub(crate) fn keychain() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    Err(keyring_core::Error::NotSupportedByStore(
        "Android has no saved password list".into(),
    ))
}

#[cfg(feature = "keychain")]
pub(crate) fn keychain_sandbox() -> Option<&'static str> {
    None
}

/// The store takes no settings for its items here.
#[cfg(feature = "keychain")]
pub(crate) fn keychain_modifiers() -> &'static [(&'static str, &'static str)] {
    &[]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_new_change_time_is_taken_as_settled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "a").unwrap();
        let file = File::open(&path).unwrap();
        let now = file_identity(&file).unwrap();
        let listed = super::super::Identity {
            ctime: (now.ctime.0 - 1, 0),
            ..now
        };
        assert_eq!(settled_identity(&file, listed), now);
        let mut edited = [listed; 3];
        edited[0].size += 1;
        edited[1].mtime.0 -= 1;
        edited[2].file += 1;
        for other in edited {
            assert_eq!(settled_identity(&file, other), other);
        }
    }

    #[test]
    fn the_state_folder_lock_keeps_a_second_run_off_until_the_first_ends() {
        let named = std::env::temp_dir().join("hatchzip-test-named-state");
        crate::chosen::name_state_dir(named);
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("game.7z");
        std::fs::write(&archive, b"7z").unwrap();
        let first = File::open(&archive).unwrap();
        let held = lock_in_state_dir(&first).unwrap();
        let second = File::open(&archive).unwrap();
        assert_eq!(
            lock_in_state_dir(&second).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
        assert!(lock_in_state_dir(&second).is_ok());
    }
}
