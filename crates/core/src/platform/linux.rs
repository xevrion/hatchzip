//! Linux. Android runs the same kernel, so `android.rs` takes everything
//! here except the few items marked for Linux alone.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

#[cfg(feature = "rar")]
pub(crate) use super::unix::decode_rar_path;
pub(crate) use super::unix::file_id;
pub(crate) use super::unix::file_link_count;
#[cfg(target_os = "linux")]
pub use super::unix::{hold_exclusive, open_exclusive};
// Android has its own, in `android.rs`.
#[cfg(target_os = "linux")]
pub use super::unix::{SYMLINKS, name_problem};

pub use super::unix::{
    LINKS_COME_BACK, allocated_bytes, apply_mode, create_new_no_follow, create_symlink,
    create_symlink_new, device, file_identity, file_on_filesystem_of, flush_open, flush_renamed,
    foreign_owner, is_locked, journal_save_orders_renames, link_count, local_parts, local_time,
    meta_identity, mode_hides, names, open_existing_no_follow, open_folder_no_follow,
    open_read_no_follow, open_source, opened_for_writing, others_can_read, path_identity, path_len,
    read_at, read_at_uncached, read_back_open, read_back_read, read_exact_at, remove_same,
    rename_flushed, same_file, same_filesystem, set_len_now, set_mode_no_follow, shown_path,
    symlink_is_ours, sync_dir, unlock_file, unlock_file_no_follow, unlock_folder, unread_cause,
    write_all_at, zip_link_target, zip_mode,
};

/// Renames `from` to `to`, failing with `AlreadyExists` instead of
/// replacing a file already at `to`.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (super::unix::c_path(from)?, super::unix::c_path(to)?);
    // Through `syscall`, since older musl releases have no `renameat2`
    // wrapper and the release binaries are linked against musl.
    // SAFETY: both strings outlive the call, which keeps neither.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // A kernel before 3.15, or a file system without the flag.
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
            super::unix::rename_no_replace_fallback(from, to)
        }
        _ => Err(e),
    }
}

/// `$XDG_STATE_HOME/hatchzip`, defaulting to `~/.local/state/hatchzip`.
#[cfg(target_os = "linux")]
pub fn state_dir() -> Option<std::path::PathBuf> {
    Some(
        super::absolute_env("XDG_STATE_HOME")
            .or_else(|| Some(super::absolute_env("HOME")?.join(".local/state")))?
            .join("hatchzip"),
    )
}

/// Why pack can't read this item faithfully, when it is a file whose data
/// is somewhere else. Linux has nothing of the kind pack can tell.
pub fn special_file(_path: &Path, _meta: &std::fs::Metadata) -> Option<&'static str> {
    None
}

/// What the item at `path` carries that a ZIP made by pack does not bring
/// back: extended attributes, which on Linux include access control lists
/// and file capabilities. The SELinux label is left out: the system gives
/// every file one and gives it again when the file is extracted.
pub fn lost_metadata(path: &Path, meta: &std::fs::Metadata) -> io::Result<Vec<super::Lost>> {
    fn list(p: *const libc::c_char, buf: *mut libc::c_char, len: usize) -> isize {
        // SAFETY: the caller passes a terminated path and a buffer of `len`.
        unsafe { libc::llistxattr(p, buf, len) }
    }
    let mut names = super::unix::xattr_names(path, list)?;
    names.retain(|n| n != "security.selinux");
    let mut lost = Vec::new();
    let before = names.len();
    names.retain(|n| !n.starts_with("system.posix_acl_"));
    if names.len() != before {
        lost.push(super::Lost::of("an access control list"));
    }
    let before = names.len();
    names.retain(|n| n != "security.capability");
    if names.len() != before {
        lost.push(super::Lost::of("file capabilities"));
    }
    if !names.is_empty() {
        lost.push(super::Lost {
            kind: "other extended attributes",
            detail: super::unix::describe_xattrs(&names),
        });
    }
    if let Some(flags) = lost_flags(path, meta)? {
        lost.push(super::Lost {
            kind: "file flags (chattr)",
            detail: format!("file flags set with chattr ({flags})"),
        });
    }
    Ok(lost)
}

