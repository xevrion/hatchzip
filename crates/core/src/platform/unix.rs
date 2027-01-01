//! Shared by Linux, Android and macOS.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

// `WCHAR` is `u32` on ARM Android, where the cast is a no-op, and `i32`
// elsewhere.
#[cfg(feature = "rar")]
#[allow(clippy::unnecessary_cast)]
pub(crate) fn decode_rar_path(name: &[unrar_ng_sys::WCHAR]) -> Option<String> {
    name.iter().map(|&c| char::from_u32(c as u32)).collect()
}

/// UnRAR reads a volume handed over open through its descriptor.
pub const RAR_HELD: bool = true;

/// The descriptor UnRAR takes over for a volume handed over open. UnRAR
/// closes it.
#[cfg(feature = "rar")]
pub(crate) fn rar_descriptor(file: File) -> std::ffi::c_int {
    use std::os::fd::IntoRawFd;
    file.into_raw_fd()
}

/// A different group can give the wrong people access even with the same mode.
pub(super) fn edit_owner(original: &File, copy: &File) -> io::Result<fs::Permissions> {
    let before = original.metadata()?;
    let after = copy.metadata()?;
    let uid = (before.uid() != after.uid()).then_some(before.uid());
    let gid = (before.gid() != after.gid()).then_some(before.gid());
    if uid.is_some() || gid.is_some() {
        std::os::unix::fs::fchown(copy, uid, gid)?;
    }
    Ok(before.permissions())
}

pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

/// Whether the open `file` is on the file system that holds `path`.
pub fn file_on_filesystem_of(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

/// Every write to a file opened for appending lands at its end, whatever
/// offset it names, which would put a cut or a rebuilt index in the wrong
/// place.
pub(crate) fn refuse_append(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for as long as `file` is.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::O_APPEND != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it was opened for appending; open it for reading and writing",
        ));
    }
    Ok(())
}

/// Whether `file` was opened for reading and writing, asked without writing
/// anything: a write of nothing would still change its times.
pub fn opened_for_writing(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for as long as `file` is.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & libc::O_ACCMODE == libc::O_RDWR)
}

/// Takes the lock [`open_exclusive`] takes, on an archive the caller already
/// opened. `flock` itself rather than `File::try_lock`, which the standard
/// library leaves unsupported on Android. A file system without locks
/// answers `ENOSYS` or `EOPNOTSUPP`, which is passed on. A descriptor opened
/// for appending is refused.
#[cfg(not(target_os = "android"))]
pub fn hold_exclusive(file: File) -> io::Result<super::Exclusive> {
    use std::os::fd::AsRawFd;
    refuse_append(&file)?;
    loop {
        // SAFETY: the descriptor is open for as long as `file` is.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            // The caller's descriptor shares this lock and outlives the run.
            return Ok(super::Exclusive::from(file).released_by(unlock));
        }
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => Err(io::ErrorKind::WouldBlock.into()),
            _ => Err(e),
        };
    }
}

/// Lets go of the `flock` on `file`'s open file, which every other copy of
/// its descriptor shares, so the lock goes with the run and not with the
/// last of them.
pub(crate) fn unlock(file: &File) {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for as long as `file` is. A failure
    // leaves the lock to the closing of the last copy.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

/// Opens the archive for writing and makes sure no other HatchZip run has it.
/// The lock is advisory, so it never gets in the way of our own readers.
#[cfg(not(target_os = "android"))]
pub fn open_exclusive(path: &Path) -> io::Result<super::Exclusive> {
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file.into()),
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

/// Opens a file pack is about to read and then remove. Unix has no way to
/// keep other programs from writing to it meanwhile, so this is
/// [`open_read_no_follow`]; pack compares the file's identity instead.
pub fn open_source(path: &Path) -> io::Result<File> {
    open_read_no_follow(path)
}

fn identity_of(meta: &fs::Metadata) -> super::Identity {
    super::Identity {
        size: meta.len(),
        mtime: (meta.mtime(), meta.mtime_nsec() as u32),
        ctime: (meta.ctime(), meta.ctime_nsec() as u32),
        file: meta.ino(),
        volume: meta.dev(),
    }
}

/// The identity of an open file.
pub fn file_identity(file: &File) -> io::Result<super::Identity> {
    file.metadata().map(|m| identity_of(&m))
}

/// `listed`, or what the file's identity became by reading a byte of it, on
/// a system where that alone can move the change time. See Android's.
#[cfg(not(target_os = "android"))]
pub fn settled_identity(_file: &File, listed: super::Identity) -> super::Identity {
    listed
}

/// The identity of whatever is at `path`, a link itself and never what it
/// points to.
pub fn path_identity(path: &Path) -> io::Result<super::Identity> {
    fs::symlink_metadata(path).map(|m| identity_of(&m))
}

/// [`path_identity`] from metadata already read without following a link.
pub fn meta_identity(_path: &Path, meta: &fs::Metadata) -> io::Result<super::Identity> {
    Ok(identity_of(meta))
}

/// How many names a regular file has, from metadata already read.
pub fn names(_path: &Path, meta: &fs::Metadata) -> io::Result<u64> {
    Ok(meta.nlink())
}

/// Whether the file belongs to someone other than whoever runs this, in
/// which case extraction gives it back to the wrong owner.
pub fn foreign_owner(meta: &fs::Metadata) -> bool {
    // SAFETY: reads the process's own user ID.
    meta.uid() != unsafe { libc::geteuid() }
}

/// Whether every user of the computer may read the file, which a password
/// file must not allow.
pub fn others_can_read(meta: &fs::Metadata) -> bool {
    meta.mode() & 0o004 != 0
}

/// Extraction makes symbolic links again here, so a link packed and removed
/// comes back as a link.
pub const LINKS_COME_BACK: bool = true;

/// The names of the extended attributes of the item at `path`, a link's own
/// and never its target's. Empty where the file system has none.
pub fn xattr_names(
    path: &Path,
    list: fn(*const libc::c_char, *mut libc::c_char, usize) -> isize,
) -> io::Result<Vec<String>> {
    let c = c_path(path)?;
    loop {
        // A null buffer of length zero asks for the size needed.
        let need = list(c.as_ptr(), std::ptr::null_mut(), 0);
        if need < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                // The file system keeps no attributes, or not for this kind
                // of file.
                Some(libc::ENOTSUP | libc::EPERM) => Ok(Vec::new()),
                _ => Err(e),
            };
        }
        if need == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; need as usize];
        let got = list(c.as_ptr(), buf.as_mut_ptr().cast(), buf.len());
        if got < 0 {
            // The list grew between the two calls.
            if io::Error::last_os_error().raw_os_error() == Some(libc::ERANGE) {
                continue;
            }
            return Err(io::Error::last_os_error());
        }
        buf.truncate(got as usize);
        return Ok(buf
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .collect());
    }
}

