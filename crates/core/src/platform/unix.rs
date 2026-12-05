//! Shared by Linux and macOS.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::SystemTime;

#[cfg(feature = "rar")]
pub(crate) fn decode_rar_path(name: &[unrar_ng_sys::WCHAR]) -> Option<String> {
    name.iter().map(|&c| char::from_u32(c as u32)).collect()
}

pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

/// Opens the archive for writing and makes sure no other HatchZip run has it.
/// The lock is advisory, so it never gets in the way of our own readers.
pub fn open_exclusive(path: &Path) -> io::Result<File> {
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Creates `path` for reading and writing, failing if anything is already
/// there. `O_EXCL` alone refuses a link at `path`; `O_NOFOLLOW` says so
/// twice, so no change elsewhere can make this write through one.
pub fn create_new_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Opens an existing regular file for reading and writing, failing if
/// `path` is a link or anything but a file.
pub fn open_existing_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    Ok(file)
}

/// Opens an existing regular file for reading only, failing if `path` is a
/// link or anything but a file, so a link swapped in after the folder was
/// listed is never read through.
pub fn open_read_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        // A FIFO swapped in would otherwise block the open until a writer came.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    Ok(file)
}

/// Opens an existing folder to set its mode and time, failing if `path` is
/// a link or anything but a folder.
pub fn open_folder_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

/// Locks here are advisory, so a read never fails because of one.
pub fn is_locked(_e: &io::Error) -> bool {
    false
}

/// Opens a file a run wrote, to read it back before its archive bytes are
/// freed. Nothing here refuses an open because another program has the file
/// open too, so there is nothing to wait for.
pub fn read_back_open(path: &Path) -> io::Result<File> {
    open_read_no_follow(path)
}

/// One read of a file opened by [`read_back_open`].
pub fn read_back_read(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    use std::io::Read;
    file.read(buf)
}

/// Why a file a run wrote could not be opened or read again. These systems
/// have no error of their own for a scanner's refusal, so all that can be
/// told is a file that went between being looked at and being opened.
pub fn unread_cause(e: &io::Error) -> super::Unread {
    match e.kind() {
        io::ErrorKind::NotFound => super::Unread::Removed,
        _ => super::Unread::Other,
    }
}

/// Whether a file given this mode from an archive, as [`apply_mode`] sets
/// it, can't be opened for reading by its owner.
pub fn mode_hides(mode: Option<u32>) -> bool {
    mode.is_some_and(|m| m & 0o400 == 0)
}

/// Gives the owner read and write access to a file that already has its
/// mode from the archive, so a run that stopped before committing it can
/// take it back and go on writing; finishing the file sets the mode again.
/// The caller has just checked that `path` is no link.
pub fn unlock_file(path: &Path) -> io::Result<()> {
    let mode = fs::symlink_metadata(path)?.permissions().mode();
    if mode & 0o600 == 0o600 {
        return Ok(());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777 | 0o600))
}

/// Gives the owner full access to a folder that an earlier, interrupted run
/// already set, so it can be opened and looked into to be set again. The
/// caller has just checked that `path` is no link.
pub fn unlock_folder(path: &Path) -> io::Result<()> {
    let mode = fs::symlink_metadata(path)?.permissions().mode();
    if mode & 0o700 == 0o700 {
        return Ok(());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777 | 0o700))
}

/// Bytes the file really occupies on disk. Punching a hole lowers it while
/// the length stays the same.
pub fn allocated_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.blocks() * 512)
}

/// `ftruncate` gives the space back before it returns on the filesystems
/// HatchZip runs on.
pub fn set_len_now(file: &File, len: u64) -> io::Result<()> {
    file.set_len(len)
}

/// The moment a wall-clock time names in the local zone, with the offset in
/// effect at that date rather than today's.
pub fn local_time(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<SystemTime> {
    // SAFETY: all zeros is a valid `tm`: integers, and a zone name pointer
    // that may be null.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = i32::from(year) - 1900;
    tm.tm_mon = i32::from(month) - 1;
    tm.tm_mday = day.into();
    tm.tm_hour = hour.into();
    tm.tm_min = minute.into();
    tm.tm_sec = second.into();
    // Have mktime work out whether daylight saving applied at that date.
    tm.tm_isdst = -1;
    // SAFETY: `tm` is valid and only used for this call.
    match unsafe { libc::mktime(&mut tm) } {
        // A failure, since a ZIP time can't be the second before 1970.
        -1 => None,
        // `time_t` is 32 bits on some systems.
        #[allow(clippy::unnecessary_cast)]
        secs => crate::fsutil::from_epoch_secs(secs as i64),
    }
}

/// How many names the file has on its filesystem.
pub fn link_count(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.nlink())
}

pub(crate) fn file_link_count(file: &File) -> io::Result<u64> {
    Ok(file.metadata()?.nlink())
}