/// The flags `chattr` sets that a ZIP has no place for, by the letters
/// `lsattr` shows them with. The ones a file system sets by itself, such as
/// the extents flag of ext4, are left out. Links have none, and nothing
/// else than files and folders is packed.
fn lost_flags(path: &Path, meta: &std::fs::Metadata) -> io::Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    // From linux/fs.h.
    const LOST: [(libc::c_long, char); 14] = [
        (0x0000_0001, 's'), // secure deletion
        (0x0000_0002, 'u'), // undelete
        (0x0000_0004, 'c'), // compress
        (0x0000_0008, 'S'), // synchronous updates
        (0x0000_0010, 'i'), // immutable
        (0x0000_0020, 'a'), // append only
        (0x0000_0040, 'd'), // no dump
        (0x0000_0080, 'A'), // no access time updates
        (0x0000_0400, 'm'), // do not compress
        (0x0000_4000, 'j'), // data journalling
        (0x0001_0000, 'D'), // synchronous folder updates
        (0x0002_0000, 'T'), // top of a folder hierarchy
        (0x0080_0000, 'C'), // no copy on write
        (0x2000_0000, 'P'), // project inheritance
    ];
    if !meta.is_file() && !meta.is_dir() {
        return Ok(None);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let mut flags: libc::c_long = 0;
    // SAFETY: the request fills the integer it is given a pointer to.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } != 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            // A file system that keeps no such flags.
            Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS) => Ok(None),
            _ => Err(e),
        };
    }
    // The kernel writes an `int`, so only its 32 bits count; a mask of them
    // does not fit where `long` is 32 bits itself, as on 32-bit ARM.
    let set: String = LOST
        .iter()
        .filter(|(bit, _)| flags as u32 & *bit as u32 != 0)
        .map(|(_, letter)| *letter)
        .collect();
    Ok((!set.is_empty()).then_some(set))
}

/// Why pack does not remove files from the file system `dir` is on: one
/// whose flush it cannot rely on, a network, cluster or FUSE mount or a
/// folder shared from a virtual machine's host, or one that cannot tell a
/// changed file from an unchanged one, FAT and exFAT.
pub fn unreliable_filesystem(dir: &Path) -> Option<&'static str> {
    const MSDOS: u32 = 0x4D44;
    const EXFAT: u32 = 0x2011_BAB0;
    // Fails closed: a file system that cannot be asked is not trusted.
    let Some((kind, _)) = filesystem(dir) else {
        return Some(super::UNKNOWN_FS);
    };
    match kind as u32 {
        FUSE => Some(super::FUSE),
        MSDOS => Some(super::FAT),
        EXFAT => Some(super::EXFAT),
        magic if NETWORK.contains(&magic) => Some(super::NETWORK),
        _ => None,
    }
}

// From statfs(2) and the kernel's magic.h.
const NETWORK: [u32; 14] = [
    0x6969,      // NFS
    0xFF53_4D42, // CIFS
    0xFE53_4D42, // SMB2
    0x517B,      // SMB
    0x564C,      // NCP
    0x0102_1997, // 9p, which WSL mounts Windows drives with
    0x00C3_6400, // Ceph
    0x5346_414F, // AFS
    0x7375_7245, // Coda
    0x786F_4256, // vboxsf, a VirtualBox shared folder
    0xBACB_ACBC, // vmhgfs, a VMware shared folder
    0x0BD0_0BD0, // Lustre
    0x0116_1970, // GFS2
    0x7461_636F, // OCFS2
];
const FUSE: u32 = 0x6573_5546;
const OVERLAY: u32 = 0x794C_7630;
/// File systems stacked on another one, whose pages the kernel's drop leaves
/// in the cache below them as it does under FUSE and overlay mounts.
const STACKED: [u32; 3] = [
    0xF15F,      // eCryptfs
    0x6175_6673, // aufs
    0x5DCA_2DF5, // sdcardfs, Android's shared storage before FUSE
];

/// The largest file `dir`'s file system holds, when that is less than any
/// archive may need: 4 GiB less one byte on FAT.
pub fn max_file_size(dir: &Path) -> Option<u64> {
    const MSDOS: u32 = 0x4D44;
    (filesystem(dir)?.0 as u32 == MSDOS).then_some(u32::MAX as u64)
}

