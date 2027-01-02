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

pub use super::unix::{
    LINKS_COME_BACK, MAX_ALLOCATION_UNIT, SYMLINKS, Uncached, allocated_bytes, allocation_unit,
    apply_mode, create_new_no_follow, create_symlink, create_symlink_new, device, download_mark,
    file_identity, file_on_filesystem_of, flush_open, flush_renamed, foreign_owner,
    hard_link_beneath, hold_exclusive, is_locked, journal_save_orders_renames, link_count,
    local_parts, local_time, mark_download, meta_identity, mode_hides, name_len, name_problem,
    names, no_hard_links, open_exclusive, open_existing_no_follow, open_folder_no_follow,
    open_read_no_follow, open_source, opened_for_writing, others_can_read, path_identity, path_len,
    read_at, read_back_open, read_back_read, read_exact_at, remove_same, rename_flushed, safe_name,
    same_file, same_filesystem, set_len_now, set_mode_no_follow, settled_identity, shown_path,
    symlink_is_ours, sync_dir, unlock_file, unlock_file_no_follow, unlock_folder, unread_cause,
    write_all_at, zip_link_target, zip_mode,
};

fn list_attributes(p: *const libc::c_char, buf: *mut libc::c_char, len: usize) -> isize {
    // SAFETY: the caller passes a terminated path and a buffer of `len`.
    unsafe { libc::listxattr(p, buf, len, libc::XATTR_NOFOLLOW) }
}

