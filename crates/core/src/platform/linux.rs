//! Linux. Android runs the same kernel, so `android.rs` takes everything
//! here except the few items marked for Linux alone.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

pub use super::unix::RAR_HELD;
#[cfg(feature = "rar")]
pub(crate) use super::unix::decode_rar_path;
pub(crate) use super::unix::file_id;
pub(crate) use super::unix::file_link_count;
#[cfg(feature = "rar")]
pub(crate) use super::unix::rar_descriptor;
#[cfg(target_os = "linux")]
pub use super::unix::{hold_exclusive, open_exclusive, settled_identity};
// Android has its own, in `android.rs`.
#[cfg(target_os = "linux")]
pub use super::unix::{SYMLINKS, file_on_filesystem_of, name_problem, safe_name};

pub use super::unix::{
    LINKS_COME_BACK, MAX_ALLOCATION_UNIT, Uncached, allocated_bytes, apply_mode,
    create_new_no_follow, create_symlink, create_symlink_new, device, download_mark, file_identity,
    flush_open, flush_renamed, foreign_owner, hard_link_beneath, is_locked,
    journal_save_orders_renames, link_count, local_parts, local_time, mark_download, meta_identity,
    mode_hides, name_len, names, no_hard_links, open_existing_no_follow, open_folder_no_follow,
    open_read_no_follow, open_source, opened_for_writing, others_can_read, path_identity, path_len,
    read_at, read_back_open, read_back_read, read_exact_at, remove_same, rename_flushed, same_file,
    same_filesystem, set_len_now, set_mode_no_follow, shown_path, symlink_is_ours, sync_dir,
    unlock_file, unlock_file_no_follow, unlock_folder, unread_cause, write_all_at, zip_link_target,
    zip_mode,
};

const ACCESS_ACL: &str = "system.posix_acl_access";

pub(crate) fn edit_metadata_size(_path: &Path, original: &File) -> io::Result<u64> {
    edit_attributes(original, None)
}

pub(super) fn clear_edit_acl(copy: &File) -> io::Result<()> {
    use xattr::FileExt;
    // Chmod can unmask named entries inherited from the parent. Remove
    // them before applying permissions, then install only the ZIP's ACL.
    match copy.remove_xattr(ACCESS_ACL) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) => Ok(()),
        // Android's shared storage refuses the removal even where there is
        // nothing to remove.
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => match copy.get_xattr(ACCESS_ACL) {
            Ok(None) => Ok(()),
            Err(none) if none.raw_os_error() == Some(libc::ENOTSUP) => Ok(()),
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

pub(crate) fn edit_metadata(_path: &Path, original: &File, copy: &File) -> io::Result<()> {
    let permissions = super::unix::edit_owner(original, copy)?;
    // With an extended ACL the group bits are a mask, not the owning
    // group's permissions. Never expose them as a plain group mode.
    edit_attributes(original, Some(copy))?;
    copy.set_permissions(permissions)
}

fn edit_attributes(original: &File, copy: Option<&File>) -> io::Result<u64> {
    use xattr::FileExt;
    let mut bytes = 0u64;
    let names = match original.list_xattr() {
        Ok(names) => names,
        Err(e) if e.raw_os_error() == Some(libc::ENOTSUP) => return Ok(0),
        Err(e) => return Err(e),
    };
    for name in names {
        if (name.as_encoded_bytes().starts_with(b"user.") || name == ACCESS_ACL)
            && let Some(value) = original.get_xattr(&name)?
        {
            bytes = bytes.saturating_add(value.len() as u64);
            if let Some(copy) = copy {
                copy.set_xattr(&name, &value)?;
            }
        }
    }
    Ok(bytes)
}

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

/// The birth time of the item at `path`, a link itself, through the system
/// call for the reason above. Nothing sets it on the file systems asked. On
/// overlayfs a folder of a lower layer gets another one when something in it
/// first changes, so that one is not asked. Microseconds, since ntfs3 keeps
/// no more than 100 ns of it once the drive is mounted again.
#[cfg(target_os = "linux")]
pub(super) fn made_at(path: &Path) -> Option<u64> {
    let path = super::unix::c_path(path).ok()?;
    // SAFETY: all zeros is a valid `statfs`.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is terminated and `fs` is filled.
    if unsafe { libc::statfs(path.as_ptr(), &mut fs) } != 0
        || !KEEPS_NUMBERS.contains(&(fs.f_type as u32))
    {
        return None;
    }
    // SAFETY: all zeros is a valid `statx`.
    let mut st: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path is terminated and outlives the call, and `st` is
    // filled.
    let r = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BTIME,
            &mut st as *mut libc::statx,
        )
    };
    if r != 0 || st.stx_mask & libc::STATX_BTIME == 0 {
        return None;
    }
    let secs = u64::try_from(st.stx_btime.tv_sec).ok()?;
    secs.checked_mul(1_000_000)?
        .checked_add(u64::from(st.stx_btime.tv_nsec) / 1000)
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

/// Whether the item's data is in the cloud and not on this disk. Linux has
/// no mark for that: a sync client that fetches files as they are read does
/// it through FUSE, which looks like any other file system.
pub fn is_placeholder(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Keeps cloud placeholders from being downloaded on the systems that have
/// them; see [`is_placeholder`].
pub struct NoDownloads;

impl NoDownloads {
    pub fn begin() -> Self {
        Self
    }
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

/// Whether the file system `file` is on keeps a file's number for as long
/// as the file lives: `Some(true)` only for local file systems known to,
/// whose numbers are inodes on disk. FAT and exFAT have none: the kernel
/// makes them up as files are looked up, and the same file can get another
/// one after a remount, as an SD card gets on every insertion. Network file
/// systems may hand out numbers of their own (SMB with `noserverino`, NFS
/// across a server's restart), and FUSE says nothing about the file system
/// behind it: Android serves both its own storage and SD cards that way.
/// Every one not known is `None`, and the caller refuses what it can't
/// rely on.
pub fn keeps_file_numbers(file: &File) -> io::Result<Option<bool>> {
    const MSDOS: u32 = 0x4D44;
    const EXFAT: u32 = 0x2011_BAB0;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `statfs` for the call to fill.
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(match st.f_type as u32 {
        MSDOS | EXFAT => Some(false),
        kind if KEEPS_NUMBERS.contains(&kind) => Some(true),
        _ => None,
    })
}

/// Local file systems whose file numbers are inodes on disk. From the
/// kernel's magic.h, and bcachefs and ZFS's own.
const KEEPS_NUMBERS: [u32; 10] = [
    0xEF53,      // ext2, ext3, ext4
    0x5846_5342, // XFS
    0x9123_683E, // Btrfs
    0xF2F5_2010, // F2FS, Android's own storage
    0x0102_1994, // tmpfs
    0x8584_58F6, // ramfs
    0x2FC1_2FC1, // ZFS
    0xCA45_1A4E, // bcachefs
    0x3153_464A, // JFS
    0x7366_746E, // ntfs3
];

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

/// Linux and Android report reclaimable cache in MemAvailable.
pub(crate) fn available_memory() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = info
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    kb.split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

/// How much memory a compressed tar's walk may give to blocks decoded ahead
/// on other threads: their output, their decoders' dictionaries and the
/// block being handed out, all counted. A 32-bit build gets half.
#[cfg(target_os = "linux")]
pub const DECODE_AHEAD_BYTES: u64 = if cfg!(target_pointer_width = "64") {
    192 << 20
} else {
    96 << 20
};

/// The largest LZMA2 dictionary a resume point inside an xz block saves.
/// The state is about that large, and checking it holds up to four copies
/// in memory for a moment. A 32-bit build gets 16 MiB.
#[cfg(target_os = "linux")]
pub const SNAPSHOT_DICT_MAX: u32 = if cfg!(target_pointer_width = "64") {
    64 << 20
} else {
    16 << 20
};

/// The largest dictionary a solid RAR may have to be extracted in place. A
/// resume point writes all of it to disk, and holds two in memory while it
/// is checked.
#[cfg(all(target_os = "linux", feature = "rar"))]
pub const RAR_DICT_MAX: u64 = if cfg!(target_pointer_width = "64") {
    1 << 30
} else {
    32 << 20
};

/// How much memory this process may use: the computer's, or less where a
/// control group sets a limit, as a container does. `None` if it can't be
/// read.
#[cfg(feature = "rar")]
pub fn memory() -> Option<u64> {
    let all = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib = all.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let all: u64 = kib.trim().strip_suffix("kB")?.trim().parse().ok()?;
    let groups = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let limit = group_limits(&groups)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok()?.trim().parse::<u64>().ok())
        .min();
    Some(all.checked_mul(1024)?.min(limit.unwrap_or(u64::MAX)))
}

/// The files that may hold a memory limit of the groups `/proc/self/cgroup`
/// lists, each group's and every one's above it: version 2 has one line
/// with no controllers, version 1 one that names `memory`. A container may
/// see its own group as the root, which is in the list too. A file without
/// a limit holds `max` or a number beyond any memory.
#[cfg(feature = "rar")]
fn group_limits(groups: &str) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for line in groups.lines() {
        let mut fields = line.splitn(3, ':').skip(1);
        let (Some(controllers), Some(group)) = (fields.next(), fields.next()) else {
            continue;
        };
        let (root, file) = if controllers.is_empty() {
            ("/sys/fs/cgroup", "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory", "memory.limit_in_bytes")
        } else {
            continue;
        };
        let group = Path::new(group.trim_start_matches('/'));
        files.extend(
            group
                .ancestors()
                .map(|g| Path::new(root).join(g).join(file)),
        );
    }
    files
}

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

