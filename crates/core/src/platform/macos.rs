use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

#[cfg(feature = "rar")]
pub(crate) use super::unix::decode_rar_path;
#[cfg(feature = "rar")]
pub(crate) use super::unix::file_id;
pub(crate) use super::unix::{file_link_count, legacy_file_id};

pub use super::unix::{
    allocated_bytes, apply_mode, create_new_no_follow, create_symlink, device, is_locked,
    link_count, local_parts, local_time, mode_hides, name_problem, open_exclusive,
    open_existing_no_follow, open_folder_no_follow, open_read_no_follow, path_len, read_back_open,
    read_back_read, same_filesystem, set_len_now, sync_dir, unlock_file, unlock_folder,
    unread_cause, zip_link_target, zip_mode,
};

/// Renames `from` to `to`, failing with `AlreadyExists` instead of
/// replacing a file already at `to`.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (super::unix::c_path(from)?, super::unix::c_path(to)?);
    // SAFETY: both strings outlive the call, which keeps neither.
    if unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // A file system that has no exclusive rename, such as some network
        // and FAT volumes.
        Some(libc::ENOTSUP | libc::EINVAL) => super::unix::rename_no_replace_fallback(from, to),
        _ => Err(e),
    }
}

/// `~/Library/Application Support/HatchZip`.
pub fn state_dir() -> Option<std::path::PathBuf> {
    Some(super::absolute_env("HOME")?.join("Library/Application Support/HatchZip"))
}

/// `SF_DATALESS`: an iCloud Drive or File Provider placeholder whose data
/// is in the cloud. Reading it downloads it. libc does not have the name.
const SF_DATALESS: u32 = 0x4000_0000;

/// Why pack can't read this item faithfully, when it is a file whose data
/// is somewhere else.
pub fn special_file(_path: &Path, meta: &std::fs::Metadata) -> Option<&'static str> {
    use std::os::macos::fs::MetadataExt;
    (meta.st_flags() & SF_DATALESS != 0).then_some(
        "a cloud placeholder whose data is not on this Mac; download it first, or move it out \
         of the folder",
    )
}

/// `PATH_MAX` is 1024 bytes on macOS, including the terminating NUL;
/// `.hatchzip-part` is added to a file's path while it is written.
pub const MAX_PATH_LEN: usize = 1023 - ".hatchzip-part".len();

/// macOS has no `syncfs`. `File::sync_all` issues `F_FULLFSYNC` there, which
/// is the only call that gets data past the drive's own cache.
pub const SYNC_EACH_FILE: bool = true;

pub fn sync_batch(_output: &Path) -> io::Result<()> {
    Ok(())
}

/// Whether this system can treat different names as one file on a case-sensitive
/// filesystem. APFS and HFS+ do: names equal after Unicode normalization are one
/// file, such as U+212A KELVIN SIGN and `K`.
pub const NORMALIZES_NAMES: bool = true;

/// Whether `dir` is known to keep apart names that differ only in case. Only
/// APFS and HFS+ are taken at their word: a network or FUSE volume reports
/// what its server claims.
pub fn case_sensitive(dir: &Path) -> bool {
    dir_case_sensitive(dir) == Some(true)
}

/// Whether `dir` is known to ignore case. Unknown volumes answer false.
pub fn ignores_case(dir: &Path) -> bool {
    dir_case_sensitive(dir) == Some(false)
}

fn dir_case_sensitive(dir: &Path) -> Option<bool> {
    use std::os::unix::fs::OpenOptionsExt;

    // Folders only: opening a FIFO found here would wait for a writer.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)
        .ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(f.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    // SAFETY: the kernel fills `f_fstypename` with a terminated name.
    let kind = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
    match kind.to_bytes() {
        b"apfs" | b"hfs" => {
            // SAFETY: only reads a limit of the open folder.
            match unsafe { libc::fpathconf(f.as_raw_fd(), libc::_PC_CASE_SENSITIVE) } {
                1 => Some(true),
                0 => Some(false),
                _ => None,
            }
        }
        b"msdos" | b"exfat" => Some(false),
        _ => None,
    }
}

fn block_size(file: &File) -> io::Result<u64> {
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(st.f_bsize).max(512))
}

/// Frees `len` bytes at `offset` without changing the file's length. Returns
/// `Ok(false)` when the filesystem can't (HFS+, FAT32, exFAT). `F_PUNCHHOLE`
/// refuses ranges that aren't whole blocks, so the range shrinks inwards to
/// block boundaries: punching less than asked is always safe.
pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    let bs = block_size(file)?;
    let start = offset.next_multiple_of(bs);
    let end = (offset + len) / bs * bs;
    if start >= end {
        return Ok(true);
    }
    let (Ok(off), Ok(len)) = (i64::try_from(start), i64::try_from(end - start)) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let arg = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: off,
        fp_length: len,
    };
    loop {
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &arg) } != -1 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            // APFS answers ENOSPC for a file that shares blocks with a clone:
            // punching it would need new space instead of freeing any.
            // macOS 27's FAT32 driver (fskit) answers ENOTTY, where older
            // releases answered ENOTSUP.
            Some(libc::ENOTSUP | libc::EINVAL | libc::ENOSPC | libc::ENOTTY) => {
                return Ok(false);
            }
            _ => return Err(e),
        }
    }
}

/// APFS allocates 4 KiB blocks; 64 KiB leaves a margin for anything coarser.
pub fn punch_margin(_dir: &Path) -> u64 {
    64 << 10
}

/// `F_PUNCHHOLE` rounds the start up and the end down to the block size, so
/// the block holding the end stays, and the next punch reaches its start
/// from 64 KiB before. APFS and HFS+ blocks are never larger than that.
pub fn punch_overlap(_dir: &Path) -> u64 {
    64 << 10
}

/// Folders pack refuses to take as a source, or a source that holds one:
/// the system's own, and the home folder whole.
pub fn system_folders() -> Vec<std::path::PathBuf> {
    let mut all: Vec<std::path::PathBuf> = [
        "/",
        "/Applications",
        "/Library",
        "/System",
        "/bin",
        "/cores",
        "/dev",
        "/etc",
        "/opt",
        "/private",
        "/sbin",
        "/usr",
        "/var",
    ]
    .into_iter()
    .map(std::path::PathBuf::from)
    .collect();
    all.extend(super::unix::home_folders(&["Library"]));
    all
}

/// An archive path as UnRAR's C interface takes it: a wide string here.
#[cfg(feature = "rar")]
pub struct RarName(Vec<unrar_ng_sys::WCHAR>);

#[cfg(feature = "rar")]
impl RarName {
    pub fn new(path: &Path) -> io::Result<Self> {
        // macOS paths are UTF-8, so nothing is lost here.
        let text = path.to_string_lossy();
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