pub(crate) fn edit_metadata_size(path: &Path, original: &File) -> io::Result<u64> {
    let mut bytes = 0u64;
    for name in super::unix::xattr_names(path, list_attributes)? {
        let name = std::ffi::CString::new(name)?;
        // SAFETY: a null buffer requests the size only, including a
        // resource fork without reading its contents into memory.
        let size = unsafe {
            libc::fgetxattr(
                original.as_raw_fd(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                0,
            )
        };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        bytes = bytes.saturating_add(size as u64);
    }
    Ok(bytes)
}

pub(crate) fn edit_metadata(_path: &Path, original: &File, copy: &File) -> io::Result<()> {
    copy.set_permissions(super::unix::edit_owner(original, copy)?)?;
    // SAFETY: both descriptors stay open. Only metadata is requested, so
    // the ZIP data and record offsets are unaffected.
    let flags = libc::COPYFILE_XATTR | libc::COPYFILE_ACL;
    if unsafe {
        libc::fcopyfile(
            original.as_raw_fd(),
            copy.as_raw_fd(),
            std::ptr::null_mut(),
            flags,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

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

/// Whether the item's data is in the cloud and not on this Mac, so that
/// reading it, or listing it when it is a folder, would download it.
pub fn is_placeholder(meta: &std::fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    meta.st_flags() & SF_DATALESS != 0
}

unsafe extern "C" {
    fn getiopolicy_np(kind: libc::c_int, scope: libc::c_int) -> libc::c_int;
    fn setiopolicy_np(kind: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

// From sys/resource.h; libc has neither.
const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: libc::c_int = 1;
const IOPOL_SCOPE_PROCESS: libc::c_int = 0;

/// While this lives, reading a cloud placeholder fails in this process
/// instead of downloading it, so a file whose data leaves the Mac after it
/// was looked at is not fetched either.
pub struct NoDownloads(libc::c_int);

impl NoDownloads {
    pub fn begin() -> Self {
        // SAFETY: both calls take integers and touch no memory of ours.
        unsafe {
            let before = getiopolicy_np(
                IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
                IOPOL_SCOPE_PROCESS,
            );
            setiopolicy_np(
                IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
                IOPOL_SCOPE_PROCESS,
                IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
            );
            Self(before)
        }
    }
}

impl Drop for NoDownloads {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: as above.
            unsafe {
                setiopolicy_np(
                    IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
                    IOPOL_SCOPE_PROCESS,
                    self.0,
                );
            }
        }
    }
}

/// Attributes macOS attaches for its own bookkeeping on this Mac, which say
/// nothing the person put there and which it gives a file again on its own:
/// which app wrote the file, which apps may open it, and when it was last
/// opened. Every file an app touches has some of them, so counting them
/// would refuse every folder.
const SYSTEM_XATTRS: [&str; 3] = [
    "com.apple.provenance",
    "com.apple.macl",
    "com.apple.lastuseddate#PS",
];

/// The flags a ZIP has no place for: hidden, and the ones that keep a file
/// from being changed or removed. `UF_COMPRESSED` and the like only say how
/// the system stores the file.
const LOST_FLAGS: u32 = libc::UF_NODUMP
    | libc::UF_IMMUTABLE
    | libc::UF_APPEND
    | libc::UF_OPAQUE
    | libc::UF_HIDDEN
    | libc::SF_IMMUTABLE
    | libc::SF_APPEND;

const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
const ACL_FIRST_ENTRY: libc::c_int = 0;

unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_set_fd(fd: libc::c_int, acl: *mut libc::c_void) -> libc::c_int;
    fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
    fn acl_get_entry(
        acl: *mut libc::c_void,
        entry_id: libc::c_int,
        entry: *mut *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_free(obj: *mut libc::c_void) -> libc::c_int;
}

/// Inherited read grants can override mode 0600 on macOS. Replace the
/// ACL on the open file before writing any private state.
pub(crate) fn create_private_file(path: &Path) -> io::Result<File> {
    let file = super::create_edit_file(path)?;
    // SAFETY: the descriptor stays open and the empty ACL is freed once.
    unsafe {
        let acl = acl_init(0);
        if acl.is_null() {
            return Err(io::Error::last_os_error());
        }
        let rc = acl_set_fd(file.as_raw_fd(), acl);
        let error = (rc != 0).then(io::Error::last_os_error);
        acl_free(acl);
        error.map_or(Ok(file), Err)
    }
}

fn has_acl(path: &Path) -> io::Result<bool> {
    let c = super::unix::c_path(path)?;
    // SAFETY: the path is terminated; the list returned is freed below.
    let acl = unsafe { acl_get_link_np(c.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        return Ok(false);
    }
    let mut entry = std::ptr::null_mut();
    // SAFETY: `acl` is a list this call returned and not yet freed.
    let any = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) } == 0;
    // SAFETY: freed once.
    unsafe { acl_free(acl) };
    Ok(any)
}

/// What the item at `path` carries that a ZIP made by pack does not bring
/// back: extended attributes (a resource fork, Finder tags and the
/// quarantine mark are stored as such), an access control list, and file
/// flags. `meta` is the item's own, not followed.
pub fn lost_metadata(path: &Path, meta: &std::fs::Metadata) -> io::Result<Vec<super::Lost>> {
    use std::os::macos::fs::MetadataExt;

    let mut names = super::unix::xattr_names(path, list_attributes)?;
    names.retain(|n| !SYSTEM_XATTRS.contains(&n.as_str()));
    let mut lost: Vec<super::Lost> = Vec::new();
    let mut other = Vec::new();
    for name in names {
        match xattr_kind(&name) {
            Some(kind) if lost.iter().any(|l| l.kind == kind) => {}
            Some(kind) => lost.push(super::Lost::of(kind)),
            None => other.push(name),
        }
    }
    if !other.is_empty() {
        lost.push(super::Lost {
            kind: "other extended attributes",
            detail: super::unix::describe_xattrs(&other),
        });
    }
    if has_acl(path)? {
        lost.push(super::Lost::of("an access control list"));
    }
    if meta.st_flags() & LOST_FLAGS != 0 {
        lost.push(super::Lost {
            kind: "file flags",
            detail: "file flags, such as hidden or locked".into(),
        });
    }
    Ok(lost)
}

/// What the Finder and the system keep in an extended attribute of this
/// name, for the ones they are known to write.
fn xattr_kind(name: &str) -> Option<&'static str> {
    Some(match name {
        "com.apple.ResourceFork" => "a resource fork",
        "com.apple.FinderInfo" => "Finder information (a label, a custom icon or a type)",
        "com.apple.metadata:_kMDItemUserTags" => "Finder tags",
        "com.apple.metadata:kMDItemFinderComment" => "a Finder comment",
        "com.apple.quarantine" => "the quarantine mark of a downloaded file",
        "com.apple.metadata:kMDItemWhereFroms" => "where it was downloaded from",
        n if n.starts_with("com.apple.cs.") => "a code signature kept in attributes",
        _ => return None,
    })
}

/// The name of the file system `dir` is on, and whether it is local.
fn file_system(dir: &Path) -> Option<(String, bool)> {
    file_system_of(&File::open(dir).ok()?).ok()
}

/// The name of the file system `f` is on, and whether it is local.
fn file_system_of(f: &File) -> io::Result<(String, bool)> {
    // SAFETY: all zeros is a valid `statfs`, which the call fills.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(f.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel fills `f_fstypename` with a terminated name.
    let kind = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
    Ok((
        kind.to_string_lossy().into_owned(),
        st.f_flags & libc::MNT_LOCAL as u32 != 0,
    ))
}

/// What APFS may hold past the data of a file larger than
/// [`crate::fsutil::LARGE_FILE`] while it is written: files of 256 MiB
/// to 1 GiB written several at once kept up to 14.25 MiB each more than
/// their size, in steps of 2 MiB, after `fsync`, `F_FULLFSYNC`, a rename and
/// 20 s; files of 160 MiB or less only do on a slow disk. Finished files
/// give it back ([`give_back_ahead`]); the files being written at once still
/// hold it. A file system that can't be asked is taken for APFS. HFS+ and
/// the others were not measured.
pub fn large_file_slack(dir: &Path) -> u64 {
    match File::open(dir).and_then(|d| file_system_of(&d)) {
        Ok((kind, _)) if kind != "apfs" => 0,
        _ => 20 << 20,
    }
}

/// A file at least this long may have had blocks taken ahead of it; see
/// [`give_back_ahead`]. Of files shorter than 8 MiB none was seen to.
const AHEAD_FROM: u64 = 1 << 20;

/// Gives back what APFS took ahead of `file`, whose data is all written.
/// Returns whether there was anything to do.
///
/// When a file's data reaches the disk while the file still grows, as on a
/// slow or busy disk, APFS takes blocks past its end for what may follow, 16
/// MiB at a time for a large file, and the finished file keeps what it did
/// not use. A file of 100 MiB written with a pause of 10 ms after each MiB
/// kept 13 MiB, on macOS 15.8 and 26.7 alike; written at once, nothing. The
/// flush of a finished file can take more. Closing the file, a full flush, a
/// same-size `ftruncate` and punching past the end all leave it. Making the
/// file longer and cutting it back gives it all back at once, and the flush
/// after that takes nothing more, also where nothing was taken yet. So every
/// file is treated, not only one that shows it. It mostly took 0.1 to 7 ms
/// on GitHub's runners, up to 35 ms at times, and once 0.9 s on a disk image.
///
/// This moves the file's modification time, which is set after it.
pub fn give_back_ahead(file: &File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    // FAT and exFAT write zeros up to the longer length.
    if len < AHEAD_FROM || file_system_of(file)?.0 != "apfs" {
        return Ok(false);
    }
    // A file as long as any may be has nothing to grow by, and keeps it.
    if file.set_len(len + AHEAD_FROM).is_err() {
        return Ok(false);
    }
    file.set_len(len)?;
    Ok(true)
}

/// Why pack does not remove files from the file system `dir` is on: one
/// whose flush it cannot rely on, a network or FUSE mount, or one that
/// cannot tell a changed file from an unchanged one, FAT and exFAT.
pub fn unreliable_filesystem(dir: &Path) -> Option<&'static str> {
    // Fails closed: a file system that cannot be asked is not trusted.
    let Some((kind, local)) = file_system(dir) else {
        return Some(super::UNKNOWN_FS);
    };
    match kind.as_str() {
        k if k.contains("fuse") => Some(super::FUSE),
        "msdos" => Some(super::FAT),
        "exfat" => Some(super::EXFAT),
        _ => (!local).then_some(super::NETWORK),
    }
}

/// The largest file `dir`'s file system holds, when that is less than any
/// archive may need: 4 GiB less one byte on FAT.
pub fn max_file_size(dir: &Path) -> Option<u64> {
    (file_system(dir)?.0 == "msdos").then_some(u32::MAX as u64)
}

/// The folder of a cloud sync client that `path` is inside, if one can be
/// told: iCloud Drive, and the File Provider folders OneDrive, Dropbox,
/// Google Drive and Box are given under `~/Library/CloudStorage`. Removing
/// a file there can remove it from the cloud and every other device.
///
/// Two more signs are looked for that do not depend on those two paths.
/// Neither could be tried on a Mac that keeps its Desktop and Documents in
/// iCloud, so neither is promised:
///
/// - A link inside iCloud Drive's own folder to a folder elsewhere, which
///   is how folders kept in iCloud while they stay in the home folder are
///   expected to be tied to it. A folder inside what such a link points to
///   is refused.
/// - The dataless flag on the folder or one above it, which marks a folder
///   whose contents are in the cloud and not on this Mac. Files with that
///   flag are refused one by one in any case ([`special_file`]).
pub fn sync_root(path: &Path) -> Option<String> {
    use std::os::macos::fs::MetadataExt;

    let home = std::env::home_dir()?;
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    let known = ["Library/Mobile Documents", "Library/CloudStorage"]
        .into_iter()
        .map(|dir| home.join(dir))
        .find(|root| path.starts_with(root));
    if let Some(root) = known {
        return Some(root.display().to_string());
    }
    let drive = home.join("Library/Mobile Documents/com~apple~CloudDocs");
    let linked = std::fs::read_dir(drive)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
        .filter_map(|e| std::fs::canonicalize(e.path()).ok())
        .find(|target| target.is_dir() && path.starts_with(target));
    if let Some(root) = linked {
        return Some(format!("{} (linked from iCloud Drive)", root.display()));
    }
    path.ancestors()
        .find(|dir| std::fs::symlink_metadata(dir).is_ok_and(|m| m.st_flags() & SF_DATALESS != 0))
        .map(|root| root.display().to_string())
}

/// `PATH_MAX` is 1024 bytes on macOS, including the terminating NUL;
/// `.hatchzip-part` is added to a file's path while it is written.
pub const MAX_PATH_LEN: usize = 1023 - ".hatchzip-part".len();

/// The longest symlink target, by the same `PATH_MAX`: APFS took 1,023
/// bytes and refused 1,024 with `ENAMETOOLONG` (macOS 27.0).
pub const MAX_LINK_TARGET: usize = 1023;

/// macOS has no `syncfs`, so every file and folder of a batch is handed to
/// the drive on its own ([`stage_file`], [`stage_dir`]) before
/// [`sync_batch`].
pub const SYNC_EACH_FILE: bool = true;

/// How much memory a compressed tar's walk may give to blocks decoded ahead
/// on other threads: their output, their decoders' dictionaries and the
/// block being handed out, all counted. A 32-bit build gets half.
pub const DECODE_AHEAD_BYTES: u64 = if cfg!(target_pointer_width = "64") {
    192 << 20
} else {
    96 << 20
};

/// The largest LZMA2 dictionary a resume point inside an xz block saves.
/// The state is about that large, and checking it holds up to four copies
/// in memory for a moment. A 32-bit build gets 16 MiB.
pub const SNAPSHOT_DICT_MAX: u32 = if cfg!(target_pointer_width = "64") {
    64 << 20
} else {
    16 << 20
};

/// The largest dictionary a solid RAR may have to be extracted in place. A
/// resume point writes all of it to disk, and holds two in memory while it
/// is checked.
#[cfg(feature = "rar")]
pub const RAR_DICT_MAX: u64 = if cfg!(target_pointer_width = "64") {
    1 << 30
} else {
    32 << 20
};

/// How much memory this computer has. `None` if it can't be read.
#[cfg(feature = "rar")]
pub fn memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = size_of::<u64>();
    // SAFETY: the name is terminated, and `len` is the size of `bytes`,
    // which the call fills.
    let failed = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (failed == 0 && len == size_of::<u64>()).then_some(bytes)
}