#[cfg(feature = "rar")]
pub(crate) fn file_id(file: &File) -> io::Result<super::FileId> {
    // Device numbers identify mounts and can change after reconnecting a drive.
    Ok([0, file.metadata()?.ino()])
}

pub(crate) fn legacy_file_id(file: &File) -> io::Result<super::FileId> {
    let meta = file.metadata()?;
    Ok([meta.dev(), meta.ino()])
}

/// Unix filesystems take any name without `/` or NUL, which path parsing
/// already rules out, up to 255 bytes. A file is first written under its
/// name plus `.hatchzip-part`, so that has to fit too.
pub fn name_problem(name: &str) -> Option<&'static str> {
    if name.len() > 255 - ".hatchzip-part".len() {
        return Some("the name is longer than this file system allows");
    }
    None
}

/// How long `path` is, in the units [`MAX_PATH_LEN`](super::MAX_PATH_LEN)
/// counts: bytes on Unix.
pub fn path_len(path: &Path) -> usize {
    path.as_os_str().len()
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Never recreate setuid, setgid or sticky bits from an archive.
pub fn apply_mode(file: &File, mode: Option<u32>) -> io::Result<()> {
    match mode {
        Some(mode) => file.set_permissions(fs::Permissions::from_mode(mode & 0o777)),
        None => Ok(()),
    }
}

pub fn create_symlink(link: &Path, target: &Path) -> io::Result<()> {
    match fs::symlink_metadata(link) {
        Ok(_) => fs::remove_file(link)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::os::unix::fs::symlink(target, link)
}

/// A moment as local wall-clock time: year, month, day, hour, minute and
/// second, as a ZIP entry's MS-DOS time records it.
// `time_t` is 32 bits on some systems.
#[allow(clippy::unnecessary_cast)]
pub fn local_parts(t: SystemTime) -> Option<(u16, u8, u8, u8, u8, u8)> {
    let secs = crate::fsutil::epoch_secs(t)? as libc::time_t;
    // SAFETY: all zeros is a valid `tm`, as above.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to locals; `localtime_r` keeps neither.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return None;
    }
    Some((
        u16::try_from(tm.tm_year + 1900).ok()?,
        u8::try_from(tm.tm_mon + 1).ok()?,
        u8::try_from(tm.tm_mday).ok()?,
        u8::try_from(tm.tm_hour).ok()?,
        u8::try_from(tm.tm_min).ok()?,
        // A leap second reads as 60.
        u8::try_from(tm.tm_sec.min(59)).ok()?,
    ))
}

/// The Unix mode a ZIP entry records for a file, type bits included.
pub fn zip_mode(meta: &fs::Metadata) -> u32 {
    meta.mode()
}

/// The device a file is on, to tell a mount point inside a folder.
pub fn device(meta: &fs::Metadata) -> Option<u64> {
    Some(meta.dev())
}

/// A link target as a ZIP entry stores it. Unix paths already use `/`.
pub fn zip_link_target(target: &Path) -> Option<String> {
    target.to_str().map(str::to_owned)
}

/// A path as the C calls take it.
pub fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a NUL byte"))
}

/// Renames `from` to `to` only if nothing is at `to`, on a file system that
/// has no rename that refuses to replace. A hard link fails when `to`
/// exists, so it does the job where hard links work. Without them (FAT,
/// exFAT), only a check just before the rename is left.
pub fn rename_no_replace_fallback(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => {
            // The archive is complete under its name either way; a second
            // name left behind is a leftover the next run removes.
            let _ = fs::remove_file(from);
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {}
    }
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to)
}

/// Folders below the home folder that pack refuses to take whole, and the
/// home folder itself.
pub fn home_folders(extra: &[&str]) -> Vec<std::path::PathBuf> {
    let Some(home) = std::env::home_dir() else {
        return Vec::new();
    };
    let mut all: Vec<_> = extra.iter().map(|e| home.join(e)).collect();
    all.push(home);
    all
}

/// Makes a real link at `link` to the folder `target`, for tests.
#[cfg(test)]
pub fn link_folder(link: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neither helper reaches a file through a link, and creating never
    /// replaces what is already there.
    #[test]
    fn links_and_existing_files_are_never_followed_or_replaced() {
        let dir = std::env::temp_dir().join(format!("hatchzip-nofollow-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        fs::write(&file, b"kept").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let dangling = dir.join("dangling");
        std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).unwrap();

        for p in [&file, &link, &dangling] {
            let e = create_new_no_follow(p).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{}", p.display());
        }
        assert!(!dir.join("nowhere").exists());
        assert!(open_existing_no_follow(&link).is_err());
        assert!(open_existing_no_follow(&dir).is_err());
        assert!(open_existing_no_follow(&file).is_ok());
        assert_eq!(fs::read(&file).unwrap(), b"kept");
        assert!(create_new_no_follow(&dir.join("new")).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }
}