/// Never: no flush of another file stands in for [`sync_batch`]'s.
pub fn full_flush_covers(_dir: &Path, _out: &Path) -> bool {
    false
}

#[cfg(target_os = "linux")]
pub fn sync_batch(output: &Path) -> io::Result<()> {
    let f = File::open(output)?;
    if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `statfs` for the call to fill.
    let known = unsafe { libc::fstatfs(f.as_raw_fd(), &mut st) } == 0;
    // A debug build can take this path on any file system, so the tests
    // see that it runs.
    let as_fat = crate::engine::test_knob("HATCHZIP_FLUSH_AS_FAT").is_some();
    if !known || as_fat || syncfs_leaves_drive_cache(st.f_type as u32) {
        flush_drive_cache(&f)?;
    }
    Ok(())
}

/// The mount points strictly below `out`, named under `out` as given, from
/// `/proc/self/mountinfo`. [`sync_batch`] of `out` does not reach the file
/// systems mounted there. Read once per batch, so a mount made during the
/// run is seen, at the cost of one small read instead of a `stat` of every
/// folder the batch wrote to.
pub fn mounts_below(out: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let real = std::fs::canonicalize(out)?;
    let table = std::fs::read("/proc/self/mountinfo")?;
    Ok(mount_points(&table)
        .into_iter()
        .filter_map(|at| {
            let rel = at.strip_prefix(&real).ok()?;
            (!rel.as_os_str().is_empty()).then(|| out.join(rel))
        })
        .collect())
}

/// The mount point of each line of a `mountinfo` table: the fifth field,
/// with the octal escapes the kernel writes for space, tab, newline and
/// backslash undone.
fn mount_points(table: &[u8]) -> Vec<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    table
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').nth(4))
        .map(|field| {
            let mut name = Vec::with_capacity(field.len());
            let mut i = 0;
            while i < field.len() {
                let octal = field
                    .get(i + 1..i + 4)
                    .filter(|d| field[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
                match octal {
                    Some(d) => {
                        let byte = d.iter().fold(0u32, |n, c| n * 8 + u32::from(c - b'0'));
                        name.push(byte as u8);
                        i += 4;
                    }
                    None => {
                        name.push(field[i]);
                        i += 1;
                    }
                }
            }
            std::ffi::OsString::from_vec(name).into()
        })
        .collect()
}

/// The `fsync` of the output folder that empties the drive's write cache
/// on FAT and exFAT; see [`syncfs_leaves_drive_cache`].
#[cfg(target_os = "linux")]
fn flush_drive_cache(folder: &File) -> io::Result<()> {
    if crate::engine::test_knob("HATCHZIP_FAIL_DRIVE_CACHE_FLUSH").is_some() {
        return Err(io::Error::other("simulated drive cache flush failure"));
    }
    folder.sync_all()
}

/// Whether `syncfs` on a file system of this kind writes the batch out to
/// the drive without asking the drive to empty its own write cache. On ext4,
/// XFS and Btrfs its `sync_fs` step does. FAT has no such step; exFAT had
/// one until it was removed, and that one flushed the cache only when it
/// changed the volume's dirty flag. `syncfs` then only writes and waits
/// (`sync_filesystem` in `fs/sync.c`). There a file's `fsync`
/// (`fat_file_fsync`, `exfat_file_fsync`, which folders use as well) ends
/// with `blkdev_issue_flush`, a cache flush of the whole device, and so
/// does one of the output folder: once `syncfs` has waited for every write,
/// that one flush covers the batch, as one per file would.
#[cfg(target_os = "linux")]
fn syncfs_leaves_drive_cache(kind: u32) -> bool {
    const MSDOS: u32 = 0x4D44;
    const EXFAT: u32 = 0x2011_BAB0;
    matches!(kind, MSDOS | EXFAT)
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

/// Asks for `len` bytes at `offset` to be read into the cache ahead of
/// use. Not done here: it was only measured on macOS (see `macos.rs`).
pub fn read_ahead(_file: &File, _offset: u64, _len: u64) {}

/// Drops the cached pages that hold `len` bytes at `offset`, so the next
/// read of them goes to the disk (see [`super::Uncached`]).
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

/// How much of `file` a reflinked copy or a snapshot holds too, by the
/// extents btrfs and XFS mark as shared (`FIEMAP_EXTENT_SHARED`). The other
/// file systems named here share no blocks between files. ZFS and bcachefs
/// do, and were not found to tell for one file.
pub fn held_elsewhere(file: &File) -> io::Result<super::Held> {
    use super::Held;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `statfs` for the call to fill.
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    match st.f_type as u32 {
        0x9123_683E | 0x5846_5342 => shared_extents(file), // btrfs, XFS
        0xEF53 | 0xF2F5_2010 | 0x0102_1994 | 0x8584_58F6 | 0x3153_464A => {
            Ok(Held::Bytes(0)) // ext4, F2FS, tmpfs, ramfs, JFS
        }
        _ => Ok(Held::Unknown),
    }
}

/// Writes out everything the file system of `dir` still has in memory, for
/// a caller about to ask [`held_elsewhere`] about many files: on btrfs and
/// XFS each answer waits for that file's own data to be written. Returns
/// whether there was a reason to; the other file systems answer without.
#[cfg(target_os = "linux")]
pub fn flush_to_ask(dir: &Path) -> io::Result<bool> {
    if !matches!(filesystem(dir), Some((BTRFS_MAGIC | XFS_MAGIC, _))) {
        return Ok(false);
    }
    let dir = File::open(dir)?;
    // SAFETY: a plain call on an open descriptor.
    match unsafe { libc::syncfs(dir.as_raw_fd()) } {
        0 => Ok(true),
        _ => Err(io::Error::last_os_error()),
    }
}

fn shared_extents(file: &File) -> io::Result<super::Held> {
    const FS_IOC_FIEMAP: u32 = 0xC020_660B;
    /// Flush first, so that every extent has its place on disk.
    const FLAG_SYNC: u32 = 1;
    const EXTENT_LAST: u32 = 1;
    const EXTENT_SHARED: u32 = 0x2000;
    const COUNT: usize = 256;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved: [u64; 2],
        flags: u32,
        reserved_too: [u32; 3],
    }
    #[repr(C)]
    struct Map {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        extents: [Extent; COUNT],
    }

    // SAFETY: integers only, for which all zeros is a value.
    let mut map: Box<Map> = Box::new(unsafe { std::mem::zeroed() });
    let (mut start, mut shared) = (0u64, 0u64);
    loop {
        map.start = start;
        map.length = u64::MAX - start;
        map.flags = FLAG_SYNC;
        map.mapped = 0;
        map.count = COUNT as u32;
        // SAFETY: the kernel fills at most `count` extents behind the header.
        if unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut *map) } != 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS) => Ok(super::Held::Unknown),
                _ => Err(e),
            };
        }
        let extents = &map.extents[..(map.mapped as usize).min(COUNT)];
        let shares = extents.iter().filter(|e| e.flags & EXTENT_SHARED != 0);
        shared = shares.fold(shared, |sum, e| sum.saturating_add(e.length));
        let Some(last) = extents.last() else { break };
        let next = last.logical.saturating_add(last.length);
        if last.flags & EXTENT_LAST != 0 || next <= start {
            break;
        }
        start = next;
    }
    Ok(super::Held::Bytes(shared))
}