/// A batch's finished files are staged together at its commit or resume
/// point, several at a time ([`super::flush_files`]), not one at a time on
/// the thread that wrote them. A compressed tar is decoded on one thread,
/// which otherwise waited for each `fsync` in turn: a `.tar.gz` of 20,000
/// files of 1 to 4 KB took 3.04 s in place instead of 3.89 s (medians of 7
/// cold runs, Apple M6); one of 2,834 larger files gained nothing
/// measurable. Each `fsync` still comes before the batch's one
/// `F_FULLFSYNC` and before anything claims the file. A file its owner may
/// not read is flushed as it is finished; see [`super::defers_flush`].
pub const DEFER_FILE_SYNC: bool = true;

/// How many threads write the large files of a unit decoded on one, for
/// output to `out`, unless the run says; see `crate::writers`. None: no
/// measured gain here.
pub fn parallel_writers(_out: &Path) -> Option<usize> {
    None
}

/// Whether a file system of this name keeps what fcntl(2) says of
/// `F_FULLFSYNC`: it "drains the entire queue of the device", so "data that
/// had been fsync'd on the same device before is guaranteed to be persisted
/// when this call returns". APFS and HFS+ are the two that Git's
/// `core.fsyncMethod=batch`, which flushes the same way, is documented to
/// be as safe on as a flush per file. Every other one keeps a flush of its
/// own per file.
fn flushes_together(kind: &[u8]) -> bool {
    matches!(kind, b"apfs" | b"hfs")
}