/// "extended attributes (a, b and 2 more)", for a refusal.
pub fn describe_xattrs(names: &[String]) -> String {
    let shown: Vec<&str> = names.iter().take(2).map(String::as_str).collect();
    let more = match names.len() - shown.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("extended attributes ({}{more})", shown.join(", "))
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

/// Opens a finished file by its name to flush it. No other program can
/// keep it from being opened here. For reading only: `fsync` needs no
/// more, and a file the archive gives no write permission refuses more.
pub fn flush_open(path: &Path) -> io::Result<File> {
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

/// Gives the owner read and write access to the regular file at `path`
/// without following a link there, and returns the mode it had, for
/// [`set_mode_no_follow`] to put back, or `None` if nothing changed. A file
/// whose mode lets its owner do nothing cannot be opened to change it
/// through a handle, so the change goes by name, with `AT_SYMLINK_NOFOLLOW`.
pub fn unlock_file_no_follow(path: &Path) -> io::Result<Option<u32>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o600 == 0o600 {
        return Ok(None);
    }
    set_mode_no_follow(path, mode & 0o777 | 0o600)?;
    Ok(Some(mode))
}

/// Sets the mode of `path` itself, never of what a link there points at.
pub fn set_mode_no_follow(path: &Path, mode: u32) -> io::Result<()> {
    let c = c_path(path)?;
    // SAFETY: `c` is a NUL-terminated path that outlives the call.
    let done = unsafe {
        libc::fchmodat(
            libc::AT_FDCWD,
            c.as_ptr(),
            mode as libc::mode_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if done == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // A C library before glibc 2.32 cannot set a mode without following a
    // link at all. Only a regular file is ever passed here, so it is set
    // after checking the name is still no link. The two codes are one on
    // Linux and two on macOS.
    let unsupported = e
        .raw_os_error()
        .is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP);
    if unsupported && fs::symlink_metadata(path)?.is_file() {
        return fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    Err(e)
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

/// The largest allocation unit the space plan believes from `statvfs`. Some
/// file systems report a record or transfer size there instead, such as
/// ZFS's 128 KiB to 16 MiB records or CephFS's 4 MiB objects, and a small
/// file takes far less. exFAT's 128 KiB clusters on large drives are real.
pub const MAX_ALLOCATION_UNIT: u64 = 1 << 20;

/// The unit the file system holding `dir` allocates file data in: a file of
/// one byte takes this much. `statvfs` reports it as `f_frsize`; some file
/// systems leave that zero and give `f_bsize` alone.
pub fn allocation_unit(dir: &Path) -> io::Result<u64> {
    let path = c_path(dir)?;
    // SAFETY: all zeros is a valid `statvfs`, which the call fills, and the
    // path outlives the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Both are `c_ulong`, which is 32 bits on 32-bit Android.
    #[allow(clippy::unnecessary_cast)]
    let (frsize, bsize) = (st.f_frsize as u64, st.f_bsize as u64);
    Ok(if frsize == 0 { bsize } else { frsize })
}

/// `ftruncate` gives the space back before it returns on the filesystems
/// HatchZip runs on.
pub fn set_len_now(file: &File, len: u64) -> io::Result<()> {
    file.set_len(len)
}

/// Reads at `offset` without the file's position, so threads can share one
/// handle on the archive.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

/// How much of the file one drop of its cached pages covers in [`Uncached`].
const UNCACHED_STRIDE: u64 = 64 << 20;

/// One pass of reads of one file from the disk, past the system's cache. A
/// decoding that fails is done a second time before HatchZip calls the entry
/// damaged, and a second read answered from the cache would return whatever
/// wrong bytes a bad read left there.
///
/// The pages of the next [`UNCACHED_STRIDE`] bytes are dropped before a read
/// that starts outside what this pass dropped already, so the read has to go
/// to the disk. Reads inside it are plain reads: any page of it cached since
/// the drop was read from the disk during this pass. Dropping per stride
/// rather than per read keeps the kernel's readahead, which a drop around
/// every read of a few KiB threw away, so each read faulted and read ahead
/// again. Make a new one for each pass and each file.
#[derive(Default)]
pub struct Uncached {
    /// The range this pass dropped last, and whether it could.
    dropped: Option<(u64, u64, bool)>,
}

impl Uncached {
    /// Reads at `offset` and says whether the read went to the disk. Where
    /// the pages can't be dropped (see [`super::drop_cached`]) the read is
    /// made through the cache and returns `false`, and the engine then takes
    /// nothing that read for proof of damage.
    pub fn read_at(
        &mut self,
        file: &File,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<(usize, bool)> {
        let end = offset.saturating_add(buf.len() as u64);
        let past = match self.dropped {
            Some((from, to, past)) if from <= offset && end <= to => past,
            _ => {
                let span = (buf.len() as u64).max(UNCACHED_STRIDE);
                let past = super::drop_cached(file, offset, span).is_ok();
                self.dropped = Some((offset, offset.saturating_add(span), past));
                past
            }
        };
        Ok((read_at(file, buf, offset)?, past))
    }
}

pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

pub fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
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

pub(crate) fn file_id(file: &File) -> io::Result<super::FileId> {
    // Device numbers identify mounts and can change after reconnecting a drive.
    Ok([0, file.metadata()?.ino()])
}

/// Unix filesystems take any name without `/` or NUL, which path parsing
/// already rules out, up to 255 bytes. A file is first written under its
/// name plus `.hatchzip-part`, or under a shorter name when that does not
/// fit; see `engine::working_path`.
#[cfg(not(target_os = "android"))]
pub fn name_problem(name: &str) -> Option<&'static str> {
    if super::android_rules_forced() {
        return android_name_problem(name);
    }
    if name.len() > 255 {
        return Some("the name is longer than this file system allows");
    }
    None
}

/// The path on Android's shared storage FUSE mount,
/// `/storage/emulated/<user>/...`, of a file a descriptor names by another
/// of the paths the same storage is mounted under: `/data/media/<user>/...`
/// (the disk under the mount, which an app can't look into) or
/// `/mnt/<view>/<n>/emulated/<user>/...`. A path already on the mount comes
/// back as it is; any other, such as an SD card's, gives `None`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn android_fuse_path(named: &Path) -> Option<PathBuf> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let named = named.to_str()?;
    let rest = if let Some(rest) = named.strip_prefix("/storage/emulated/") {
        rest
    } else if let Some(rest) = named.strip_prefix("/data/media/") {
        rest
    } else {
        let mut parts = named.strip_prefix("/mnt/")?.splitn(4, '/');
        let view = parts.next()?;
        let n = parts.next()?;
        let known = matches!(
            view,
            "pass_through" | "user" | "installer" | "androidwritable"
        );
        if !known || !digits(n) || parts.next()? != "emulated" {
            return None;
        }
        parts.next()?
    };
    let (user, path) = rest.split_once('/')?;
    if !digits(user) || path.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!("/storage/emulated/{user}/{path}")))
}

/// The Unix rule plus what Android's shared storage refuses on top: the
/// characters `: ? * " | \ < >` and control characters fail with `EPERM`,
/// and a name ending in a dot is created and then can be neither listed nor
/// deleted. Trailing spaces are taken.
pub fn android_name_problem(name: &str) -> Option<&'static str> {
    if name.len() > 255 {
        return Some("the name is longer than this file system allows");
    }
    if name.contains([':', '?', '*', '"', '|', '\\', '<', '>']) {
        return Some("Android's shared storage does not allow : ? * \" | \\ < or > in a name");
    }
    if name.chars().any(|c| c.is_ascii_control()) {
        return Some("Android's shared storage does not allow control characters in a name");
    }
    if name.ends_with('.') {
        return Some("Android's shared storage cannot hold a name that ends in a dot");
    }
    None
}