/// Whether anything has the file at `path` open, or mapped after closing it.
/// This process counts too, so the caller must hold no handle to it.
///
/// Asked with a write lease, which the kernel grants only on a file nothing
/// else has open, whoever has it. It takes the file's owner or
/// `CAP_LEASE` and a file system with leases. The lease is given up at once:
/// a program opening the file in that moment waits for it.
///
/// The names come from `/proc`, which shows only this user's processes.
/// Where there is no lease, finding one there still answers yes.
pub fn open_elsewhere(path: &Path) -> io::Result<super::OpenElsewhere> {
    use super::OpenElsewhere;
    // Of fcntl.h; the libc crate lacks it here.
    const F_SETSIG: libc::c_int = 10;

    let file = open_read_no_follow(path)?;
    let fd = file.as_raw_fd();
    // An open that breaks the lease raises a signal here, by default SIGIO,
    // which ends the process. SIGURG is ignored unless someone asks for it.
    // SAFETY: plain calls on an open descriptor.
    let set = unsafe {
        libc::fcntl(fd, F_SETSIG, libc::SIGURG) == 0
            && libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK as libc::c_int) == 0
    };
    if set {
        // SAFETY: as above.
        unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK as libc::c_int) };
        return Ok(OpenElsewhere::No);
    }
    let refused = io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN);
    let names = holders(&file)?;
    Ok(match (refused, names.is_empty()) {
        (false, true) => OpenElsewhere::Unknown,
        _ => OpenElsewhere::Yes(names),
    })
}

/// The names of the other processes that have `file` open, of those whose
/// descriptors `/proc` lets this user see.
fn holders(file: &File) -> io::Result<Vec<String>> {
    use std::os::unix::fs::MetadataExt;

    let ours = file.metadata()?;
    let same = |m: std::fs::Metadata| (m.dev(), m.ino()) == (ours.dev(), ours.ino());
    let mut names = Vec::new();
    for process in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let pid = process.file_name();
        let pid = pid.to_str().and_then(|n| n.parse::<u32>().ok());
        if pid.is_none_or(|pid| pid == std::process::id()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|fd| std::fs::metadata(fd.path()).is_ok_and(same))
        {
            let name = std::fs::read(process.path().join("comm")).unwrap_or_default();
            names.push(String::from_utf8_lossy(&name).trim_end().to_owned());
        }
    }
    names.retain(|n| !n.is_empty());
    names.sort();
    names.dedup();
    Ok(names)
}

const BTRFS_MAGIC: i64 = 0x9123_683E;
const ZFS_MAGIC: i64 = 0x2FC1_2FC1;
const NFS_MAGIC: i64 = 0x6969;
#[cfg(target_os = "linux")]
const XFS_MAGIC: i64 = 0x5846_5342;

/// Nothing to give back: only APFS was seen to keep blocks it took ahead of a
/// file (see `macos.rs`).
pub fn give_back_ahead(_file: &File) -> io::Result<bool> {
    Ok(false)
}

/// Nothing: only APFS was seen to keep blocks past a large file's data
/// (see `macos.rs`); the file systems here were not measured.
pub fn large_file_slack(_dir: &Path) -> u64 {
    0
}

/// The unit files take space in where `dir` lives, from `statvfs`, except
/// where that figure is not one. ZFS reports its record size, 128 KiB by
/// default and often 1 MiB, which is only the largest block a file gets: a
/// small file takes one block of its own size, rounded to the pool's
/// sector, 4 KiB at most in practice. NFS reports the size it transfers in,
/// and the server's own file system decides what a file takes. Both are
/// counted in 4 KiB, what the plan assumed before it asked.
pub fn allocation_unit(dir: &Path) -> io::Result<u64> {
    match filesystem(dir) {
        Some((ZFS_MAGIC | NFS_MAGIC, _)) => Ok(4096),
        _ => super::unix::allocation_unit(dir),
    }
}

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
/// Android's bindings take a wide one, which `android.rs` has.
#[cfg(all(feature = "rar", target_os = "linux"))]
pub struct RarName(std::ffi::CString);

#[cfg(all(feature = "rar", target_os = "linux"))]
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

#[cfg(target_os = "linux")]
pub use pipe::{PipeSource, PipeTree};