/// The folder of a cloud sync client that `path` is inside, if one can be
/// told. Linux has no common place or flag for them.
pub fn sync_root(_path: &Path) -> Option<String> {
    None
}

/// `PATH_MAX` is 4096 bytes including the terminating NUL; `.hatchzip-part`
/// is added to a file's path while it is written.
pub const MAX_PATH_LEN: usize = 4095 - ".hatchzip-part".len();

/// The longest symlink target, by the same `PATH_MAX`.
pub const MAX_LINK_TARGET: usize = 4095;

/// One `syncfs` per batch replaces an fsync per file, which matters when a
/// batch holds thousands of small files.
#[cfg(target_os = "linux")]
pub const SYNC_EACH_FILE: bool = false;

/// Linux flushes a batch with one `syncfs`, and Android each file as it is
/// finished: nothing is left for the commit to flush file by file.
pub const DEFER_FILE_SYNC: bool = false;

/// How many threads write the large files of a unit decoded on one, for
/// output to `out`, unless the run says; see `crate::writers`. Not
/// measured on Linux, so none.
#[cfg(target_os = "linux")]
pub fn parallel_writers(_out: &Path) -> Option<usize> {
    None
}

#[cfg(target_os = "linux")]
pub fn sync_batch(output: &Path) -> io::Result<()> {
    let f = File::open(output)?;
    if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Flushes a file a batch has finished writing, where `SYNC_EACH_FILE` says
/// each one is, as on Android. Nothing there flushes several files at once,
/// so the file is durable when this returns.
pub fn stage_file(file: &File, _out: &Path) -> io::Result<()> {
    file.sync_all()
}

/// Flushes a folder that holds new names of a batch; see [`stage_file`].
pub fn stage_dir(dir: &Path, _out: &Path) -> io::Result<()> {
    sync_dir(dir)
}

/// Drops the cached pages that hold `len` bytes at `offset`, so the next
/// read of them goes to the disk (see [`super::read_at_uncached`]).
/// `POSIX_FADV_DONTNEED` does it for one range of one file, without root, on
/// the handle already open. `O_DIRECT` would also skip the cache, but it
/// needs a second open of the archive, which may have no path, and reads
/// whose buffer, offset and length are aligned to what each filesystem
/// wants. The kernel keeps any folio, a run of pages it caches as one, that
/// is only partly inside the range, and file systems such as XFS and ext4
/// cache files in folios of up to 2 MiB, so the range is widened to 2 MiB
/// boundaries: the extra pages it drops are read again when next needed.
/// A dirty page is not dropped: the call starts writing it back and leaves
/// it cached, so nothing written to the file is lost, and what such a page
/// holds is what was written there, not a misread. Android has its own, in
/// `android.rs`.
#[cfg(target_os = "linux")]
pub fn drop_cached(file: &File, offset: u64, len: u64) -> io::Result<()> {
    droppable(file)?;
    let (start, end) = folio_bounds(offset, len);
    let (Ok(at), Ok(span)) = (
        libc::off_t::try_from(start),
        libc::off_t::try_from(end - start),
    ) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if len == 0 {
        return Ok(());
    }
    // SAFETY: plain call on an open descriptor.
    match unsafe { libc::posix_fadvise(file.as_raw_fd(), at, span, libc::POSIX_FADV_DONTNEED) } {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

/// Refuses, with `Unsupported`, a file on a file system whose cache the
/// kernel's own drop does not reach: on FUSE (Android's shared storage
/// among them), overlay and other stacked mounts it drops the upper file's
/// pages and leaves the lower one's, and on a network share the server and the client keep
/// caches of their own. The call still succeeds there, so it is asked first.
pub(crate) fn droppable(file: &File) -> io::Result<()> {
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `statfs` for the call to fill.
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    match st.f_type as u32 {
        FUSE | OVERLAY => Err(io::ErrorKind::Unsupported.into()),
        magic if NETWORK.contains(&magic) || STACKED.contains(&magic) => {
            Err(io::ErrorKind::Unsupported.into())
        }
        _ => Ok(()),
    }
}

/// `offset..offset + len` widened to the folios that hold it (see
/// [`drop_cached`]). Folios are aligned to their size, and the largest the
/// page cache makes is 2 MiB, or a page where pages are larger.
pub(crate) fn folio_bounds(offset: u64, len: u64) -> (u64, u64) {
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let grain = page.max(2 << 20);
    let start = offset / grain * grain;
    (start, offset.saturating_add(len).next_multiple_of(grain))
}

/// Frees `len` bytes at `offset` without changing the file's length. Returns
/// `Ok(false)` when the filesystem can't, as FAT32 and exFAT can't. The
/// kernel zeroes partial blocks at either end and frees the whole ones in
/// between, so the range needs no alignment.
#[cfg(target_os = "linux")]
pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    if len == 0 {
        return Ok(true);
    }
    let (Ok(off), Ok(len)) = (i64::try_from(offset), i64::try_from(len)) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    loop {
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        if unsafe { libc::fallocate(file.as_raw_fd(), mode, off, len) } == 0 {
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

const BTRFS_MAGIC: i64 = 0x9123_683E;
const ZFS_MAGIC: i64 = 0x2FC1_2FC1;

/// The most of a punched range the filesystem may keep allocated at each end.
/// btrfs only frees an extent once nothing references any of it, and its
/// data extents reach 128 MiB; ZFS frees whole records, up to 16 MiB.
/// Everything else frees whole blocks, and 64 KiB covers every block size in
/// use.
pub fn punch_margin(dir: &Path) -> u64 {
    match filesystem(dir) {
        Some((BTRFS_MAGIC, _)) => 128 << 20,
        Some((ZFS_MAGIC, _)) => 16 << 20,
        Some((_, block)) => block.max(64 << 10),
        None => 128 << 20,
    }
}

/// How far before the last punch ended the next one starts to free the block
/// it kept: one filesystem block. The kernel zeroes the partial blocks at
/// either end and frees the whole ones in between, so only the block holding
/// the end stays, and the next punch frees it by reaching its start.
///
/// ZFS zeroes partial records instead of freeing them, and a record is not
/// `f_bsize`, so its margin stays the overlap until someone measures one.
pub fn punch_overlap(dir: &Path) -> u64 {
    match filesystem(dir) {
        Some((ZFS_MAGIC, _)) => punch_margin(dir),
        // A block size of zero would round every range away, and some FUSE
        // filesystems report one.
        Some((_, block)) => block.max(4096),
        // Nothing is known about it, so keep the old value rather than
        // punch a range that leaves a block behind.
        None => 64 << 10,
    }
}

/// The filesystem type where `dir` lives, and its block size.
fn filesystem(dir: &Path) -> Option<(i64, u64)> {
    let f = File::open(dir).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(f.as_raw_fd(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_type as i64, st.f_bsize as u64))
}

/// Whether this system can treat different names as one file on a case-sensitive
/// filesystem. Linux leaves names as they are.
pub const NORMALIZES_NAMES: bool = false;

/// Whether `dir` is known to keep apart names that differ only in case. What
/// isn't known counts as not: only btrfs always does, and the rest can be
/// asked. A filesystem this doesn't list can ignore case on its own terms,
/// such as a ZFS dataset. bcachefs stays out until it has been run: it would
/// have to report the casefold flag here, and pass it on to new folders.
/// Android answers no everywhere (`android.rs`), and so does a debug build
/// told to apply its rules, so that tests reach that refusal on ext4.
#[cfg(not(target_os = "android"))]
pub fn case_sensitive(dir: &Path) -> bool {
    !super::android_rules_forced() && dir_case_sensitive(dir) == Some(true)
}

/// Whether `dir` is known to ignore case. Unknown filesystems answer false.
pub fn ignores_case(dir: &Path) -> bool {
    dir_case_sensitive(dir) == Some(false)
}

fn dir_case_sensitive(dir: &Path) -> Option<bool> {
    use std::os::unix::fs::OpenOptionsExt;

    const EXT: u32 = 0xEF53;
    const F2FS: u32 = 0xF2F5_2010;
    const TMPFS: u32 = 0x0102_1994;
    const XFS: u32 = 0x5846_5342;
    const MSDOS: u32 = 0x4D44;
    const EXFAT: u32 = 0x2011_BAB0;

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
    // The magic numbers are 32 bits, and `f_type` is signed on some systems.
    match st.f_type as u32 {
        magic if magic == BTRFS_MAGIC as u32 => Some(true),
        EXT | F2FS | TMPFS => folder_ignores_case(&f).map(|ignores| !ignores),
        XFS => xfs_ignores_case(&f).map(|ignores| !ignores),
        MSDOS | EXFAT => Some(false),
        _ => None,
    }
}

/// Whether a folder on ext4, f2fs or tmpfs has the casefold flag, which
/// folders made inside it inherit. `None` when it can't be asked.
fn folder_ignores_case(dir: &File) -> Option<bool> {
    const FS_CASEFOLD_FL: libc::c_uint = 0x4000_0000;

    let mut flags: libc::c_uint = 0;
    // SAFETY: the kernel writes an int here, whatever the size in the number.
    let got = unsafe { libc::ioctl(dir.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
    (got == 0).then_some(flags & FS_CASEFOLD_FL != 0)
}

/// Whether an XFS filesystem was made with ASCII case-insensitive names,
/// which `mkfs.xfs -n version=ci` does for all of it.
fn xfs_ignores_case(any: &File) -> Option<bool> {
    /// `struct xfs_fsop_geom_v1`: the first version, which kernels still take.
    #[repr(C)]
    struct Geometry {
        _sizes: [u32; 8],
        _blocks: [u64; 4],
        _uuid: [u8; 16],
        _stripes_and_version: [u32; 3],
        flags: u32,
        _more_sizes: [u32; 3],
    }
    const FSGEOMETRY_V1: libc::Ioctl = libc::_IOR::<Geometry>('X' as u32, 100);
    const FLAGS_DIRV2CI: u32 = 1 << 12;

    // SAFETY: all integers. The size the kernel writes is in the number, and
    // the layout above follows `xfs_fs.h`.
    let mut geometry: Geometry = unsafe { std::mem::zeroed() };
    let got = unsafe { libc::ioctl(any.as_raw_fd(), FSGEOMETRY_V1, &mut geometry) };
    (got == 0).then_some(geometry.flags & FLAGS_DIRV2CI != 0)
}

/// Folders pack refuses to take as a source, or a source that holds one:
/// the system's own, and the home folder whole.
pub fn system_folders() -> Vec<std::path::PathBuf> {
    let mut all: Vec<std::path::PathBuf> = [
        "/", "/bin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/opt", "/proc", "/root",
        "/run", "/sbin", "/srv", "/sys", "/usr", "/var",
    ]
    .into_iter()
    .map(std::path::PathBuf::from)
    .collect();
    all.extend(super::unix::home_folders(&[]));
    all
}

/// An archive path as UnRAR's C interface takes it: a narrow string here.
#[cfg(feature = "rar")]
pub struct RarName(std::ffi::CString);

#[cfg(feature = "rar")]
impl RarName {
    pub fn new(path: &Path) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .map(Self)
            .map_err(|_| io::ErrorKind::InvalidInput.into())
    }

    pub fn open_data(&self, mode: std::ffi::c_uint) -> unrar_ng_sys::OpenArchiveDataEx {
        unrar_ng_sys::OpenArchiveDataEx::new(self.0.as_ptr(), mode)
    }
}

#[cfg(test)]
mod tests {
    /// The overlap is the block the next punch reaches back to free, so it has
    /// to be that block. The old 64 KiB margin passed every other test and
    /// punched up to 64 KiB of extra hole at every point.
    #[test]
    fn the_overlap_is_one_block() {
        let dir = std::env::temp_dir();
        let Some((fs, block)) = super::filesystem(&dir) else {
            return;
        };
        // ZFS uses its margin here on purpose: no record size was measured.
        if fs == super::ZFS_MAGIC {
            return;
        }
        assert_eq!(
            super::punch_overlap(&dir),
            block.max(4096),
            "block size {block}"
        );
    }
}