/// The desktop refuses what [`name_problem`] refuses, as before; only the
/// debug knob that applies Android's rules renames instead.
#[cfg(not(target_os = "android"))]
pub fn safe_name(name: &str, n: u32) -> Option<String> {
    super::android_rules_forced().then(|| android_safe_name(name, n))
}

/// A name shared storage takes for `name`, which [`android_name_problem`]
/// refuses, numbered `name (n)` from `n` = 2 on. Each refused character
/// becomes its full-width form, which looks the same to a person and keeps
/// apart names that differ only there, where `_` would merge `a:b` and
/// `a?b`. Trailing dots go. A name too long is cut on a character boundary,
/// keeping its extension.
pub fn android_safe_name(name: &str, n: u32) -> String {
    const MAX: usize = 255;
    let mapped: String = name
        .chars()
        .map(|c| match c {
            ':' => '\u{ff1a}',
            '?' => '\u{ff1f}',
            '*' => '\u{ff0a}',
            '"' => '\u{ff02}',
            '|' => '\u{ff5c}',
            '\\' => '\u{ff3c}',
            '<' => '\u{ff1c}',
            '>' => '\u{ff1e}',
            // Control characters become their Control Pictures, `\t` as `␉`.
            '\u{7f}' => '\u{2421}',
            c if c.is_ascii_control() => char::from_u32(0x2400 + c as u32).unwrap_or('_'),
            c => c,
        })
        .collect();
    let mapped = mapped.trim_end_matches('.');
    let mapped = if mapped.is_empty() { "_" } else { mapped };
    // A dot at the start makes a hidden name, not an extension.
    let (stem, ext) = match mapped.rfind('.') {
        Some(i) if i > 0 && mapped.len() - i <= 16 => mapped.split_at(i),
        _ => (mapped, ""),
    };
    let number = if n > 1 {
        format!(" ({n})")
    } else {
        String::new()
    };
    let room = MAX - ext.len() - number.len();
    let mut cut = stem.len().min(room);
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem = stem[..cut].trim_end_matches('.');
    let stem = if stem.is_empty() { "_" } else { stem };
    format!("{stem}{number}{ext}")
}