/// `extract -` on Linux: each file is created with no name (`O_TMPFILE`),
/// written, flushed, and only then linked into place with `linkat`, which
/// refuses a name that is taken. Everything is reached from the output
/// folder through folders opened one component at a time without following
/// a link, so nothing another process renames or retargets later moves the
/// run anywhere else. A killed run leaves no file behind, so no run ever
/// removes one. `docs/design/stream-batch-flush.md` has the reasoning.
#[cfg(target_os = "linux")]
mod pipe {
    use std::collections::{HashMap, HashSet};
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::{self, File};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Component, Path, PathBuf};

    use crate::platform::{FolderMeta, Lookup, NoUnnamedFiles};

    /// Folders kept open at once, besides the output itself. Two more are
    /// open for a moment while a path is walked, and one for the file being
    /// written, so the run holds at most 64.
    const FOLDER_PINS: usize = 60;

    // A folder the run makes must protect its children until archived
    // modes are set, deepest first. The process umask still applies.
    const NEW_FOLDER_MODE: u32 = 0o755;

    /// File systems that have taken `O_TMPFILE` for as long as the kernel
    /// has had it. A folder there that the run can't write to still tells
    /// nothing about support, so these alone answer yes then. overlayfs
    /// (only since Linux 6.6) and zfs are left out. ext2, ext3 and ext4
    /// share one magic number.
    const ALWAYS_UNNAMED: [i64; 6] = [
        0xEF53,      // ext4
        0x5846_5342, // xfs
        0x9123_683E, // btrfs
        0xF2F5_2010, // f2fs
        0x0102_1994, // tmpfs
        0xCA45_1A4E, // bcachefs
    ];

    /// File systems where a folder's owner, mode and POSIX access list are
    /// what decide who may rename entries in it. FUSE, network and FAT
    /// volumes report modes that mean nothing of the kind, and zfs can keep
    /// NFSv4 access lists that `system.posix_acl_access` doesn't show.
    const PERMISSIONS_HOLD: [i64; 7] = [
        0xEF53,      // ext4
        0x5846_5342, // xfs
        0x9123_683E, // btrfs
        0xF2F5_2010, // f2fs
        0x0102_1994, // tmpfs
        0xCA45_1A4E, // bcachefs
        0x794C_7630, // overlayfs
    ];

    /// The most published files kept open for their hard links, however
    /// high the system's limit, so a run never takes a large share of the
    /// system's open files.
    const FILE_PIN_CEILING: usize = 1 << 16;

    const PROC_SUPER_MAGIC: i64 = 0x9FA0;

    /// Descriptors left for everything else the process opens.
    const RESERVED_FILES: usize = 32;

    /// Which file a descriptor reaches. The birth time is what tells a file
    /// from a later one that got the same inode number; some file systems
    /// don't report it, and then two are the same when device and inode are.
    /// Whether it is there is decided per file, so per volume.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Ident {
        dev: (u32, u32),
        ino: u64,
        btime: Option<(i64, u32)>,
    }

    /// The volume a folder is on: its mount, or its device where the kernel
    /// (before 5.8) does not say which mount.
    type Volume = (bool, u64, u64);

    struct Stat {
        ident: Ident,
        volume: Volume,
        mode: u32,
        uid: u32,
        nlink: u32,
        size: u64,
        mtime: (i64, u32),
        ctime: (i64, u32),
    }

    struct Pin {
        fd: OwnedFd,
        volume: Volume,
        used: u64,
        /// Whether it can be recognized again after it is let go: only by
        /// its birth time, which its volume may not have.
        known: bool,
    }

    /// A file this run published, as it was when it got its name.
    struct Published {
        ident: Ident,
        size: u64,
        mtime: (i64, u32),
        /// Taken after it got its name, which changes it. Any later change to
        /// the file, its mode or its links changes it again.
        ctime: (i64, u32),
        /// The inode itself, kept where there is no birth time to recognize
        /// it by later.
        pin: Option<OwnedFd>,
    }

    enum Created {
        Unprotected,
        Implicit,
        Archived,
    }

    /// The output folder of one `extract -` run on Linux.
    pub struct PipeTree {
        root: OwnedFd,
        root_volume: Volume,
        created_root: bool,
        /// The mode to restore where the umask allows more than 0755.
        default_mode: Option<u32>,
        pins: HashMap<PathBuf, Pin>,
        clock: u64,
        /// Every folder ever pinned, so one opened again is checked to be
        /// the same folder.
        seen: HashMap<PathBuf, Ident>,
        /// Folders this run created, and whether their parent kept anyone
        /// else from putting another folder in their place.
        created: HashMap<PathBuf, Created>,
        /// Volumes below the output already checked to take files with no
        /// name.
        volumes: HashSet<Volume>,
        published: HashMap<PathBuf, Published>,
        /// How many of `published` hold their inode open.
        file_pins: usize,
        /// The open files the system allows this process, less what is
        /// reserved for the rest of it. Folders and file pins share it, and
        /// file pins give way first.
        budget: usize,
    }

    /// A published file a hard link in the archive points to, checked to be
    /// unchanged. `direct` is false where it could only be reopened by name
    /// on a volume without birth times, which can't tell it from a later
    /// file with its inode number: then it is only read, for a copy whose
    /// bytes are checked, never linked.
    pub struct PipeSource {
        fd: OwnedFd,
        direct: bool,
    }

    impl Drop for PipeTree {
        fn drop(&mut self) {
            if self.default_mode.is_none() {
                return;
            }
            // A stopped run has no complete metadata to apply. Give back
            // write access only on implicit folders, keeping the original error.
            let mut paths: Vec<_> = self
                .created
                .iter()
                .filter(|(_, kind)| matches!(kind, Created::Implicit))
                .map(|(path, _)| path.clone())
                .collect();
            paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
            for path in paths {
                let _ = self.set_folder(&path, None, None);
            }
            let _ = self.restore_root();
        }
    }

    impl PipeTree {
        pub fn folder_header(&mut self, rel: &Path) {
            if let Some(kind @ Created::Implicit) = self.created.get_mut(rel) {
                *kind = Created::Archived;
            }
        }

        /// Creates `out` if needed, opens it following any link in the path
        /// as given, and decides whether it can use files with no name there.
        /// `None` only when it positively can't: the file system or kernel
        /// has no `O_TMPFILE` or no `statx` (Linux before 4.11, or a sandbox
        /// that forbids it), or `/proc` is not mounted. See [`takes_unnamed`]
        /// for a check the output's permissions get in the way of.
        pub fn open(out: &Path) -> io::Result<Option<Self>> {
            if !proc_mounted() {
                return Ok(None);
            }
            let default_mode = default_folder_mode();
            let (root, created) = open_root(out)?;
            // A writable parent allows substitution between mkdirat and openat.
            // SAFETY: geteuid has no preconditions.
            let me = unsafe { libc::geteuid() };
            let st = match stat_fd(root.as_raw_fd()) {
                Ok(st) => st,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) => {
                    // Even without statx, fstat can confirm ownership for the fallback.
                    let root = File::from(root);
                    if created
                        && let Some(mode) = default_mode
                        && let Ok(meta) = root.metadata()
                        && meta.uid() == me
                    {
                        restore_default(&proc_path(root.as_raw_fd()), mode, meta.mode())?;
                    }
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let created_root = created && st.uid == me;
            if knob("HATCHZIP_PIPE_UNSUPPORTED").is_some() || !takes_unnamed(root.as_raw_fd()) {
                restore_output(root.as_raw_fd(), created_root, default_mode)?;
                return Ok(None);
            }
            let budget = raise_file_limit().saturating_sub(RESERVED_FILES).max(16);
            Ok(Some(Self {
                root_volume: st.volume,
                root,
                created_root,
                default_mode,
                pins: HashMap::new(),
                clock: 0,
                seen: HashMap::new(),
                created: HashMap::new(),
                volumes: HashSet::from([st.volume]),
                published: HashMap::new(),
                file_pins: 0,
                budget,
            }))
        }

        pub fn lookup(&mut self, rel: &Path) -> io::Result<Lookup> {
            let (parent, name) = split(rel)?;
            let dir = match self.folder(parent, false, &mut Vec::new()) {
                Ok(Some(fd)) => fd,
                Ok(None) => return Ok(Lookup::Missing),
                // Something in the way of the folder: nothing is at `rel`,
                // and making the folder says what is wrong.
                Err(e) if e.kind() == io::ErrorKind::NotADirectory => return Ok(Lookup::Missing),
                Err(e) => return Err(e),
            };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let name = cstr(name)?;
            // SAFETY: `dir` is open, `name` is terminated and `st` is filled.
            let r =
                unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
            if r != 0 {
                let e = io::Error::last_os_error();
                return match e.kind() {
                    io::ErrorKind::NotFound => Ok(Lookup::Missing),
                    _ => Err(e),
                };
            }
            Ok(if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                Lookup::Folder
            } else {
                Lookup::Other
            })
        }

        /// Makes every missing folder of `rel`, and returns the ones made.
        pub fn make_folders(&mut self, rel: &Path) -> io::Result<Vec<PathBuf>> {
            let mut made = Vec::new();
            self.folder(rel, true, &mut made)?;
            Ok(made)
        }

        /// A new file with no name in the folder `folder`, which must exist.
        /// A folder whose file system turns out not to take one, which the
        /// output's own check could not see, is [`NoUnnamedFiles`].
        pub fn new_file(&mut self, folder: &Path) -> io::Result<File> {
            let dir = self
                .folder(folder, false, &mut Vec::new())?
                .ok_or(io::ErrorKind::NotFound)?;
            match open_at(dir, c".", libc::O_TMPFILE | libc::O_RDWR) {
                Ok(fd) => Ok(File::from(fd)),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR)) => Err(
                    io::Error::new(e.kind(), NoUnnamedFiles(folder.to_path_buf())),
                ),
                Err(e) => Err(e),
            }
        }

        /// Gives `file`, flushed by the caller, the name `rel`.
        /// `AlreadyExists` when the name is taken; nothing is replaced.
        pub fn publish(&mut self, file: &File, rel: &Path) -> io::Result<()> {
            if let Some(errno) = knob("HATCHZIP_PIPE_LINK_ERRNO").and_then(|v| v.parse().ok()) {
                return Err(io::Error::from_raw_os_error(errno));
            }
            self.link_fd(file.as_raw_fd(), rel)?;
            // The file has its name now; what follows only helps hard links
            // to it later, so nothing here may fail it.
            let Ok(st) = stat_fd(file.as_raw_fd()) else {
                return Ok(());
            };
            // A file is pinned only where nothing else could recognize it
            // later, and only while folders leave room for it.
            let room = self.file_pins < FILE_PIN_CEILING
                && self.pins.len() + self.file_pins + 4 < self.budget;
            let pin = if st.ident.btime.is_none() && room {
                open_at(libc::AT_FDCWD, &proc_path(file.as_raw_fd()), libc::O_PATH).ok()
            } else {
                None
            };
            self.file_pins += usize::from(pin.is_some());
            self.published.insert(
                rel.to_path_buf(),
                Published {
                    ident: st.ident,
                    size: st.size,
                    mtime: st.mtime,
                    ctime: st.ctime,
                    pin,
                },
            );
            Ok(())
        }

        pub fn symlink(&mut self, target: &Path, rel: &Path) -> io::Result<()> {
            let (parent, name) = split(rel)?;
            let dir = self
                .folder(parent, false, &mut Vec::new())?
                .ok_or(io::ErrorKind::NotFound)?;
            let (target, name) = (cstr(target.as_os_str())?, cstr(name)?);
            // SAFETY: both strings are terminated and `dir` is open.
            if unsafe { libc::symlinkat(target.as_ptr(), dir, name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// The file this run published as `rel`, if it still is that file,
        /// unchanged since. `None` for anything else.
        pub fn source(&mut self, rel: &Path) -> io::Result<Option<PipeSource>> {
            if !self.published.contains_key(rel) {
                return Ok(None);
            }
            self.meddle_with_source(rel);
            let Some(rec) = self.published.get(rel) else {
                return Ok(None);
            };
            let (ident, size, mtime, ctime) = (rec.ident, rec.size, rec.mtime, rec.ctime);
            let pinned = match &rec.pin {
                Some(pin) => Some(dup(pin.as_raw_fd())?),
                None => None,
            };
            let (fd, direct) = match pinned {
                Some(fd) => (fd, true),
                None => {
                    let (parent, name) = split(rel)?;
                    let Some(dir) = self.folder(parent, false, &mut Vec::new())? else {
                        return Ok(None);
                    };
                    // `O_PATH` never waits, even on a FIFO now at the name.
                    match open_at(dir, &cstr(name)?, libc::O_PATH | libc::O_NOFOLLOW) {
                        Ok(fd) => (fd, ident.btime.is_some()),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                        Err(e) => return Err(e),
                    }
                }
            };
            let st = stat_fd(fd.as_raw_fd())?;
            // A file with no name left can't be linked to again. All links to
            // one source are made after this one check, since each changes
            // its change time.
            let same = st.mode & libc::S_IFMT == libc::S_IFREG
                && st.nlink > 0
                && st.ident == ident
                && st.size == size
                && st.mtime == mtime
                && st.ctime == ctime;
            Ok(same.then_some(PipeSource { fd, direct }))
        }

        /// Test knobs that change a published file before links to it are
        /// made: `HATCHZIP_PIPE_TOUCH_SOURCE` adds a byte to it,
        /// `HATCHZIP_PIPE_FIFO_SOURCE` puts a FIFO at its name instead.
        fn meddle_with_source(&mut self, rel: &Path) {
            let hit = |name: &str| knob(name).is_some_and(|v| Path::new(&v) == rel);
            let (touch, fifo) = (
                hit("HATCHZIP_PIPE_TOUCH_SOURCE"),
                hit("HATCHZIP_PIPE_FIFO_SOURCE"),
            );
            if !touch && !fifo {
                return;
            }
            let Ok((parent, name)) = split(rel) else {
                return;
            };
            let Ok(Some(dir)) = self.folder(parent, false, &mut Vec::new()) else {
                return;
            };
            let Ok(name) = cstr(name) else {
                return;
            };
            // SAFETY: test-only calls on a terminated name in an open folder.
            unsafe {
                if touch {
                    let fd = libc::openat(dir, name.as_ptr(), libc::O_WRONLY | libc::O_APPEND);
                    if fd >= 0 {
                        libc::write(fd, b"!".as_ptr().cast(), 1);
                        libc::close(fd);
                    }
                }
                if fifo {
                    libc::unlinkat(dir, name.as_ptr(), 0);
                    libc::mkfifoat(dir, name.as_ptr(), 0o644);
                }
            }
        }

        /// Links `rel` to `source`. `Ok(false)` when this volume can't
        /// (another device, no hard links, too many links), or when the
        /// source may only be read: the caller copies it instead.
        pub fn hard_link(&mut self, source: &PipeSource, rel: &Path) -> io::Result<bool> {
            if !source.direct || knob("HATCHZIP_PIPE_LINK_COPY").is_some() {
                return Ok(false);
            }
            match self.link_fd(source.fd.as_raw_fd(), rel) {
                Ok(()) => Ok(true),
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EXDEV | libc::EMLINK | libc::EPERM)
                    ) =>
                {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        }

        /// The source opened for reading. It was checked to be a regular
        /// file, so this can't wait on a FIFO.
        pub fn read(&self, source: &PipeSource) -> io::Result<File> {
            let path = proc_path(source.fd.as_raw_fd());
            let file = open_at(libc::AT_FDCWD, &path, libc::O_RDONLY).map(File::from)?;
            // A test knob: someone writes to the source while it is copied.
            if knob("HATCHZIP_PIPE_WRITE_DURING_COPY").is_some() {
                // SAFETY: test-only calls on a terminated path.
                unsafe {
                    let fd = libc::open(path.as_ptr(), libc::O_WRONLY);
                    if fd >= 0 {
                        libc::pwrite(fd, b"#".as_ptr().cast(), 1, 0);
                        libc::close(fd);
                    }
                }
            }
            Ok(file)
        }

        /// Sets the mode (permission bits only) and time of a folder this run
        /// created, through the folder it pinned. A folder someone else could
        /// have swapped in is left as it is.
        pub fn set_folder(
            &mut self,
            rel: &Path,
            archived_mode: Option<u32>,
            mtime: Option<(i64, u32)>,
        ) -> io::Result<FolderMeta> {
            if !matches!(
                self.created.get(rel),
                Some(Created::Implicit | Created::Archived)
            ) {
                return Ok(FolderMeta::NotOwned);
            }
            let dir = match self.folder(rel, false, &mut Vec::new()) {
                Ok(Some(fd)) => fd,
                Ok(None) => return Ok(FolderMeta::Changed),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(FolderMeta::Changed);
                }
                Err(e) => return Err(e),
            };
            let path = proc_path(dir);
            if let Some(mode) = archived_mode {
                set_mode(&path, mode & 0o777)?;
            } else if let Some(mode) = self.default_mode {
                restore_default(&path, mode, stat_fd(dir)?.mode)?;
            }
            if let Some((secs, nanos)) = mtime {
                let times = [
                    libc::timespec {
                        tv_sec: 0,
                        tv_nsec: libc::UTIME_OMIT,
                    },
                    libc::timespec {
                        tv_sec: secs as libc::time_t,
                        tv_nsec: nanos as _,
                    },
                ];
                // SAFETY: `path` is terminated and `times` holds two entries.
                if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) } != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(FolderMeta::Set)
        }

        pub fn default_mode(&self) -> Option<u32> {
            self.default_mode
        }

        /// Give write access back to the output itself last.
        pub fn restore_root(&mut self) -> io::Result<()> {
            restore_output(self.root.as_raw_fd(), self.created_root, self.default_mode)?;
            self.default_mode = None;
            Ok(())
        }

        /// `linkat` from an open file to `rel`, which never replaces.
        fn link_fd(&mut self, fd: RawFd, rel: &Path) -> io::Result<()> {
            let (parent, name) = split(rel)?;
            let dir = self
                .folder(parent, false, &mut Vec::new())?
                .ok_or(io::ErrorKind::NotFound)?;
            let (from, name) = (proc_path(fd), cstr(name)?);
            // SAFETY: both strings are terminated and `dir` is open.
            let r = unsafe {
                libc::linkat(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    dir,
                    name.as_ptr(),
                    libc::AT_SYMLINK_FOLLOW,
                )
            };
            if r != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// The pinned folder `rel`, opened one component at a time from the
        /// output without following a link. Missing folders are made when
        /// `create` is set and listed in `made`; otherwise `None`.
        ///
        /// The descriptor is valid until the next call, which may close it.
        fn folder(
            &mut self,
            rel: &Path,
            create: bool,
            made: &mut Vec<PathBuf>,
        ) -> io::Result<Option<RawFd>> {
            self.clock += 1;
            if rel.as_os_str().is_empty() {
                return Ok(Some(self.root.as_raw_fd()));
            }
            if let Some(pin) = self.pins.get_mut(rel) {
                pin.used = self.clock;
                return Ok(Some(pin.fd.as_raw_fd()));
            }
            let mut at = PathBuf::new();
            let mut parent = (self.root.as_raw_fd(), self.root_volume);
            for c in rel.components() {
                let Component::Normal(name) = c else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                at.push(name);
                if let Some(pin) = self.pins.get_mut(&at) {
                    pin.used = self.clock;
                    parent = (pin.fd.as_raw_fd(), pin.volume);
                    continue;
                }
                let cname = cstr(name)?;
                let mut fresh = false;
                let fd = match self.open_dir(parent.0, &cname) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                        // SAFETY: `cname` is terminated and the parent is open.
                        if unsafe { libc::mkdirat(parent.0, cname.as_ptr(), NEW_FOLDER_MODE) } == 0
                        {
                            fresh = true;
                        } else {
                            let e = io::Error::last_os_error();
                            if e.kind() != io::ErrorKind::AlreadyExists {
                                return Err(e);
                            }
                        }
                        self.open_dir(parent.0, &cname)?
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    other => other?,
                };
                let st = stat_fd(fd.as_raw_fd())?;
                match self.seen.get(&at) {
                    // The message is the folder's path in the output, for
                    // the caller to word.
                    Some(known) if !self.same(known, &st.ident) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            at.to_string_lossy().into_owned(),
                        ));
                    }
                    Some(_) => {}
                    None => {
                        self.seen.insert(at.clone(), st.ident);
                    }
                }
                // Tests stand a folder in for a mount below the output.
                let below =
                    knob("HATCHZIP_PIPE_UNSUPPORTED_BELOW").is_some_and(|v| Path::new(&v) == at);
                let other = st.volume != parent.1 && !self.volumes.contains(&st.volume);
                if below || (other && !takes_unnamed(fd.as_raw_fd())) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        at.to_string_lossy().into_owned(),
                    ));
                }
                if other {
                    self.volumes.insert(st.volume);
                }
                if fresh {
                    let kind = if protects(parent.0) {
                        Created::Implicit
                    } else {
                        Created::Unprotected
                    };
                    self.created.insert(at.clone(), kind);
                    made.push(at.clone());
                }
                let raw = fd.as_raw_fd();
                self.pins.insert(
                    at.clone(),
                    Pin {
                        fd,
                        volume: st.volume,
                        used: self.clock,
                        known: st.ident.btime.is_some(),
                    },
                );
                parent = (raw, st.volume);
            }
            self.evict();
            Ok(Some(parent.0))
        }

        /// Whether a folder opened again is the one pinned before: the same
        /// device and inode, and the same birth time where its volume has
        /// one. Without it the inode number is all there is, which is why
        /// folders this run created are then never let go.
        fn same(&self, known: &Ident, now: &Ident) -> bool {
            known == now
        }

        /// Opens a folder below `dir`. When the system runs out of
        /// descriptors, the files kept open for hard links are let go first
        /// (links to them are then copied and checked instead), and only
        /// then is it an error, which names the limit.
        fn open_dir(&mut self, dir: RawFd, name: &CStr) -> io::Result<OwnedFd> {
            let full =
                |e: &io::Error| matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE));
            match open_dir_at(dir, name) {
                Err(e) if full(&e) && self.file_pins > 0 => {
                    for rec in self.published.values_mut() {
                        rec.pin = None;
                    }
                    self.file_pins = 0;
                    open_dir_at(dir, name)
                }
                other => other,
            }
            .map_err(|e| {
                if full(&e) {
                    io::Error::new(
                        e.kind(),
                        format!(
                            "this run needs more open folders than the {} open files the \
                             system allows it. Raise the limit (`ulimit -n`), then run again",
                            self.budget + RESERVED_FILES
                        ),
                    )
                } else {
                    e
                }
            })
        }

        /// Closes the folders used longest ago beyond [`FOLDER_PINS`]. The
        /// ones used in the current call are the newest and stay, and so do
        /// folders this run created that could not be recognized again.
        fn evict(&mut self) {
            while self.pins.len() > FOLDER_PINS {
                let oldest = self
                    .pins
                    .iter()
                    .filter(|(p, pin)| {
                        pin.used < self.clock && (pin.known || !self.created.contains_key(*p))
                    })
                    .min_by_key(|(_, pin)| pin.used)
                    .map(|(p, _)| p.clone());
                match oldest {
                    Some(p) => {
                        self.pins.remove(&p);
                        self.replace_evicted(&p);
                    }
                    // Everything left is in use or must stay; the raised
                    // descriptor limit carries it.
                    None => break,
                }
            }
        }

        /// A test knob: `HATCHZIP_PIPE_REPLACE_EVICTED=<folder>` moves that
        /// folder aside once it is let go and makes a new, empty one in its
        /// place.
        fn replace_evicted(&self, rel: &Path) {
            if knob("HATCHZIP_PIPE_REPLACE_EVICTED").is_none_or(|v| Path::new(&v) != rel) {
                return;
            }
            let (Ok(from), Ok(aside)) = (
                cstr(rel.as_os_str()),
                cstr(format!("{}.aside", rel.display()).as_ref()),
            ) else {
                return;
            };
            let root = self.root.as_raw_fd();
            // SAFETY: test-only calls on terminated paths below the output.
            unsafe {
                libc::renameat(root, from.as_ptr(), root, aside.as_ptr());
                libc::mkdirat(root, from.as_ptr(), 0o777);
            }
        }
    }

    /// Only the output itself needs to protect entries during the run.
    /// Strip trailing slashes and dots so even `out/.` is made as `out`.
    fn open_root(out: &Path) -> io::Result<(OwnedFd, bool)> {
        let out: PathBuf = out.components().collect();
        let name = cstr(out.as_os_str())?;
        let flags = libc::O_PATH | libc::O_DIRECTORY;
        match open_at(libc::AT_FDCWD, &name, flags) {
            Ok(root) => return Ok((root, false)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // Creating the parent of a missing `a/b/..` would also create the
        // output itself with ordinary mkdir -p permissions.
        let (parent, last) = split(&out).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "use a new output path without a trailing ..",
            )
        })?;
        let last = cstr(last)?;
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            fs::create_dir_all(parent)?;
            parent
        };
        let parent = open_at(libc::AT_FDCWD, &cstr(parent.as_os_str())?, flags)?;
        // SAFETY: `last` is terminated and the same parent stays open for both calls.
        let created =
            unsafe { libc::mkdirat(parent.as_raw_fd(), last.as_ptr(), NEW_FOLDER_MODE) } == 0;
        if !created {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        Ok((open_dir_at(parent.as_raw_fd(), &last)?, created))
    }

    fn restore_output(root: RawFd, created: bool, mode: Option<u32>) -> io::Result<()> {
        if created && let Some(mode) = mode {
            restore_default(&proc_path(root), mode, stat_fd(root)?.mode)?;
        }
        Ok(())
    }

    /// Calling `umask` would change it for every thread. If procfs cannot
    /// tell us, leave the permissions the kernel gave the folder alone.
    fn default_folder_mode() -> Option<u32> {
        let status = fs::read("/proc/self/status").ok()?;
        let mask = status
            .split(|&b| b == b'\n')
            .find_map(|line| line.strip_prefix(b"Umask:"))?;
        let mask = u32::from_str_radix(std::str::from_utf8(mask).ok()?.trim(), 8).ok()?;
        let mode = 0o777 & !mask;
        (mode & 0o022 != 0).then_some(mode)
    }

    fn restore_default(path: &CStr, mode: u32, current: u32) -> io::Result<()> {
        // Keep group inheritance from the parent. Some mounts fix the
        // permissions at mount time and reject even the normal mkdir mode.
        let inherited = current & libc::S_ISGID;
        match set_mode(path, mode | inherited) {
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(libc::EOPNOTSUPP) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    fn set_mode(path: &CStr, mode: u32) -> io::Result<()> {
        // SAFETY: `path` is terminated.
        if unsafe { libc::chmod(path.as_ptr(), mode as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether nobody but this user (or root) can rename entries in the
    /// folder `dir`: it is theirs or root's, no one else may write to it,
    /// or the sticky bit keeps others from renaming what isn't theirs; it
    /// has no access list granting more; and it is on a file system where
    /// all of that is enforced.
    fn protects(dir: RawFd) -> bool {
        let Ok(st) = stat_fd(dir) else {
            return false;
        };
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        if st.uid != me && st.uid != 0 {
            return false;
        }
        if st.mode & 0o022 != 0 && st.mode & libc::S_ISVTX == 0 {
            return false;
        }
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `dir` is open and `fs` is filled.
        if unsafe { libc::fstatfs(dir, &mut fs) } != 0
            || !PERMISSIONS_HOLD.contains(&(fs.f_type as i64))
        {
            return false;
        }
        let path = proc_path(dir);
        // SAFETY: both strings are terminated; a null buffer of length 0
        // only asks for the size.
        let r = unsafe {
            libc::getxattr(
                path.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if r >= 0 {
            return false;
        }
        matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENODATA | libc::ENOTSUP)
        )
    }

    /// Whether `dir` takes a file with no name.
    fn takes_unnamed(dir: RawFd) -> bool {
        let errno = match open_at(dir, c".", libc::O_TMPFILE | libc::O_RDWR) {
            Ok(_) => None,
            Err(e) => e.raw_os_error(),
        };
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `dir` is open and `fs` is filled.
        let kind = (unsafe { libc::fstatfs(dir, &mut fs) } == 0).then_some(fs.f_type as i64);
        unnamed_answer(errno, kind)
    }

    /// [`takes_unnamed`] once the probe's error and the file system's type
    /// are known. A plain "not supported" answers no. The kernel checks for
    /// write permission before it checks for support, so a folder this user
    /// can't write to answers by its file system instead: one that has always
    /// taken such files answers yes, anything else (NFS, CIFS, FUSE, FAT, an
    /// overlayfs older than Linux 6.6) may not, and then the older path is
    /// the safe choice. Any other error (no space, a read-only volume)
    /// answers yes and comes back when a write needs it.
    pub(super) fn unnamed_answer(errno: Option<i32>, fs_type: Option<i64>) -> bool {
        match errno {
            None => true,
            Some(libc::EOPNOTSUPP | libc::EISDIR) => false,
            Some(libc::EACCES | libc::EPERM) => {
                fs_type.is_some_and(|t| ALWAYS_UNNAMED.contains(&t))
            }
            Some(_) => true,
        }
    }

    /// Whether `/proc` is procfs, which `linkat` through `/proc/self/fd`
    /// needs.
    fn proc_mounted() -> bool {
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: the path is terminated and `fs` is filled.
        let ok = unsafe { libc::statfs(c"/proc/self/fd".as_ptr(), &mut fs) } == 0;
        ok && fs.f_type as i64 == PROC_SUPER_MAGIC
    }

    /// Raises the soft limit on open files to the hard one, and returns it.
    fn raise_file_limit() -> usize {
        let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: `lim` is filled by the first call and read by the second.
        unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
                return 1024;
            }
            if lim.rlim_cur < lim.rlim_max {
                let raised = libc::rlimit {
                    rlim_cur: lim.rlim_max,
                    rlim_max: lim.rlim_max,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                    lim = raised;
                }
            }
        }
        usize::try_from(lim.rlim_cur).unwrap_or(usize::MAX)
    }

    fn split(rel: &Path) -> io::Result<(&Path, &OsStr)> {
        match (rel.parent(), rel.file_name()) {
            (Some(parent), Some(name)) => Ok((parent, name)),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    fn cstr(s: &OsStr) -> io::Result<CString> {
        CString::new(s.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the path holds a NUL byte"))
    }

    fn proc_path(fd: RawFd) -> CString {
        CString::new(format!("/proc/self/fd/{fd}")).expect("no NUL in a number")
    }

    fn open_at(dir: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        loop {
            // SAFETY: `name` is terminated; the mode is read only with
            // `O_TMPFILE`, where it is what the file is created with.
            let fd = unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, 0o600) };
            if fd >= 0 {
                // SAFETY: the descriptor was just opened and is owned here.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// A folder below `dir`, never through a link. A link or a file in its
    /// place is `NotADirectory`.
    fn open_dir_at(dir: RawFd, name: &CStr) -> io::Result<OwnedFd> {
        open_at(
            dir,
            name,
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ENOTDIR | libc::ELOOP) => io::ErrorKind::NotADirectory.into(),
            _ => e,
        })
    }

    fn dup(fd: RawFd) -> io::Result<OwnedFd> {
        // SAFETY: `fd` is open; the new descriptor is owned here.
        let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if new < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(new) })
    }

    /// `statx` on a descriptor, through the system call itself: the musl
    /// the release binaries link against may predate its wrapper.
    fn stat_fd(fd: RawFd) -> io::Result<Stat> {
        let mut st: libc::statx = unsafe { std::mem::zeroed() };
        let mask = libc::STATX_BASIC_STATS | libc::STATX_BTIME | libc::STATX_MNT_ID;
        // SAFETY: the empty path is terminated and `st` is filled.
        let r = unsafe {
            libc::syscall(
                libc::SYS_statx,
                fd,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                mask,
                &mut st as *mut libc::statx,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        let dev = (st.stx_dev_major, st.stx_dev_minor);
        // Tests stand in for a file system without birth times.
        let btime = (st.stx_mask & libc::STATX_BTIME != 0
            && knob("HATCHZIP_PIPE_NO_BTIME").is_none())
        .then_some((st.stx_btime.tv_sec, st.stx_btime.tv_nsec));
        let volume = if st.stx_mask & libc::STATX_MNT_ID != 0 {
            (true, st.stx_mnt_id, 0)
        } else {
            (false, u64::from(dev.0), u64::from(dev.1))
        };
        Ok(Stat {
            ident: Ident {
                dev,
                ino: st.stx_ino,
                btime,
            },
            volume,
            mode: u32::from(st.stx_mode),
            uid: st.stx_uid,
            nlink: st.stx_nlink,
            ctime: (st.stx_ctime.tv_sec, st.stx_ctime.tv_nsec),
            size: st.stx_size,
            mtime: (st.stx_mtime.tv_sec, st.stx_mtime.tv_nsec),
        })
    }

    /// A test knob, read only by debug builds.
    fn knob(name: &str) -> Option<String> {
        if !cfg!(debug_assertions) {
            return None;
        }
        std::env::var(name).ok()
    }
}

/// The Secret Service (GNOME Keyring, KWallet, KeePassXC) over the session
/// bus, where the saved password list is kept.
#[cfg(all(feature = "keychain", target_os = "linux"))]
pub(crate) fn keychain() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    let store: std::sync::Arc<keyring_core::CredentialStore> =
        zbus_secret_service_keyring_store::Store::new()?;
    Ok(store)
}

/// The sandbox the program runs in, when it has one that may keep it from
/// the Secret Service: a Flatpak without `--talk-name=org.freedesktop.secrets`,
/// or a snap without the `password-manager-service` plug connected.
#[cfg(all(feature = "keychain", target_os = "linux"))]
pub(crate) fn keychain_sandbox() -> Option<&'static str> {
    if Path::new("/.flatpak-info").exists() {
        Some("Flatpak")
    } else if std::env::var_os("SNAP").is_some() {
        Some("snap")
    } else {
        None
    }
}

/// The store takes no settings for its items here.
#[cfg(all(feature = "keychain", target_os = "linux"))]
pub(crate) fn keychain_modifiers() -> &'static [(&'static str, &'static str)] {
    &[]
}

/// The parts of `start..end` that hold data rather than a hole. Moves the
/// file's position.
#[cfg(debug_assertions)]
#[cfg(target_os = "linux")]
pub(crate) fn data_ranges(file: &File, start: u64, end: u64) -> io::Result<Vec<(u64, u64)>> {
    let seek = |at: u64, whence| -> io::Result<u64> {
        let at = libc::off_t::try_from(at).map_err(|_| io::ErrorKind::InvalidInput)?;
        loop {
            // SAFETY: a plain call on a descriptor open for as long as `file` is.
            let found = unsafe { libc::lseek(file.as_raw_fd(), at, whence) };
            if found >= 0 {
                return Ok(found as u64);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    };
    let mut result = Vec::new();
    let mut at = start;
    while at < end {
        let data = match seek(at, libc::SEEK_DATA) {
            Ok(data) if data < end => data,
            Ok(_) => break,
            // No data from here to the end of the file.
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break,
            Err(e) => return Err(e),
        };
        let next = seek(data, libc::SEEK_HOLE)?.min(end);
        if next <= data {
            return Err(io::Error::other("invalid extent"));
        }
        result.push((data, next));
        at = next;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    /// A container's limit is in its own group or in one above it, by either
    /// version of control groups, and never more than the computer has.
    #[cfg(feature = "rar")]
    #[test]
    fn a_control_group_limits_the_memory() {
        let groups = "4:memory:/box/a\n3:cpuset:/\n1:cpu,memory:/b\n0::/c\nodd\n";
        let files = super::group_limits(groups);
        let files: Vec<_> = files.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            files,
            [
                "/sys/fs/cgroup/memory/box/a/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/box/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/b/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/memory.limit_in_bytes",
                "/sys/fs/cgroup/c/memory.max",
                "/sys/fs/cgroup/memory.max",
            ]
        );
        assert!(super::memory().is_some_and(|m| m > 64 << 20));
    }

    #[test]
    fn edit_removes_a_named_acl_missing_from_the_original() {
        use xattr::FileExt;
        let original = tempfile::tempfile().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let parent = std::fs::File::open(dir.path()).unwrap();
        // Linux POSIX ACL v2, with a named user in addition to the mode bits.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, permissions, id) in [
            (1u16, 6u16, u32::MAX),
            (2, 4, 12345),
            (4, 4, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(permissions.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        if let Err(e) = parent.set_xattr("system.posix_acl_default", &acl) {
            if e.raw_os_error() == Some(libc::ENOTSUP) {
                return;
            }
            panic!("setting test ACL: {e}");
        }
        use std::os::unix::fs::PermissionsExt;
        let copy = super::super::create_edit_file(&dir.path().join("stage")).unwrap();
        assert_eq!(copy.metadata().unwrap().permissions().mode() & 0o077, 0);
        assert!(copy.get_xattr(super::ACCESS_ACL).unwrap().is_none());
        super::edit_metadata(std::path::Path::new("."), &original, &copy).unwrap();
        assert_eq!(
            copy.get_xattr(super::ACCESS_ACL).unwrap(),
            original.get_xattr(super::ACCESS_ACL).unwrap()
        );
    }

    /// Runs on whatever holds the temporary folder: `TMPDIR` on btrfs or XFS
    /// shows the sharing, ext4 that there is none.
    #[test]
    fn a_reflinked_copy_holds_the_blocks() {
        use super::super::Held;
        use std::os::fd::AsRawFd;
        const FICLONE: u32 = 0x4004_9409;
        const LEN: u64 = 4 << 20;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let noise: Vec<u8> = (0..LEN).map(|i| (i * i % 251) as u8).collect();
        std::fs::write(&path, noise).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let alone = super::held_elsewhere(&file).unwrap();
        if alone == Held::Unknown {
            return;
        }
        assert_eq!(alone, Held::Bytes(0));
        let copy = std::fs::File::create(dir.path().join("copy")).unwrap();
        // SAFETY: two open descriptors.
        let cloned = unsafe { libc::ioctl(copy.as_raw_fd(), FICLONE as _, file.as_raw_fd()) } == 0;
        let all = if cloned { LEN } else { 0 };
        assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(all));
        // XFS has reflinks since 4.16 and mkfs turns them on, so a run there
        // that shares nothing tests nothing.
        if std::env::var_os("HATCHZIP_EXPECT_REFLINK").is_some() {
            assert!(cloned);
        }
        drop(copy);
        std::fs::remove_file(dir.path().join("copy")).unwrap();
        file.sync_all().unwrap();
        assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(0));
    }

    /// On 32-bit Android (armeabi-v7a) the C library's `off_t` is 32 bits,
    /// so a file offset past 2 GiB given to `fallocate`, `ftruncate` and the
    /// like is cut short. The code Android builds must call their 64-bit
    /// forms. That is `android.rs`, `unix.rs`, the bridge, and `linux.rs`
    /// except the items it builds only for Linux. Tests are left out.
    #[test]
    fn android_offsets_are_64_bit() {
        const NARROW: &[&str] = &[
            "libc::off_t",
            "libc::fallocate(",
            "libc::posix_fallocate(",
            "libc::posix_fadvise(",
            "libc::ftruncate(",
            "libc::truncate(",
            "libc::lseek(",
            "libc::pread(",
            "libc::pwrite(",
            "libc::preadv(",
            "libc::pwritev(",
            "libc::sendfile(",
            "libc::mmap(",
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let platform = root.join("src/platform");
        let mut files = vec![
            platform.join("android.rs"),
            platform.join("unix.rs"),
            platform.join("linux.rs"),
        ];
        let mut dirs = vec![root.join("../android/src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs")
                {
                    files.push(path);
                }
            }
        }
        let mut found = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            let linux = file.ends_with("linux.rs");
            let mut linux_only = false;
            for (n, line) in text.lines().enumerate() {
                if line.starts_with("mod tests") {
                    break;
                }
                if linux && line == "#[cfg(target_os = \"linux\")]" {
                    linux_only = true;
                    continue;
                }
                if linux_only {
                    // An item of one line, or the closing brace of a longer one.
                    if line == "}" || (!line.starts_with(' ') && line.ends_with(';')) {
                        linux_only = false;
                    }
                    continue;
                }
                if NARROW.iter().any(|call| line.contains(call)) {
                    found.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "32-bit offsets on armeabi-v7a:\n{}",
            found.join("\n")
        );
    }

    /// FAT and exFAT get a flush of the drive's cache after the batch's
    /// `syncfs`; file systems whose `syncfs` issues one do not.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_batch_on_fat_or_exfat_also_flushes_the_drive_cache() {
        use super::syncfs_leaves_drive_cache;
        assert!(syncfs_leaves_drive_cache(0x4D44));
        assert!(syncfs_leaves_drive_cache(0x2011_BAB0));
        for kind in [0xEF53, 0x5846_5342, 0x9123_683E, 0x0102_1994] {
            assert!(!syncfs_leaves_drive_cache(kind), "{kind:#x}");
        }
        // And the call itself, on whatever the temporary folder is.
        let dir = tempfile::tempdir().unwrap();
        super::sync_batch(dir.path()).unwrap();
    }

    /// Mount points come from the fifth field, escapes undone.
    #[test]
    fn mount_points_are_read_from_the_fifth_field() {
        let table = b"22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
            40 22 0:35 / /home/a\\040b/out/c\\134d rw - tmpfs tmpfs rw\n\
            41 22 8:1 /x /mnt/bind\\011x rw - ext4 /dev/sda1 rw\n";
        use std::path::Path;

        let got = super::mount_points(table);
        assert_eq!(
            got,
            [
                Path::new("/"),
                Path::new("/home/a b/out/c\\d"),
                Path::new("/mnt/bind\tx")
            ]
        );
        // The temporary folder has nothing mounted below it.
        let dir = tempfile::tempdir().unwrap();
        assert!(super::mounts_below(dir.path()).unwrap().is_empty());
    }

    /// Which answers to the `O_TMPFILE` check keep a run on files with no
    /// name, and which send it to the part-file path.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_unnamed_file_check_falls_back_only_where_it_must() {
        use super::pipe::unnamed_answer;
        const EXT4: i64 = 0xEF53;
        const NFS: i64 = 0x6969;
        assert!(unnamed_answer(None, Some(NFS)));
        assert!(!unnamed_answer(Some(libc::EOPNOTSUPP), Some(EXT4)));
        assert!(!unnamed_answer(Some(libc::EISDIR), Some(EXT4)));
        // No write permission hides whether it is supported: only a file
        // system that has always had it answers yes then.
        assert!(unnamed_answer(Some(libc::EACCES), Some(EXT4)));
        assert!(unnamed_answer(Some(libc::EPERM), Some(0xCA45_1A4E)));
        assert!(!unnamed_answer(Some(libc::EACCES), Some(0x794C_7630)));
        assert!(!unnamed_answer(Some(libc::EACCES), Some(0x2FC1_2FC1)));
        assert!(!unnamed_answer(Some(libc::EACCES), Some(NFS)));
        assert!(!unnamed_answer(Some(libc::EACCES), None));
        // The writes that need room or a writable volume report those.
        assert!(unnamed_answer(Some(libc::ENOSPC), Some(NFS)));
        assert!(unnamed_answer(Some(libc::EDQUOT), Some(EXT4)));
        assert!(unnamed_answer(Some(libc::EROFS), Some(EXT4)));
    }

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