/// Whether one `F_FULLFSYNC` of the folder `out` also covers `file`: both
/// are on one volume, and it is one of [`flushes_together`]. A folder below
/// `out` can be another volume's mount point.
fn staged_with(file: &File, out: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: all zeros is a valid `statfs`, which the call fills.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel fills `f_fstypename` with a terminated name.
    let kind = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
    let (dev, out_dev) = (file.metadata()?.dev(), std::fs::metadata(out)?.dev());
    Ok(covered(kind.to_bytes(), dev, out_dev))
}

/// [`staged_with`] once the file system's name and both devices are known.
fn covered(kind: &[u8], dev: u64, out_dev: u64) -> bool {
    flushes_together(kind) && dev == out_dev
}

/// Hands a file or folder a batch is done with to the drive. `fsync` moves
/// its data and attributes there and reports a failed write, without asking
/// the drive to empty its own cache, which is what makes `F_FULLFSYNC` slow:
/// one per file is where an archive of many small files spent its time.
/// Nothing staged is durable until [`sync_batch`] has returned for `out`.
/// What that call would not cover is flushed in full here instead.
fn stage(file: &File, out: &Path) -> io::Result<()> {
    if !staged_with(file, out)? {
        return file.sync_all();
    }
    loop {
        // SAFETY: the descriptor is open for as long as `file` is.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Stages a file a batch has finished writing; see [`stage`].
pub fn stage_file(file: &File, out: &Path) -> io::Result<()> {
    stage(file, out)
}

/// Stages a folder that holds new names of a batch; see [`stage`].
pub fn stage_dir(dir: &Path, out: &Path) -> io::Result<()> {
    stage(&File::open(dir)?, out)
}

/// Whether a full flush (`File::sync_all`) of a file in the folder `dir`
/// also does what [`sync_batch`] does for `out`: `dir` is on the same
/// volume, one of [`flushes_together`], so that `F_FULLFSYNC` drains what
/// was staged for `out` too. False when it can't be told.
pub fn full_flush_covers(dir: &Path, out: &Path) -> bool {
    File::open(dir)
        .and_then(|d| staged_with(&d, out))
        .unwrap_or(false)
}

/// Not needed here: each file and folder is flushed on its own, whatever
/// file system it is on.
pub fn mounts_below(_out: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    Ok(Vec::new())
}

/// Makes durable everything staged for the batch in `out`: one
/// `F_FULLFSYNC`, which `File::sync_all` issues here and which is the only
/// call that gets data past the drive's own cache. It is asked of `out`
/// itself, so the folder is flushed by it as well. Where nothing was only
/// staged, it is one flush more than needed.
pub fn sync_batch(out: &Path) -> io::Result<()> {
    File::open(out)?.sync_all()
}

/// Whether this system can treat different names as one file on a case-sensitive
/// filesystem. APFS and HFS+ do: names equal after Unicode normalization are one
/// file, such as U+212A KELVIN SIGN and `K`.
pub const NORMALIZES_NAMES: bool = true;

/// Whether `dir` is known to keep apart names that differ only in case. Only
/// APFS and HFS+ are taken at their word: a network or FUSE volume reports
/// what its server claims. A debug build told to apply Android's rules
/// answers no, as Android does.
pub fn case_sensitive(dir: &Path) -> bool {
    !super::android_rules_forced() && dir_case_sensitive(dir) == Some(true)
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

/// Whether the file system `file` is on keeps a file's number for as long
/// as the file lives: `Some(true)` only for APFS and HFS+, whose numbers
/// are on disk. FAT and exFAT have none of their own: the numbers are made
/// up, and the same file can get another one after a remount. Network
/// shares and FUSE mounts may hand out numbers of their own, and any other
/// is not known: `None`, which the caller refuses.
pub fn keeps_file_numbers(file: &File) -> io::Result<Option<bool>> {
    // SAFETY: all zeros is a valid `statfs`, which the call fills.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel fills `f_fstypename` with a terminated name.
    let kind = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
    Ok(match kind.to_bytes() {
        b"msdos" | b"exfat" => Some(false),
        b"apfs" | b"hfs" => Some(true),
        _ => None,
    })
}

pub(super) fn block_size(file: &File) -> io::Result<u64> {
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
    punch_blocks(file, start, end - start)
}

/// [`punch_hole`] for a range already on whole blocks of `file`, without
/// asking the filesystem for its block size again.
pub(super) fn punch_blocks(file: &File, start: u64, len: u64) -> io::Result<bool> {
    let (Ok(off), Ok(len)) = (i64::try_from(start), i64::try_from(len)) else {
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
            // ENOSPC was put down to APFS refusing a file that shares blocks
            // with a clone. macOS 27.0 does not refuse one: the call
            // succeeds and the file's allocated size falls, but no space
            // comes back ([`held_elsewhere`] tells).
            // macOS 27's FAT32 driver (fskit) answers ENOTTY, where older
            // releases answered ENOTSUP.
            Some(libc::ENOTSUP | libc::EINVAL | libc::ENOSPC | libc::ENOTTY) => {
                // A refusal turns freeing off for the rest of the run and
                // nothing else says why, so debug builds name the error.
                if cfg!(debug_assertions) {
                    eprintln!("hatchzip: F_PUNCHHOLE refused {len} bytes at {off}: {e}");
                }
                return Ok(false);
            }
            _ => {
                // The sparse writer turns punching off on this too, silently.
                if cfg!(debug_assertions) {
                    eprintln!("hatchzip: F_PUNCHHOLE failed for {len} bytes at {off}: {e}");
                }
                return Err(e);
            }
        }
    }
}

/// How much of `file` a clone or a snapshot holds too: what APFS allocated
/// for its data less what it says is private to it, "not trapped inside a
/// clone or snapshot" (`getattrlist(2)`). A resource fork counts in neither.
/// Data not yet on disk is allocated but not private, so a file that looks
/// shared is flushed and asked again.
///
/// A file the system compressed keeps its data in the resource fork, which
/// has no private size, so for one there is no answer.
///
/// A file that was never cloned lacks `EF_MAY_SHARE_BLOCKS`, so only a
/// snapshot can hold its data. The flag stays after the clone is deleted, and
/// such a file in a snapshot counts as cloned. The clone count can't tell: it
/// is 1 again once one byte of either file changed.
///
/// HFS+ has neither clones nor snapshots of its own.
pub fn held_elsewhere(file: &File) -> io::Result<super::Held> {
    use super::Held;
    use std::os::macos::fs::MetadataExt;
    match file_system_of(file)?.0.as_str() {
        "apfs" => {}
        "hfs" => return Ok(Held::Bytes(0)),
        _ => return Ok(Held::Unknown),
    }
    if file.metadata()?.st_flags() & libc::UF_COMPRESSED != 0 {
        return Ok(Held::Unknown);
    }
    match shared_bytes(file)? {
        Some((0, _)) => return Ok(Held::Bytes(0)),
        Some(_) => {}
        None => return Ok(Held::Unknown),
    }
    // SAFETY: a plain call on an open descriptor.
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(match shared_bytes(file)? {
        Some((n, false)) if n > 0 => Held::Snapshot(n),
        Some((n, _)) => Held::Bytes(n),
        None => Held::Unknown,
    })
}

/// Writes out everything the volume of `dir` still has in memory and waits
/// for it, for a caller about to ask [`held_elsewhere`] about many files: on
/// APFS a file not on disk yet looks shared, and each of those would be
/// flushed on its own. Returns whether there was a reason to; the other file
/// systems answer without. The drive's own cache is left as it is.
pub fn flush_to_ask(dir: &Path) -> io::Result<bool> {
    // From unistd.h; the libc crate has neither.
    const SYNC_VOLUME_WAIT: libc::c_int = 2;
    unsafe extern "C" {
        fn fsync_volume_np(fd: libc::c_int, flags: libc::c_int) -> libc::c_int;
    }
    let dir = File::open(dir)?;
    if file_system_of(&dir)?.0 != "apfs" {
        return Ok(false);
    }
    // SAFETY: a plain call on an open descriptor.
    match unsafe { fsync_volume_np(dir.as_raw_fd(), SYNC_VOLUME_WAIT) } {
        0 => Ok(true),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The bytes allocated for the data of `file` that are not private to it, and
/// whether the file was ever cloned, or `None` if the file system does not
/// say how many.
fn shared_bytes(file: &File) -> io::Result<Option<(u64, bool)>> {
    // From sys/stat.h; the libc crate lacks it.
    const EF_MAY_SHARE_BLOCKS: u64 = 1;
    #[repr(C, packed(4))]
    struct Answer {
        len: u32,
        returned: libc::attribute_set_t,
        allocated: libc::off_t,
        private: libc::off_t,
        flags: u64,
    }
    // SAFETY: integers only, for which all zeros is a value.
    let (mut ask, mut got): (libc::attrlist, Answer) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    ask.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    ask.commonattr = libc::ATTR_CMN_RETURNED_ATTRS;
    ask.fileattr = libc::ATTR_FILE_DATAALLOCSIZE;
    ask.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE | libc::ATTR_CMNEXT_EXT_FLAGS;
    // SAFETY: both point to live values, and the size is the answer's own.
    let r = unsafe {
        libc::fgetattrlist(
            file.as_raw_fd(),
            (&raw mut ask).cast(),
            (&raw mut got).cast(),
            size_of::<Answer>(),
            libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // An attribute the file system lacks is left out, and what follows it
    // moves up.
    let returned = got.returned;
    if returned.fileattr & ask.fileattr == 0
        || returned.forkattr & libc::ATTR_CMNEXT_PRIVATESIZE == 0
    {
        return Ok(None);
    }
    let bytes = |n: libc::off_t| u64::try_from(n).unwrap_or(0);
    let cloned = returned.forkattr & libc::ATTR_CMNEXT_EXT_FLAGS == 0
        || got.flags & EF_MAY_SHARE_BLOCKS != 0;
    Ok(Some((
        bytes(got.allocated).saturating_sub(bytes(got.private)),
        cloned,
    )))
}

/// Which programs have the file at `path` open, or mapped after closing it.
/// Found by the file and not by the name it was opened under. This process
/// is left out. Another user's processes are not seen without root. A
/// program that only watches the file for changes does not count.
pub fn open_elsewhere(path: &Path) -> io::Result<super::OpenElsewhere> {
    use super::OpenElsewhere;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    // From libproc.h; the libc crate has neither.
    const PROC_ALL_PIDS: u32 = 1;
    const EXCLUDE_EVTONLY: u32 = 2;
    unsafe extern "C" {
        fn proc_listpidspath(
            kind: u32,
            info: u32,
            path: *const c_char,
            flags: u32,
            buffer: *mut c_void,
            size: c_int,
        ) -> c_int;
    }

    let c = CString::new(path.as_os_str().as_bytes())?;
    let mut pids: Vec<c_int> = vec![0; 64];
    let found = loop {
        let size = size_of_val(pids.as_slice());
        // SAFETY: a terminated path, and a buffer with its size in bytes.
        let filled = unsafe {
            proc_listpidspath(
                PROC_ALL_PIDS,
                0,
                c.as_ptr(),
                EXCLUDE_EVTONLY,
                pids.as_mut_ptr().cast(),
                size as c_int,
            )
        };
        let Ok(filled) = usize::try_from(filled) else {
            return Err(io::Error::last_os_error());
        };
        if filled < size {
            break filled / size_of::<c_int>();
        }
        pids.resize(pids.len() * 2, 0);
    };
    pids.truncate(found);
    pids.retain(|&pid| pid > 0 && pid.cast_unsigned() != std::process::id());
    if pids.is_empty() {
        return Ok(OpenElsewhere::No);
    }
    let mut names: Vec<String> = pids
        .into_iter()
        .filter_map(|pid| {
            let mut name = [0u8; 256];
            // SAFETY: a buffer with its size, one byte kept for the end.
            let len = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), 255) };
            let name = (len > 0).then(|| CStr::from_bytes_until_nul(&name).ok())??;
            Some(name.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    Ok(OpenElsewhere::Yes(names))
}

/// Where the hole that `file` ends in at `end` begins, or `end` when the
/// byte before it is data. `SEEK_DATA` answers from the filesystem's own map
/// of unallocated ranges, so this never reads the hole. Its answer only
/// shrinks when the filesystem counts some zeros as data. `None` when the
/// filesystem can't say. The file's position is put back where it was, as
/// the caller writes from there next, and only failing that is an error.
pub(super) fn hole_before(file: &File, end: u64) -> io::Result<Option<u64>> {
    // Only APFS was measured to back an old hole again, and only its answers
    // are trusted with a punch.
    if !on_apfs(file) {
        return Ok(None);
    }
    let fd = file.as_raw_fd();
    let was = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
    if was == -1 {
        return Err(io::Error::last_os_error());
    }
    let found = first_hole_byte(file, end).ok();
    if unsafe { libc::lseek(fd, was, libc::SEEK_SET) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(found)
}

fn first_hole_byte(file: &File, end: u64) -> io::Result<u64> {
    let data_from = |at: u64| -> io::Result<u64> {
        let at = i64::try_from(at).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        match unsafe { libc::lseek(file.as_raw_fd(), at, libc::SEEK_DATA) } {
            -1 => match io::Error::last_os_error() {
                // No data from `at` to the end of the file.
                e if e.raw_os_error() == Some(libc::ENXIO) => Ok(u64::MAX),
                e => Err(e),
            },
            d => Ok(d as u64),
        }
    };
    // The first offset with no data between it and `end`.
    let (mut lo, mut hi) = (0, end);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if data_from(mid)? >= end {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    // A second opinion from the other direction: a hole really starts at
    // `lo`. Anything else and nothing is punched.
    if lo < end {
        let at = i64::try_from(lo).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let hole = unsafe { libc::lseek(file.as_raw_fd(), at, libc::SEEK_HOLE) };
        if hole != at {
            return Err(io::Error::other("SEEK_HOLE disagrees with SEEK_DATA"));
        }
    }
    Ok(lo)
}

fn on_apfs(file: &File) -> bool {
    // SAFETY: all zeros is a valid `statfs`, which the call fills.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } != 0 {
        return false;
    }
    // SAFETY: the kernel fills `f_fstypename` with a terminated name.
    let kind = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) };
    kind.to_bytes() == b"apfs"
}

/// Asks for `len` bytes at `offset` to be read into the cache ahead of
/// use, without waiting for them. The decoders of a batch read their units
/// at once, each a few KiB at a time, and the system's own read-ahead does
/// not follow that many places in one file: on a cold archive they waited
/// on the disk for each read. A hint only, so a failure is ignored.
pub fn read_ahead(file: &File, offset: u64, len: u64) {
    // `ra_count` is an int, so the range goes in pieces.
    const PIECE: u64 = 1 << 30;
    let end = offset.saturating_add(len);
    let mut at = offset;
    while at < end {
        let n = (end - at).min(PIECE);
        let (Ok(ra_offset), Ok(ra_count)) = (libc::off_t::try_from(at), libc::c_int::try_from(n))
        else {
            return;
        };
        let advice = libc::radvisory {
            ra_offset,
            ra_count,
        };
        // SAFETY: F_RDADVISE reads the struct and keeps no pointer to it.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &advice) } == -1 {
            return;
        }
        at += n;
    }
}

/// Drops the cached pages that hold `len` bytes at `offset`, so the next
/// read of them goes to the disk (see [`super::Uncached`]). macOS has
/// no `posix_fadvise`, and `F_NOCACHE` only stops new pages being kept: one
/// already cached still answers the read. `msync(MS_INVALIDATE)` on a
/// mapping of the range drops them, without root. `MS_SYNC` writes any page
/// that is dirty first, so nothing written to the file is lost. Refused,
/// with `Unsupported`, on a network share, whose server keeps a cache this
/// does not reach, and on a FUSE mount, whose own process may keep one.
pub fn drop_cached(file: &File, offset: u64, len: u64) -> io::Result<()> {
    match file_system_of(file)? {
        (kind, local) if kind.contains("fuse") || !local => {
            return Err(io::ErrorKind::Unsupported.into());
        }
        _ => {}
    }
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let start = offset / page * page;
    let (Ok(at), Ok(span)) = (
        libc::off_t::try_from(start),
        usize::try_from(offset.saturating_add(len) - start),
    ) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if len == 0 {
        return Ok(());
    }
    // SAFETY: a fresh read-only mapping nothing else sees, which is only
    // synced and then unmapped, never read through.
    unsafe {
        let map = libc::mmap(
            std::ptr::null_mut(),
            span,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            at,
        );
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let synced = libc::msync(map, span, libc::MS_SYNC | libc::MS_INVALIDATE);
        let e = io::Error::last_os_error();
        libc::munmap(map, span);
        if synced != 0 {
            return Err(e);
        }
    }
    Ok(())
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

/// The login keychain, where the saved password list is kept.
#[cfg(feature = "keychain")]
pub(crate) fn keychain() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    let store: std::sync::Arc<keyring_core::CredentialStore> =
        apple_native_keyring_store::keychain::Store::new()?;
    Ok(store)
}

/// A Mac app is never cut off from its keychain.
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
    use std::fs::File;
    use std::io::Write;

    #[test]
    fn private_pack_state_does_not_inherit_read_access() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read,file_inherit"])
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let ordinary = dir.path().join("ordinary");
        File::create(&ordinary).unwrap();
        assert!(super::has_acl(&ordinary).unwrap());
        let private = dir.path().join("private");
        crate::platform::create_private_file(&private).unwrap();
        assert!(!super::has_acl(&private).unwrap());
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let step = |_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        };
        (0..len).map(step).collect()
    }

    /// After one flush of the volume no file written just before looks
    /// shared, so [`super::held_elsewhere`] flushes none of them on its own.
    #[test]
    fn one_flush_is_enough_to_ask_about_many_files() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..200)
            .map(|i| {
                let path = dir.path().join(i.to_string());
                std::fs::write(&path, [i as u8; 3000]).unwrap();
                std::fs::File::open(path).unwrap()
            })
            .collect();
        if !super::flush_to_ask(dir.path()).unwrap() {
            assert_ne!(super::file_system(dir.path()).unwrap().0, "apfs");
            return;
        }
        for file in &files {
            let (shared, cloned) = super::shared_bytes(file).unwrap().unwrap();
            assert_eq!((shared, cloned), (0, false));
        }
    }

    /// A file whose data reaches the disk while it grows ends up with blocks
    /// past its end, and gives them back without losing a byte.
    #[test]
    fn a_slowly_written_file_keeps_nothing_past_its_end() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        if super::file_system(dir.path()).unwrap().0 != "apfs" {
            return;
        }
        let mib = noise(1 << 20);
        let slowly = |name: &str| {
            let path = dir.path().join(name);
            let mut file = std::fs::File::create(path).unwrap();
            for _ in 0..100 {
                file.write_all(&mib).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            file.write_all(&mib[..87]).unwrap();
            file
        };
        let past_end = |file: &std::fs::File| {
            let m = file.metadata().unwrap();
            m.blocks() * 512 - m.len().next_multiple_of(4096)
        };

        let left = slowly("left");
        left.sync_all().unwrap();
        // Up to the system, and only what the rest is for.
        eprintln!("left alone: {} bytes past the end", past_end(&left));

        let file = slowly("given back");
        assert!(super::give_back_ahead(&file).unwrap());
        assert_eq!(past_end(&file), 0, "before the flush");
        file.sync_all().unwrap();
        assert_eq!(past_end(&file), 0, "after the flush");
        let got = std::fs::read(dir.path().join("given back")).unwrap();
        assert_eq!(got.len(), 100 * mib.len() + 87);
        assert!(got.chunks(mib.len()).all(|c| *c == mib[..c.len()]));
    }

    /// The reason [`super::held_elsewhere`] exists: neither the answer of a
    /// punch nor the allocated size tells that a clone kept the blocks.
    #[test]
    fn a_clone_holds_what_a_punch_frees() {
        use super::super::Held;
        const LEN: u64 = 4 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(&noise(LEN as usize)).unwrap();
        if !super::on_apfs(&file) {
            return;
        }
        // Not flushed by the test: the answer must not take that for a clone.
        assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(0));
        // `fs::copy` clones on APFS.
        std::fs::copy(&path, dir.path().join("clone")).unwrap();
        assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(LEN));

        assert!(super::punch_hole(&file, 0, LEN / 2).unwrap());
        file.sync_all().unwrap();
        assert_eq!(super::allocated_bytes(&path).unwrap(), LEN / 2);
        assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(LEN / 2));

        std::fs::remove_file(dir.path().join("clone")).unwrap();
        assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(0));
    }

    /// `st_blocks` counts a resource fork, which is not the data's space and
    /// must not pass for shared.
    #[test]
    fn a_resource_fork_is_not_shared_space() {
        use super::super::Held;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, noise(1 << 20)).unwrap();
        std::fs::write(path.join("..namedfork/rsrc"), noise(1 << 20)).unwrap();
        let file = File::open(&path).unwrap();
        if super::on_apfs(&file) {
            assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Bytes(0));
        }
    }

    /// The private size leaves out the compressed data of a file APFS
    /// compresses, so all of it would pass for shared.
    #[test]
    fn a_compressed_file_is_not_taken_for_shared() {
        use super::super::Held;
        use std::os::macos::fs::MetadataExt;
        let file = File::open("/bin/ls").unwrap();
        if file.metadata().unwrap().st_flags() & libc::UF_COMPRESSED != 0 {
            assert_eq!(super::held_elsewhere(&file).unwrap(), Held::Unknown);
        }
    }

    /// One flush for a batch is only relied on where it is documented.
    /// FAT, exFAT, a network share and a FUSE volume keep one per file.
    #[test]
    fn only_apfs_and_hfs_flush_a_batch_together() {
        for kind in ["apfs", "hfs"] {
            assert!(super::flushes_together(kind.as_bytes()), "{kind}");
        }
        for kind in ["msdos", "exfat", "smbfs", "nfs", "macfuse", "udf", ""] {
            assert!(!super::flushes_together(kind.as_bytes()), "{kind}");
        }
    }

    #[test]
    fn a_batch_is_staged_and_flushed() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let mut file = File::create(out.join("file")).unwrap();
        file.write_all(b"data").unwrap();
        let (kind, _) = super::file_system(out).unwrap();
        assert_eq!(
            super::staged_with(&file, out).unwrap(),
            super::flushes_together(kind.as_bytes()),
            "{kind}"
        );
        super::stage_file(&file, out).unwrap();
        super::stage_dir(out, out).unwrap();
        super::sync_batch(out).unwrap();
    }

    /// A flush of the output folder says nothing about a file on another
    /// volume, which a mount point below it can lead to, so such a file is
    /// never left to it. A second APFS volume with a device of its own is
    /// not cheap to get in a unit test: the system volume shares its device
    /// number with the data volume, and mounting a disk image is too heavy
    /// here. So the device check is tested through [`super::covered`], and
    /// a real file only for a file system outside the list, devfs.
    #[test]
    fn a_file_on_another_volume_is_not_left_to_the_batch_flush() {
        assert!(super::covered(b"apfs", 7, 7));
        assert!(!super::covered(b"apfs", 7, 8));
        assert!(!super::covered(b"hfs", 8, 7));
        assert!(!super::covered(b"msdos", 7, 7));

        let dir = tempfile::tempdir().unwrap();
        let elsewhere = File::open("/dev/null").unwrap();
        assert!(!super::staged_with(&elsewhere, dir.path()).unwrap());
    }
}