/// Whether a symbolic link can be made where the output goes. Shared storage
/// on Android cannot hold one.
#[cfg(not(target_os = "android"))]
pub const SYMLINKS: bool = true;

/// Only Windows marks downloaded files, in a stream these systems lack.
pub fn download_mark(_archive: &Path) -> io::Result<Option<Vec<u8>>> {
    Ok(None)
}

/// See [`download_mark`]: there is never a mark to give here.
pub fn mark_download(_file: &File, _mark: &[u8]) -> io::Result<()> {
    Ok(())
}

/// A path as messages show it, which here is the path itself.
pub fn shown_path(path: &Path) -> String {
    path.display().to_string()
}

/// How long one name is, in the units the 255 a name may have counts:
/// bytes on Unix, as [`name_problem`] counts them.
pub fn name_len(name: &std::ffi::OsStr) -> usize {
    name.len()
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

/// Opens the folder `dirs` below `root`, each folder in turn without
/// following a link, so whatever is done through the handle happens in
/// the folder that was walked, even if a folder on the way is swapped for
/// a link meanwhile. `root` itself is the folder as named, which may be
/// reached through a link, such as `/tmp` on macOS.
fn open_beneath<'a>(
    root: &Path,
    dirs: impl Iterator<Item = &'a std::ffi::OsStr>,
) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let mut dir: OwnedFd = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)?
        .into();
    for part in dirs {
        let part =
            std::ffi::CString::new(part.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: `dir` is open and the name is terminated.
        let next = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, owned by nothing else.
        dir = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(dir)
}

/// The folder holding `rel` below `root`, opened as [`open_beneath`] does,
/// and `rel`'s last name. Only plain names are taken on the way.
fn parent_beneath(
    root: &Path,
    rel: &Path,
) -> io::Result<(std::os::fd::OwnedFd, std::ffi::CString)> {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(p) => parts.push(p),
            Component::CurDir => {}
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    let last = parts.pop().ok_or(io::ErrorKind::InvalidInput)?;
    let dir = open_beneath(root, parts.into_iter())?;
    let last = std::ffi::CString::new(last.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    Ok((dir, last))
}

/// Makes `out/link` a hard link to `out/target`. Both folders are walked
/// from `out` without following a link, and the link is made through
/// their handles, so a folder on either path swapped for a link after the
/// engine checked it cannot point the link at a file somewhere else, or
/// put it there.
pub fn hard_link_beneath(out: &Path, target: &Path, link: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let (tdir, tname) = parent_beneath(out, target)?;
    let (ldir, lname) = parent_beneath(out, link)?;
    // SAFETY: both folders are open and both names terminated. Flags 0:
    // a link at the target's name is linked itself, never followed.
    if unsafe {
        libc::linkat(
            tdir.as_raw_fd(),
            tname.as_ptr(),
            ldir.as_raw_fd(),
            lname.as_ptr(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Removes the file or link `name` (components joined by `/`) below `root`
/// if it is still what `compared` describes. Every folder on the way is
/// opened in turn without following a link, and the check and the removal
/// both go through the last one's handle, so a link put in a folder's
/// place meanwhile leads nowhere else. Between the check and the removal
/// nothing holds the name: a file put there in that instant would go.
pub fn remove_same(root: &Path, name: &str, compared: &super::Identity) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let (dirs, last) = match name.rsplit_once('/') {
        Some((dirs, last)) => (dirs, last),
        None => ("", name),
    };
    let dir = open_beneath(
        root,
        dirs.split('/')
            .filter(|p| !p.is_empty())
            .map(std::ffi::OsStr::new),
    )?;
    let last = std::ffi::CString::new(last).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: all zeros is a valid `stat`, which the call fills.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is open, the name is terminated and `st` is a local.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            last.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // Every field is an integer of some width, which differs by system.
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    let now = super::Identity {
        size: st.st_size as u64,
        mtime: (st.st_mtime as i64, st.st_mtime_nsec as u32),
        ctime: (st.st_ctime as i64, st.st_ctime_nsec as u32),
        file: st.st_ino as u64,
        volume: st.st_dev as u64,
    };
    if now != *compared {
        return Ok(false);
    }
    // Unix has no unlink by open file handle. The directory descriptor
    // pins the parent, but a concurrent swap of the last name between
    // fstatat and unlinkat is still possible, including during merge cleanup.
    // SAFETY: as above. Without `AT_REMOVEDIR` a folder is never removed.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), last.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

/// Flushes a file that was just renamed into place. The flush of its
/// folder, which [`crate::fsutil::write_atomic`] does, is what makes a
/// rename durable here, so there is nothing more to do.
pub fn flush_renamed(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Renames `from` to `to`, replacing what is at `to` like `fs::rename`.
/// The folder flush the callers run is what makes the new name durable
/// here, so `flush` changes nothing.
pub fn rename_flushed(from: &Path, to: &Path, _flush: bool) -> io::Result<()> {
    fs::rename(from, to)
}

/// Whether the journal save on `dir`'s volume also orders an earlier rename
/// there. Unix folders are flushed after the renames, so the skip is unused.
pub fn journal_save_orders_renames(_dir: &Path) -> bool {
    true
}

/// Makes a symbolic link where nothing is, failing with `AlreadyExists`
/// where something is.
pub fn create_symlink_new(link: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Whether the symlink at `path` is one this run made, pointing at
/// `target` as the archive names it.
pub fn symlink_is_ours(path: &Path, target: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
        && fs::read_link(path).is_ok_and(|t| t == target)
}

/// Whether two paths name one file, as a hard link and its target do.
pub fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    id(a).is_some_and(|x| Some(x) == id(b))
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
/// exFAT), the name is taken with an empty file first, which fails if
/// anything is there, and the rename then replaces only that file.
pub fn rename_no_replace_fallback(from: &Path, to: &Path) -> io::Result<()> {
    fallback_with(from, to, |f, t| fs::hard_link(f, t), || {})
}

/// Errors from `link` that mean the file system has no hard links at all,
/// as on FAT and exFAT. Any other error is a real failure.
pub fn no_hard_links(e: &io::Error) -> bool {
    // Android's shared storage and its app folders refuse every link with
    // EACCES, measured on two phones.
    if cfg!(target_os = "android") && e.raw_os_error() == Some(libc::EACCES) {
        return true;
    }
    // ENOTSUP and EOPNOTSUPP are one code on Linux and two on macOS.
    e.raw_os_error().is_some_and(|code| {
        code == libc::EPERM
            || code == libc::ENOTSUP
            || code == libc::EOPNOTSUPP
            || code == libc::ENOSYS
    })
}

/// [`rename_no_replace_fallback`] with the link call and a step run once
/// the name is taken passed in, so tests can give each error and let
/// another program write at `to` in between.
fn fallback_with(
    from: &Path,
    to: &Path,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    taken: impl FnOnce(),
) -> io::Result<()> {
    match link(from, to) {
        Ok(()) => {
            // The file is complete under its name either way; a second
            // name left behind is a leftover the next run removes.
            let _ = fs::remove_file(from);
            return Ok(());
        }
        Err(e) if no_hard_links(&e) => {}
        Err(e) => return Err(e),
    }
    // `O_EXCL` fails if anything is at `to`, even on FAT, so no other
    // program's file can be there once this succeeds.
    let held = create_new_no_follow(to)?;
    let ours = file_identity(&held)?;
    taken();
    // Another program that opened the name without `O_EXCL` meanwhile
    // wrote into this file, or replaced it: either way what is at `to` now
    // is theirs, and is left alone.
    match path_identity(to) {
        Ok(now) if now.file == ours.file && now.volume == ours.volume && now.size == 0 => {}
        _ => return Err(io::ErrorKind::AlreadyExists.into()),
    }
    if held.metadata()?.len() != 0 {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    drop(held);
    fs::rename(from, to).inspect_err(|_| {
        if path_identity(to).is_ok_and(|now| now.file == ours.file && now.size == 0) {
            let _ = fs::remove_file(to);
        }
    })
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

    /// A name's length as the 255 a name may have counts it: bytes.
    #[test]
    fn a_name_is_measured_as_this_system_counts_it() {
        use std::ffi::OsStr;
        assert_eq!(name_len(OsStr::new(&"\u{65e5}".repeat(100))), 300);
        assert_eq!(name_len(OsStr::new(&"\u{e9}".repeat(200))), 400);
        assert_eq!(name_len(OsStr::new(&"e".repeat(255))), 255);
    }
    use super::*;

    #[test]
    fn android_paths_of_shared_storage_map_to_its_fuse_mount() {
        let mapped = |p: &str| android_fuse_path(Path::new(p)).map(|p| p.display().to_string());
        let want = Some("/storage/emulated/0/Download/a.zip".to_string());
        for p in [
            "/storage/emulated/0/Download/a.zip",
            "/data/media/0/Download/a.zip",
            "/mnt/pass_through/0/emulated/0/Download/a.zip",
            "/mnt/user/0/emulated/0/Download/a.zip",
            "/mnt/installer/0/emulated/0/Download/a.zip",
            "/mnt/androidwritable/0/emulated/0/Download/a.zip",
        ] {
            assert_eq!(mapped(p), want, "{p}");
        }
        assert_eq!(
            mapped("/mnt/pass_through/10/emulated/10/x"),
            Some("/storage/emulated/10/x".to_string())
        );
        for p in [
            "/storage/1234-ABCD/Download/a.zip",
            "/mnt/pass_through/0/1234-ABCD/a.zip",
            "/mnt/media_rw/1234-ABCD/a.zip",
            "/mnt/other/0/emulated/0/a.zip",
            "/mnt/user/x/emulated/0/a.zip",
            "/data/media/0",
            "/data/media/obb/a.zip",
            "/storage/emulated/0/",
            "/sdcard/Download/a.zip",
            "relative/a.zip",
        ] {
            assert_eq!(mapped(p), None, "{p}");
        }
    }

    #[test]
    fn android_refuses_what_its_storage_cannot_create() {
        for name in [
            "a:b",
            "a?",
            "*",
            "say \"hi\"",
            "a|b",
            "a\\b",
            "dots.",
            "a<b",
            "a>b",
            "tab\there",
            "del\u{7f}",
        ] {
            assert!(android_name_problem(name).is_some(), "{name} accepted");
        }
        for name in ["a.txt", ".hidden", "a b", "trailing ", "caf\u{e9}"] {
            assert!(android_name_problem(name).is_none(), "{name} refused");
        }
        assert!(android_name_problem(&"a".repeat(300)).is_some());
        // Only the length rule applies unless Android's are asked for.
        #[cfg(not(target_os = "android"))]
        assert!(name_problem("a:b").is_none() || super::super::android_rules_forced());
        #[cfg(not(target_os = "android"))]
        assert!(safe_name("a:b", 1).is_none() || super::super::android_rules_forced());
    }

    #[test]
    fn android_safe_names_are_names_android_takes() {
        let cases = [
            ("a:b.txt", 1, "a\u{ff1a}b.txt"),
            ("what?.txt", 1, "what\u{ff1f}.txt"),
            ("q\"*|\\", 1, "q\u{ff02}\u{ff0a}\u{ff5c}\u{ff3c}"),
            ("<a>.txt", 1, "\u{ff1c}a\u{ff1e}.txt"),
            ("tab\there\u{7f}", 1, "tab\u{2409}here\u{2421}"),
            ("end...", 1, "end"),
            ("...", 1, "_"),
            ("a:b.txt", 2, "a\u{ff1a}b (2).txt"),
            ("dir.", 3, "dir (3)"),
            (".hidden:", 2, ".hidden\u{ff1a} (2)"),
        ];
        for (name, n, want) in cases {
            assert_eq!(android_safe_name(name, n), want, "{name} {n}");
        }
        for name in [
            "a".repeat(300),
            format!("{}.jpeg", ":".repeat(200)),
            format!("{}.", "\u{e9}".repeat(130)),
        ] {
            for n in [1, 2, 1000] {
                let safe = android_safe_name(&name, n);
                assert!(android_name_problem(&safe).is_none(), "{safe}");
            }
        }
        assert!(android_safe_name(&format!("{}.jpeg", ":".repeat(200)), 1).ends_with(".jpeg"));
    }

    /// A folder with `from` holding "ours", for the fallback rename tests.
    fn rename_dir() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.part");
        fs::write(&from, b"ours").unwrap();
        let to = dir.path().join("to");
        (dir, from, to)
    }

    fn errno(n: i32) -> impl FnOnce(&Path, &Path) -> io::Result<()> {
        move |_, _| Err(io::Error::from_raw_os_error(n))
    }

    /// Only the errors that mean "no hard links here" lead to the rename;
    /// any other one is returned and nothing moves.
    #[test]
    fn a_link_failure_is_returned_unless_links_are_unsupported() {
        for n in [libc::EIO, libc::EACCES, libc::ENOSPC, libc::EXDEV] {
            if cfg!(target_os = "android") && n == libc::EACCES {
                continue;
            }
            let (_dir, from, to) = rename_dir();
            let e = fallback_with(&from, &to, errno(n), || {}).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(n));
            assert_eq!(fs::read(&from).unwrap(), b"ours");
            assert!(
                fs::symlink_metadata(&to).is_err(),
                "renamed after errno {n}"
            );
        }
        for n in [libc::EPERM, libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS] {
            let (_dir, from, to) = rename_dir();
            fallback_with(&from, &to, errno(n), || {}).unwrap();
            assert_eq!(fs::read(&to).unwrap(), b"ours");
            assert!(fs::symlink_metadata(&from).is_err());
        }
    }

    /// Where there are no links, a file another program writes at the name
    /// after it was taken, or puts there in place of the empty one, is kept
    /// and reported instead of replaced.
    #[test]
    fn a_file_put_at_the_name_meanwhile_is_kept() {
        let (_dir, from, to) = rename_dir();
        let write = || fs::write(&to, b"theirs").unwrap();
        let e = fallback_with(&from, &to, errno(libc::EPERM), write).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"theirs");
        assert_eq!(fs::read(&from).unwrap(), b"ours");

        let (_dir, from, to) = rename_dir();
        let replace = || {
            fs::remove_file(&to).unwrap();
            File::create(&to).unwrap();
        };
        let e = fallback_with(&from, &to, errno(libc::EPERM), replace).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(fs::symlink_metadata(&to).unwrap().is_file());
        assert_eq!(fs::read(&from).unwrap(), b"ours");
    }

    /// A file already at the name is never replaced, with links or without.
    #[test]
    fn an_existing_file_at_the_name_is_never_replaced() {
        for no_links in [false, true] {
            let (_dir, from, to) = rename_dir();
            fs::write(&to, b"theirs").unwrap();
            let r = if no_links {
                fallback_with(&from, &to, errno(libc::EPERM), || {})
            } else {
                rename_no_replace_fallback(&from, &to)
            };
            assert_eq!(r.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&to).unwrap(), b"theirs");
            assert_eq!(fs::read(&from).unwrap(), b"ours");
        }
    }

    /// A folder on either path that is a link by the time the link is made
    /// is refused, so the link neither points at a file elsewhere nor is
    /// put there.
    #[test]
    fn a_hard_link_is_never_made_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (out, elsewhere) = (dir.path().join("out"), dir.path().join("elsewhere"));
        fs::create_dir_all(out.join("real")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(out.join("real/f"), b"entry").unwrap();
        fs::write(elsewhere.join("f"), b"not the entry").unwrap();
        // What a folder swapped for a link after the engine looked becomes.
        std::os::unix::fs::symlink(&elsewhere, out.join("swapped")).unwrap();

        let r = hard_link_beneath(&out, Path::new("swapped/f"), Path::new("l"));
        assert!(r.is_err());
        assert!(fs::symlink_metadata(out.join("l")).is_err());

        let r = hard_link_beneath(&out, Path::new("real/f"), Path::new("swapped/l"));
        assert!(r.is_err());
        assert!(fs::symlink_metadata(elsewhere.join("l")).is_err());

        hard_link_beneath(&out, Path::new("real/f"), Path::new("real/l")).unwrap();
        assert_eq!(fs::read(out.join("real/l")).unwrap(), b"entry");
        let e = hard_link_beneath(&out, Path::new("real/f"), Path::new("real/l")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    }

    /// An output folder named through a link, as `/tmp` is on macOS, is
    /// the folder it leads to: only the folders below it must be no link.
    #[test]
    fn a_hard_link_is_made_in_an_output_folder_named_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir_all(real.join("sub")).unwrap();
        fs::write(real.join("sub/f"), b"entry").unwrap();
        let named = dir.path().join("named");
        std::os::unix::fs::symlink(&real, &named).unwrap();

        hard_link_beneath(&named, Path::new("sub/f"), Path::new("sub/l")).unwrap();
        assert_eq!(fs::read(real.join("sub/l")).unwrap(), b"entry");
        let compared = path_identity(&real.join("sub/l")).unwrap();
        assert!(remove_same(&named, "sub/l", &compared).unwrap());
        assert!(fs::symlink_metadata(real.join("sub/l")).is_err());
    }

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

    /// Which pages of `file`'s first `len` bytes the system has cached.
    fn cached_pages(file: &File, len: usize) -> Vec<bool> {
        use std::os::fd::AsRawFd;
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mut vec = vec![0u8; len.div_ceil(page)];
        // SAFETY: a fresh read-only mapping that is never read through, and
        // a vector with one byte for each of its pages.
        unsafe {
            let map = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            );
            assert_ne!(map, libc::MAP_FAILED, "{}", io::Error::last_os_error());
            let got = libc::mincore(map, len, vec.as_mut_ptr().cast());
            let e = io::Error::last_os_error();
            libc::munmap(map, len);
            assert_eq!(got, 0, "mincore: {e}");
        }
        vec.iter().map(|v| v & 1 == 1).collect()
    }

    /// The file system `dir` is on and the kernel, for a failure message.
    fn where_(dir: &Path) -> String {
        let c = c_path(dir).unwrap();
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        let kind = match unsafe { libc::statfs(c.as_ptr(), &mut st) } {
            0 => format!("{:#x}", st.f_type as i64),
            _ => io::Error::last_os_error().to_string(),
        };
        let kernel = match fs::read_to_string("/proc/version") {
            Ok(v) => v.trim().to_string(),
            Err(e) => format!("no /proc/version: {e}"),
        };
        format!("file system {kind} at {}, {kernel}", dir.display())
    }

    /// A folder for a file whose cached pages can be dropped: not tmpfs,
    /// where the cache is the file and nothing is dropped, nor FUSE, an
    /// overlay or a share, where [`super::super::drop_cached`] refuses (a
    /// container's or a developer's `/tmp` can be any of them). The crate's
    /// own folder is on the disk the source was checked out to.
    fn disk_dir() -> tempfile::TempDir {
        const TMPFS: i64 = 0x0102_1994;
        let candidates = [
            std::env::temp_dir(),
            "/var/tmp".into(),
            env!("CARGO_MANIFEST_DIR").into(),
        ];
        for dir in candidates {
            let Ok(tmp) = tempfile::tempdir_in(&dir) else {
                continue;
            };
            fs::write(tmp.path().join("probe"), [1; 4096]).unwrap();
            let probe = File::open(tmp.path().join("probe")).unwrap();
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            let c = c_path(tmp.path()).unwrap();
            let tmpfs =
                unsafe { libc::statfs(c.as_ptr(), &mut st) } == 0 && st.f_type as i64 == TMPFS;
            if !tmpfs && super::super::drop_cached(&probe, 0, 1).is_ok() {
                return tmp;
            }
        }
        panic!("no folder here is on a file system whose cache can be dropped");
    }

    /// The second decoding of a damaged entry must read the archive from the
    /// disk. `mincore` shows it does: dropping a range leaves none of its
    /// pages cached, so a read that follows has to go to the disk, and the
    /// read reports it went to the disk. Pages outside the range stay, so a
    /// run's other reads are not slowed.
    #[test]
    fn an_uncached_read_goes_to_the_disk() {
        let dir = disk_dir();
        let path = dir.path().join("archive");
        let bytes: Vec<u8> = (0..8u32 << 20)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        fs::write(&path, &bytes).unwrap();
        let file = File::open(&path).unwrap();
        // Written back first: a dirty page is not dropped.
        file.sync_all().unwrap();
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        // Starts and ends inside a page, which both have to go as well, and
        // far enough from either end of the file that Linux's widening to
        // 2 MiB folios (`linux::folio_bounds`) leaves pages outside it.
        let (from, len) = ((3 << 20) + 7, 1 << 20);
        let inside = from / page..(from + len).div_ceil(page);

        assert_eq!(fs::read(&path).unwrap(), bytes);
        let cached = cached_pages(&file, bytes.len());
        assert!(cached.iter().all(|&c| c), "the test file was not cached");

        super::super::drop_cached(&file, from as u64, len as u64).unwrap();
        let cached = cached_pages(&file, bytes.len());
        let kept: Vec<usize> = inside.clone().filter(|&i| cached[i]).collect();
        assert!(
            kept.is_empty(),
            "pages left: {kept:?} of {inside:?}, {}",
            where_(dir.path())
        );
        assert!(
            cached[0] && cached[cached.len() - 1],
            "pages outside dropped"
        );

        // The read drops the same pages first, and says it did.
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let mut buf = vec![0; len];
        let read = Uncached::default()
            .read_at(&file, &mut buf, from as u64)
            .unwrap();
        assert_eq!(read, (len, true));
        assert_eq!(buf, bytes[from..from + len]);

        // Past the end it reads what is there, as `read_at` does.
        let mut buf = vec![0; 3 * page];
        let end = bytes.len() - page;
        let (n, past) = Uncached::default()
            .read_at(&file, &mut buf, end as u64)
            .unwrap();
        assert_eq!(buf[..n], bytes[end..]);
        assert!(
            past,
            "a read that runs past the end was taken from the cache"
        );
    }

    /// One pass drops a stride ahead of its first read, not the pages around
    /// every read: pages far past the first read are gone after it, and a
    /// later read inside the stride leaves the pages cached since alone,
    /// since they came from the disk in this pass. A read that starts before
    /// the stride, or runs past its end, is outside it and drops again, as
    /// does a new pass. Each check looks at a page far from the read, which
    /// the read and its readahead do not bring back.
    #[test]
    fn an_uncached_pass_drops_a_stride_once() {
        let dir = disk_dir();
        let path = dir.path().join("archive");
        let stride = UNCACHED_STRIDE as usize;
        let bytes: Vec<u8> = (0..(stride + (8 << 20)) as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        fs::write(&path, &bytes).unwrap();
        let file = File::open(&path).unwrap();
        file.sync_all().unwrap();
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let cached = |at: usize| cached_pages(&file, bytes.len())[at / page];
        let recache = || {
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert!(cached(bytes.len() - 1), "the test file was not cached");
        };
        let mut pass = Uncached::default();
        let read = |pass: &mut Uncached, at: usize, len: usize| {
            let mut buf = vec![0; len];
            assert_eq!(
                pass.read_at(&file, &mut buf, at as u64).unwrap(),
                (len, true)
            );
            assert_eq!(buf, bytes[at..at + len]);
        };

        // The first read drops the stride ahead of it: [from, to).
        let (from, to) = (4 << 20, (4 << 20) + stride);
        let middle = from + stride / 2;
        recache();
        read(&mut pass, from, 4096);
        assert!(!cached(middle), "the stride ahead of the read was kept");

        // Inside it, nothing is dropped.
        recache();
        read(&mut pass, from + 4096, 4096);
        assert!(cached(middle), "a read inside the stride dropped it again");

        // A read that starts before it drops a new stride from there.
        recache();
        read(&mut pass, from - 4096, 4096);
        assert!(
            !cached(middle),
            "a read before the stride was taken as inside it"
        );
        let to = to - 4096;

        // So does one that runs past its end, from where it starts.
        recache();
        read(&mut pass, to - 100, 200);
        let ahead = to + (4 << 20);
        assert!(
            !cached(ahead),
            "a read past the stride's end was taken as inside it"
        );
        assert!(
            cached(middle),
            "the read past the end dropped before itself"
        );

        // A new pass drops again.
        recache();
        read(&mut Uncached::default(), to - 100, 200);
        assert!(!cached(ahead), "a new pass did not drop the stride");
    }
}
