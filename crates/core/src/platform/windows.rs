use std::fs::{self, File};
use std::io;
use std::path::{Component, Path};

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_DELETE: u32 = 0x4;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;

/// `%LOCALAPPDATA%\HatchZip`.
pub fn state_dir() -> Option<std::path::PathBuf> {
    Some(super::absolute_env("LOCALAPPDATA")?.join("HatchZip"))
}

/// Whether a read failed because another handle holds a lock on the bytes.
/// Locks on Windows are mandatory, even between two handles of one process.
pub fn is_locked(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
}

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_VIRUS_INFECTED: i32 = 225;
const ERROR_VIRUS_DELETED: i32 = 226;
const ERROR_DELETE_PENDING: i32 = 303;
const STATUS_DELETE_PENDING: i32 = 0xC000_0056_u32 as i32;

#[link(name = "ntdll")]
unsafe extern "system" {
    /// The status behind the calling thread's last failed system call,
    /// before it was folded into a Win32 error code.
    fn RtlGetLastNtStatus() -> i32;
}

/// Whether an open or a read failed because another program has the file
/// open without sharing it, or holds a lock on its bytes.
pub(crate) fn is_held(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

/// `CreateFileW` reports a file that is deleted but still open somewhere as
/// access denied, the same as a file the user may not read. The status
/// underneath tells them apart, and `ERROR_DELETE_PENDING` is the code
/// Windows has for it. Called right after the open failed, on its thread.
fn noting_delete(e: io::Error) -> io::Error {
    // SAFETY: takes nothing and returns a value kept for this thread.
    if e.raw_os_error() == Some(ERROR_ACCESS_DENIED)
        && unsafe { RtlGetLastNtStatus() } == STATUS_DELETE_PENDING
    {
        return io::Error::from_raw_os_error(ERROR_DELETE_PENDING);
    }
    e
}

/// Opens a file a run wrote, to read it back before its archive bytes are
/// freed. A scanner, an indexer or a sync client that opened the new file
/// without sharing it makes the open fail for a moment, so it is tried
/// again for about 2 s before the failure is returned.
pub fn read_back_open(path: &Path) -> io::Result<File> {
    super::retry_held(is_held, std::thread::sleep, || {
        open_read_no_follow(path).map_err(noting_delete)
    })
}

/// Opens a finished file by its name to flush it, tried again the same way
/// while another program has it open without sharing: a scanner or an
/// indexer often opens a file the moment it is renamed.
pub fn flush_open(path: &Path) -> io::Result<File> {
    super::retry_held(is_held, std::thread::sleep, || {
        open_existing_no_follow(path).map_err(noting_delete)
    })
}

/// One read of a file opened by [`read_back_open`], tried again the same
/// way while another program holds a lock on the bytes. A read that failed
/// has not moved the position.
pub fn read_back_read(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    use std::io::Read;
    super::retry_held(is_held, std::thread::sleep, || file.read(buf))
}

/// Why a file a run wrote could not be opened or read again, from the error
/// [`read_back_open`] or [`read_back_read`] returned.
pub fn unread_cause(e: &io::Error) -> super::Unread {
    match e.raw_os_error() {
        Some(ERROR_VIRUS_INFECTED | ERROR_VIRUS_DELETED) => super::Unread::Blocked,
        Some(ERROR_DELETE_PENDING) => super::Unread::Removed,
        _ if e.kind() == io::ErrorKind::NotFound => super::Unread::Removed,
        _ if is_held(e) => super::Unread::Held,
        _ => super::Unread::Other,
    }
}

/// [`apply_mode`] sets nothing here, so no archive mode keeps a file's
/// owner from reading it.
pub fn mode_hides(_mode: Option<u32>) -> bool {
    false
}

/// No archive mode is applied here, so there is none to take back.
pub fn unlock_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// No archive mode is applied here: nothing changes, nothing to put back.
pub fn unlock_file_no_follow(_path: &Path) -> io::Result<Option<u32>> {
    Ok(None)
}

pub fn set_mode_no_follow(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// A link is a small text file holding its target here ([`create_symlink`]),
/// so the target is as long as the stream allows.
pub const MAX_LINK_TARGET: usize = 64 * 1024;

/// Opens the archive for writing so that nobody else can write to it. A
/// byte-range lock would be mandatory here and block our own readers, so the
/// share mode does the job instead: other handles may read, never write.
pub fn open_exclusive(path: &Path) -> io::Result<super::Exclusive> {
    use std::os::windows::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
        .map(super::Exclusive::from)
        .map_err(|e| match e.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) => io::ErrorKind::WouldBlock.into(),
            _ => e,
        })
}

/// An archive the caller already opened. Its share mode was set when it was
/// opened and can't be changed now; a handle with write access keeps
/// [`open_exclusive`] in another run out, since that one shares no writing.
/// Against another run handed the file open, this locks one byte at the
/// very end of the offsets a file can have. Byte-range locks are mandatory
/// here, but no read, write or truncation ever reaches that byte, so the
/// lock stops only a second lock, never our own readers.
pub fn hold_exclusive(file: File) -> io::Result<super::Exclusive> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };

    let mut at = top_byte();
    // SAFETY: the handle is open for as long as `file` is, and the call
    // waits for nothing, so `at` outlives it.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut at,
        )
    };
    if locked == 0 {
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(ERROR_LOCK_VIOLATION) => io::ErrorKind::WouldBlock.into(),
            _ => e,
        });
    }
    // The caller's handle keeps the open file, and with it the lock, alive.
    Ok(super::Exclusive::from(file).released_by(unlock_top_byte))
}

/// Whether `file` was opened for reading and writing, asked of the handle's
/// own access rights without writing anything. A handle opened for
/// appending is refused, as `fcntl` refuses one on Unix: it can write only
/// at the end, and must not pass for one that only reads.
pub fn opened_for_writing(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    // FILE_ACCESS_INFORMATION, which only the native call returns.
    const FILE_ACCESS_INFORMATION: i32 = 8;
    const FILE_READ_DATA: u32 = 0x1;
    const FILE_WRITE_DATA: u32 = 0x2;
    const FILE_APPEND_DATA: u32 = 0x4;
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationFile(
            handle: HANDLE,
            status: *mut IO_STATUS_BLOCK,
            info: *mut std::ffi::c_void,
            len: u32,
            class: i32,
        ) -> i32;
    }
    let mut status = IO_STATUS_BLOCK::default();
    let mut access: u32 = 0;
    // SAFETY: the handle is open for as long as `file` is, and `access` is
    // the four bytes this information class writes.
    let result = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle(),
            &mut status,
            (&raw mut access).cast(),
            4,
            FILE_ACCESS_INFORMATION,
        )
    };
    if result < 0 {
        return Err(io::Error::other(format!(
            "could not read the handle's access rights (status {result:#x})"
        )));
    }
    if access & FILE_APPEND_DATA != 0 && access & FILE_WRITE_DATA == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it was opened for appending; open it for reading and writing",
        ));
    }
    Ok(access & (FILE_READ_DATA | FILE_WRITE_DATA) == FILE_READ_DATA | FILE_WRITE_DATA)
}

/// Where [`hold_exclusive`] locks: the last byte a file could have.
fn top_byte() -> windows_sys::Win32::System::IO::OVERLAPPED {
    // SAFETY: an all-zero OVERLAPPED is valid; the offset is set below.
    let mut at: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    at.Anonymous.Anonymous.Offset = u32::MAX - 1;
    at.Anonymous.Anonymous.OffsetHigh = u32::MAX;
    at
}

fn unlock_top_byte(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    let mut at = top_byte();
    // SAFETY: as for the lock. A failure leaves it to closing the file.
    unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut at) };
}

/// Whether the open `file` is on the volume that holds `path`.
pub fn file_on_filesystem_of(file: &File, path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, VOLUME_NAME_DOS, VOLUME_NAME_GUID,
    };

    let volume = |f: &File| {
        let path =
            final_path_with(f, VOLUME_NAME_GUID).or_else(|| final_path_with(f, VOLUME_NAME_DOS))?;
        volume_prefix(&path)
    };
    let other = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path);
    other.is_ok_and(|other| volume(file).is_some_and(|v| Some(v) == volume(&other)))
}

/// Creates `path` for reading and writing, failing if anything is already
/// there. With `FILE_FLAG_OPEN_REPARSE_POINT` a symbolic link or junction at
/// `path` counts as something there, never as the way to its target.
pub fn create_new_no_follow(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Opens an existing regular file for reading and writing, failing if
/// `path` is a link, a junction or anything but a file.
pub fn open_existing_no_follow(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // Opened this way, a link is the link itself, which is not a file.
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    Ok(file)
}

/// Opens an existing regular file for reading only, failing if `path` is a
/// link, a junction or anything but a file, so a link swapped in after the
/// folder was listed is never read through.
pub fn open_read_no_follow(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    Ok(file)
}

/// Opens a file pack is about to read and then remove, so that nobody can
/// write to it, rename it or delete it while this handle is open: other
/// handles may only read. A file another program has open for writing fails
/// with a sharing violation, and pack leaves it where it is.
pub fn open_source(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    Ok(file)
}

/// `listed`: reading a file does not change its identity here. See Android's.
pub fn settled_identity(_file: &File, listed: super::Identity) -> super::Identity {
    listed
}

/// The identity of an open file: its size and last write time, the time
/// NTFS last changed anything about it, and its file ID on its volume.
pub fn file_identity(file: &File) -> io::Result<super::Identity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };

    let handle = file.as_raw_handle();
    // SAFETY: all zeros is a valid value of both structures, and each call
    // fills the one it is given, whose size is passed along.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let written = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
        | u64::from(info.ftLastWriteTime.dwLowDateTime);
    Ok(super::Identity {
        size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        mtime: (written as i64, 0),
        // FAT keeps no change time and reports zero, every time.
        ctime: (basic.ChangeTime, 0),
        file: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        volume: info.dwVolumeSerialNumber.into(),
    })
}

/// The identity of whatever is at `path`, a link itself and never what it
/// points to. Only attributes are asked for, which no share mode refuses.
pub fn path_identity(path: &Path) -> io::Result<super::Identity> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    file_identity(&file)
}

/// [`path_identity`]; the metadata Rust reads holds no file ID here.
pub fn meta_identity(path: &Path, _meta: &fs::Metadata) -> io::Result<super::Identity> {
    path_identity(path)
}

/// How many names a regular file has. Only attributes are asked for, as in
/// [`path_identity`], so a file another program holds open without sharing
/// it is counted like any other.
pub fn names(path: &Path, _meta: &fs::Metadata) -> io::Result<u64> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // SAFETY: all zeros is a valid value, and the call fills it.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks.into())
}

/// Whether a failed hard link may fall back to a copy. Every error but an
/// existing name always has here: FAT and exFAT drives fail in more than
/// one way.
pub fn no_hard_links(_e: &io::Error) -> bool {
    true
}

/// Makes `out/link` a hard link to `out/target`. The engine has already
/// refused a link on either path; Windows has no call that links through
/// folder handles.
pub fn hard_link_beneath(out: &Path, target: &Path, link: &Path) -> io::Result<()> {
    fs::hard_link(out.join(target), out.join(link))
}

/// Removes the file or link `name` (components joined by `/`) below `root`
/// if it is still what `compared` describes. The handle whose identity is
/// checked is the one the removal goes through, so nothing put at the path
/// in between is removed in its place, and a file another program holds
/// open without sharing its deletion fails here and stays.
pub fn remove_same(root: &Path, name: &str, compared: &super::Identity) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_WRITE, FileDispositionInfo,
        FileDispositionInfoEx, SetFileInformationByHandle,
    };
    // FILE_DISPOSITION_FLAG_DELETE, _POSIX_SEMANTICS and
    // _IGNORE_READONLY_ATTRIBUTE: what `fs::remove_file` asks for, so a
    // read-only file goes as it does there.
    const DELETE_AS_REMOVE_FILE: u32 = 0x1 | 0x2 | 0x10;

    let path = root.join(name.split('/').collect::<std::path::PathBuf>());
    let file = fs::OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    if file_identity(&file)? != *compared {
        return Ok(false);
    }
    let handle = file.as_raw_handle();
    let ex = FILE_DISPOSITION_INFO_EX {
        Flags: DELETE_AS_REMOVE_FILE,
    };
    // SAFETY: `ex` is a local of the size passed, and the handle is open.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            (&raw const ex).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    // A system or file system from before the extended call.
    if !matches!(
        e.raw_os_error(),
        Some(
            ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | 87 /* ERROR_INVALID_PARAMETER */
        )
    ) {
        return Err(e);
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: as above.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

/// Windows files have owners, but extraction gives every file to whoever
/// runs it on every system, and nothing here tells them apart cheaply.
pub fn foreign_owner(_meta: &fs::Metadata) -> bool {
    false
}

/// Access here is decided by access control lists, which a file in a
/// user's own folders already limits to that user, so nothing is refused.
pub fn others_can_read(_meta: &fs::Metadata) -> bool {
    false
}

/// Extraction writes a link back as a small text file here (see
/// [`create_symlink`]), so a link packed and removed would not come back.
pub const LINKS_COME_BACK: bool = false;

/// A link is written as a small text file here, so an archive with links
/// extracts.
pub const SYMLINKS: bool = true;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;

/// An alternate data stream of the item at `path`, by name, if it has any:
/// the one the system lists ahead of the others. Every file's own data is
/// the stream `::$DATA`.
fn alternate_stream(path: &Path) -> io::Result<Option<String>> {
    use windows_sys::Win32::Foundation::{
        ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
        WIN32_FIND_STREAM_DATA,
    };

    let name = verbatim_wide(path)?;
    // SAFETY: all zeros is a valid `WIN32_FIND_STREAM_DATA`.
    let mut data: WIN32_FIND_STREAM_DATA = unsafe { std::mem::zeroed() };
    // SAFETY: `name` is NUL-terminated and `data` is a local the call fills.
    let find = unsafe {
        FindFirstStreamW(
            name.as_ptr(),
            FindStreamInfoStandard,
            (&raw mut data).cast(),
            0,
        )
    };
    if find == INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        return match e.raw_os_error().map(|c| c as u32) {
            // No stream at all, as for a folder, or a file system without
            // streams, such as FAT.
            Some(ERROR_HANDLE_EOF | ERROR_INVALID_PARAMETER)
            | Some(1 /* ERROR_INVALID_FUNCTION */ | 50 /* ERROR_NOT_SUPPORTED */) => Ok(None),
            _ => Err(e),
        };
    }
    let mut found = None;
    let mut failed = None;
    loop {
        let len = data
            .cStreamName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cStreamName.len());
        let stream = String::from_utf16_lossy(&data.cStreamName[..len]);
        if stream != "::$DATA" {
            found = Some(stream);
            break;
        }
        // SAFETY: `find` is open and `data` is a local the call fills.
        if unsafe { FindNextStreamW(find, (&raw mut data).cast()) } == 0 {
            // Only the end of the list says there is nothing more to see.
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_HANDLE_EOF as i32) {
                failed = Some(e);
            }
            break;
        }
    }
    // SAFETY: `find` came from `FindFirstStreamW` and is closed once.
    unsafe { FindClose(find) };
    failed.map_or(Ok(found), Err)
}

/// Whether the item at `path` has permissions of its own, besides the ones
/// it inherits from the folders above it. A file extracted again inherits
/// from the folder it lands in, so only those would be lost.
fn own_permissions(path: &Path) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{ACL, DACL_SECURITY_INFORMATION};

    let name = verbatim_wide(path)?;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated; the two pointers are locals the call
    // fills, and the descriptor it allocates is freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // The list is inside the descriptor, which stays allocated until every
    // way out of `own_entry` has been taken.
    let own = own_entry(std::ptr::NonNull::new(dacl));
    // SAFETY: allocated by `GetNamedSecurityInfoW`, freed once, and nothing
    // that points into it is used after this.
    unsafe { LocalFree(descriptor) };
    own
}

/// Whether the access control list at `dacl` has an entry that is not
/// inherited. An item can have no list at all, which gives everyone access
/// and holds no entry: the system then hands back a null pointer, which is
/// `None` here.
///
/// The list comes from the system, but nothing is read from it on trust:
/// the system is asked whether it is a well-formed list, and each entry's
/// header must lie inside the list's own length, at an address a header can
/// be at, before it is looked at. The caller keeps the memory alive.
fn own_entry(
    dacl: Option<std::ptr::NonNull<windows_sys::Win32::Security::ACL>>,
) -> io::Result<bool> {
    use std::ptr::NonNull;
    use windows_sys::Win32::Security::{ACE_HEADER, GetAce, IsValidAcl};

    const INHERITED_ACE: u8 = 0x10;
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "a malformed permission list");
    let Some(dacl) = dacl else {
        return Ok(false);
    };
    // SAFETY: `dacl` is not null and is the list a successful
    // `GetNamedSecurityInfoW` returned, whose descriptor the caller has not
    // freed. The call only reads it.
    if unsafe { IsValidAcl(dacl.as_ptr()) } == 0 {
        return Err(malformed());
    }
    // SAFETY: as above, and the system has just vouched for its header.
    let (count, len) = {
        let list = unsafe { dacl.as_ref() };
        (u32::from(list.AceCount), usize::from(list.AclSize))
    };
    let start = dacl.as_ptr() as usize;
    let end = start.checked_add(len).ok_or_else(malformed)?;
    for i in 0..count {
        let mut ace = std::ptr::null_mut();
        // SAFETY: `i` is below the count the valid list gives, and `ace` is
        // a local the call fills.
        if unsafe { GetAce(dacl.as_ptr(), i, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let header = NonNull::new(ace.cast::<ACE_HEADER>()).ok_or_else(malformed)?;
        let at = header.as_ptr() as usize;
        let inside = at >= start
            && at
                .checked_add(size_of::<ACE_HEADER>())
                .is_some_and(|after| after <= end);
        if !inside || !at.is_multiple_of(align_of::<ACE_HEADER>()) {
            return Err(malformed());
        }
        // SAFETY: not null, aligned, and wholly inside the list, which is
        // alive and which nothing writes to.
        if unsafe { header.as_ref() }.AceFlags & INHERITED_ACE == 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the item at `path` carries that a ZIP made by pack does not bring
/// back on Windows: the read-only, hidden, system and encrypted attributes,
/// alternate data streams (the mark of a downloaded file is one), and
/// permissions of its own. `meta` is the item's own, not followed.
pub fn lost_metadata(path: &Path, meta: &fs::Metadata) -> io::Result<Vec<super::Lost>> {
    use std::os::windows::fs::MetadataExt;

    let mut lost = Vec::new();
    let attrs = meta.file_attributes();
    let named: Vec<&str> = [
        (FILE_ATTRIBUTE_READONLY, "read-only"),
        (FILE_ATTRIBUTE_HIDDEN, "hidden"),
        (FILE_ATTRIBUTE_SYSTEM, "system"),
        (FILE_ATTRIBUTE_ENCRYPTED, "encrypted"),
    ]
    .into_iter()
    .filter(|(bit, _)| attrs & bit != 0)
    .map(|(_, name)| name)
    .collect();
    if !named.is_empty() {
        lost.push(super::Lost {
            kind: "the read-only, hidden, system or encrypted attribute",
            detail: format!("the {} attribute", named.join(", ")),
        });
    }
    if !meta.file_type().is_symlink() {
        if let Some(stream) = alternate_stream(path)? {
            // What a browser leaves on a file it downloaded.
            let kind = match stream.as_str() {
                ":Zone.Identifier:$DATA" => {
                    "the mark of a downloaded file (an alternate data stream)"
                }
                _ => "an alternate data stream",
            };
            lost.push(super::Lost {
                kind,
                detail: format!("an alternate data stream ({stream})"),
            });
        }
        if own_permissions(path)? {
            lost.push(super::Lost::of("permissions of its own"));
        }
    }
    Ok(lost)
}

/// Whether the file system `file` is on keeps a file's ID for as long as
/// the file lives: NTFS and ReFS do. FAT and exFAT have none, and the ID
/// they report can change when a file is moved or the volume remounted.
/// `None` for any other, which may be either.
pub fn keeps_file_numbers(file: &File) -> io::Result<Option<bool>> {
    Ok(match file_system_name_of(file)?.as_str() {
        "NTFS" | "ReFS" => Some(true),
        "FAT" | "FAT32" | "exFAT" => Some(false),
        _ => None,
    })
}

/// The name of the file system `dir` is on, such as `NTFS` or `FAT32`.
fn file_system_name(dir: &Path) -> Option<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };

    let f = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .ok()?;
    file_system_name_of(&f).ok()
}

/// The name of the file system `file` is on.
fn file_system_name_of(file: &File) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;

    let mut name = [0u16; 64];
    // SAFETY: only the name buffer is asked for, with its length.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Ok(String::from_utf16_lossy(&name[..len]))
}

/// Whether the journal save on `dir`'s volume also orders an earlier rename
/// there: NTFS and ReFS keep a log that the journal's flush writes through.
/// FAT, exFAT and network file systems keep none, so each rename there needs
/// its own flush.
pub fn journal_save_orders_renames(dir: &Path) -> bool {
    unreliable_filesystem(dir).is_none()
}

/// Why pack does not remove files from the file system `dir` is on. A
/// network share, mapped to a drive letter or not, is one whose flush it
/// cannot rely on. And only NTFS and ReFS are taken: nothing here can flush
/// a folder, so a journal's rename is only as durable as the file system
/// makes it, and those two log a rename before any removal that follows
/// it. FAT and exFAT keep no log, so a power cut can keep the removals and
/// lose the journal that covers them; they also keep a file's time to two
/// seconds and no time of change. Windows has no common mark for a
/// user-space file system, so one that calls itself anything else is
/// refused with the rest.
pub fn unreliable_filesystem(dir: &Path) -> Option<&'static str> {
    use std::path::Prefix;
    let Ok(real) = fs::canonicalize(dir) else {
        return Some(super::UNKNOWN_FS);
    };
    if let Some(Component::Prefix(p)) = real.components().next()
        && matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    {
        return Some(super::NETWORK);
    }
    match file_system_name(dir) {
        Some(name) if name.eq_ignore_ascii_case("NTFS") || name.eq_ignore_ascii_case("ReFS") => {
            None
        }
        Some(name) if name.to_ascii_uppercase().starts_with("FAT") => Some(super::FAT),
        Some(name) if name.eq_ignore_ascii_case("exFAT") => Some(super::EXFAT),
        _ => Some(
            "a file system other than NTFS and ReFS, the two on which HatchZip knows a \
             journal's rename to be kept ahead of the removals that follow it",
        ),
    }
}

/// The largest file `dir`'s file system holds, when that is less than any
/// archive may need: 4 GiB less one byte on FAT.
pub fn max_file_size(dir: &Path) -> Option<u64> {
    let name = file_system_name(dir)?;
    (name.eq_ignore_ascii_case("FAT") || name.eq_ignore_ascii_case("FAT32"))
        .then_some(u32::MAX as u64)
}

/// The folder of a cloud sync client that `path` is inside, if one can be
/// told: OneDrive names its folders in the environment. Removing a file
/// there can remove it from the cloud and every other device.
///
/// Besides those names, the folder and every folder above it are looked at
/// for the attributes cloud files carry, the ones [`special_file`] refuses
/// a file for and the two that say "always keep on this device" and "free
/// up space". A synced folder that has none of them, of a client that sets
/// no such variable, is not recognised: Windows does not show a program
/// that asks the usual way which folders a client keeps in sync.
pub fn sync_root(path: &Path) -> Option<String> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_PINNED: u32 = 0x8_0000;
    const FILE_ATTRIBUTE_UNPINNED: u32 = 0x10_0000;
    const CLOUD: u32 = FILE_ATTRIBUTE_PINNED
        | FILE_ATTRIBUTE_UNPINNED
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    let folded = lower(path);
    let named = ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(std::path::PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| fs::canonicalize(&root).unwrap_or(root))
        .find(|root| Path::new(&folded).starts_with(lower(root)))
        .map(|root| root.display().to_string());
    named.or_else(|| {
        path.ancestors()
            .find(|dir| fs::symlink_metadata(dir).is_ok_and(|m| m.file_attributes() & CLOUD != 0))
            .map(|root| root.display().to_string())
    })
}

/// Opens an existing folder to set its time, failing if `path` is a link, a
/// junction or anything but a folder. Windows needs backup semantics to open
/// a folder at all.
pub fn open_folder_no_follow(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_WRITE_ATTRIBUTES,
    };
    let dir = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // Opened this way, a link is the link itself, which is not a folder.
    if !dir.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a folder",
        ));
    }
    Ok(dir)
}

/// Windows has no folder mode to lock the owner out of a folder.
pub fn unlock_folder(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Windows refuses what [`name_problem`] refuses; it renames nothing.
pub fn safe_name(_name: &str, _n: u32) -> Option<String> {
    None
}

/// Why Windows can't create a file or folder with this name, if it can't.
/// Checked for every entry before the archive is touched, so a name made on
/// another system fails up front instead of halfway through a run.
pub fn name_problem(name: &str) -> Option<&'static str> {
    super::windows_name_problem(name)
}

/// Paths go through the `\\?\` form, which allows about 32,767 UTF-16 units.
/// Kept below that, with room for the prefix and `.hatchzip-part`.
pub const MAX_PATH_LEN: usize = 32_000;

/// How long one name is, in the UTF-16 units Windows and [`name_problem`]
/// count, up to 255.
pub fn name_len(name: &std::ffi::OsStr) -> usize {
    use std::os::windows::ffi::OsStrExt;
    name.encode_wide().count()
}

/// How long `path` is, in UTF-16 units.
pub fn path_len(path: &Path) -> usize {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().count()
}

/// A path as Explorer shows it, for messages. Canonical paths here come back
/// verbatim, `\\?\C:\...` or `\\?\UNC\server\share\...`, which nobody types
/// and other programs refuse; the prefix only tells Windows not to parse the
/// rest, so the plain form names the same file.
pub fn shown_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => text,
    }
}

/// `FlushFileBuffers` per file is the only durable flush Windows offers.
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
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    // SAFETY: all zeros is a valid value, and the call fills the structure,
    // whose size it is told.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.ullTotalPhys)
    }
}

/// A batch's finished files are flushed together at its commit, on many
/// threads, instead of one at a time as each is finished. Formats decoded
/// on one thread (a compressed tar, a solid 7z block, RAR) otherwise wait
/// for every `FlushFileBuffers` in turn: 30,000 files of 1 to 4 KB from a
/// `.tar.gz` took 101 seconds that way and 43 flushed together, on an NVMe
/// SSD. The flush reopens each file by its final name, which also flushes
/// that name.
pub const DEFER_FILE_SYNC: bool = true;

/// How many threads write the large files of a unit decoded on one, for
/// output to `out`, unless the run says; see `crate::writers`. None: no
/// measured gain here.
pub fn parallel_writers(_out: &Path) -> Option<usize> {
    None
}

/// Not needed here: each file and folder is flushed on its own, whatever
/// file system it is on.
pub fn mounts_below(_out: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    Ok(Vec::new())
}

/// Never: [`sync_batch`] has nothing to drain here.
pub fn full_flush_covers(_dir: &Path, _out: &Path) -> bool {
    false
}

/// Nothing to do: every file is flushed, by [`super::flush_files`] or as
/// it is finished, and [`rename_flushed`] flushes the new name of every
/// other rename.
pub fn sync_batch(_output: &Path) -> io::Result<()> {
    Ok(())
}

/// A folder cannot be flushed dependably on Windows. A rename flushes the
/// renamed entry itself, except on an NTFS or ReFS volume with the journal,
/// where the journal save orders it; the folder is only the fallback for an
/// entry that cannot be opened for writing.
pub fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Flushes a file a batch has finished writing: `FlushFileBuffers`, after
/// which it is durable. With [`DEFER_FILE_SYNC`] the engine flushes files
/// at the commit instead and does not call this.
pub fn stage_file(file: &File, _out: &Path) -> io::Result<()> {
    file.sync_all()
}

/// Nothing to do for a folder that holds new names of a batch; see
/// [`sync_dir`].
pub fn stage_dir(dir: &Path, _out: &Path) -> io::Result<()> {
    sync_dir(dir)
}

/// Flushes the entry `path` names, which commits a rename's new name to the
/// volume: `FlushFileBuffers` makes the metadata transaction behind it
/// reach the disk. A read handle is not enough, so the entry is opened for
/// writing; a read-only entry, or one another program holds without write
/// sharing, falls back to flushing its folder.
pub fn flush_renamed(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let entry = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    match entry {
        Ok(file) => file.sync_all(),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied || is_held(&e) => {
            let dir = path.parent().unwrap_or(Path::new("."));
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(dir)?
                .sync_all()
        }
        Err(e) => Err(e),
    }
}

/// Truncates through `SetEndOfFile`, which makes NTFS free the clusters at
/// once. Rust's `File::set_len` goes through `SetFileInformationByHandle`
/// instead, and the freed space stays invisible to free-space queries until
/// that handle closes.
pub fn set_len_now(file: &File, len: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_BEGIN, SetEndOfFile, SetFilePointerEx};

    let mut f = file;
    let at = f.stream_position()?;
    let h = f.as_raw_handle() as HANDLE;
    if unsafe { SetFilePointerEx(h, len as i64, std::ptr::null_mut(), FILE_BEGIN) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { SetEndOfFile(h) } == 0 {
        let e = io::Error::last_os_error();
        let _ = f.seek(SeekFrom::Start(at));
        return Err(e);
    }
    f.seek(SeekFrom::Start(at))?;
    Ok(())
}

/// Reads at `offset`. `seek_read` also moves the handle's position, which
/// is why the archive's handle is taken alone for [`set_len_now`].
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

/// Asks for `len` bytes at `offset` to be read into the cache ahead of
/// use. Not done here: it was only measured on macOS (see `macos.rs`).
pub fn read_ahead(_file: &File, _offset: u64, _len: u64) {}

/// How much one unbuffered read of [`Uncached`] takes in, at least.
const UNCACHED_CHUNK: usize = 1 << 20;

/// One pass of reads of one file from the disk, past the system's cache. A
/// decoding that fails is done a second time before HatchZip calls the
/// entry damaged, and a second read answered from the cache would return
/// whatever wrong bytes a bad read left there.
///
/// Windows has no call that drops one file's cached pages. Opening it with
/// `FILE_FLAG_NO_BUFFERING` purges them only when no other handle reads it
/// through the cache, and the run's own handle on the archive always does.
/// So the reads are made on a second handle that bypasses the cache, made
/// with `ReOpenFile` from the one held, which works for an archive with no
/// path and keeps its sharing. It is made once for the pass, and closed with
/// it. Such reads must start and end on a sector boundary and land in a
/// buffer aligned to one; 4096 bytes is a multiple of every sector size
/// Windows supports on a fixed disk, so each read covers whole 4096-byte
/// blocks, into a buffer of its own. An unbuffered read gets no readahead
/// from the system, so each one takes in at least [`UNCACHED_CHUNK`], and
/// later reads inside it are answered from that buffer, which was read from
/// the disk in this pass. Make a new one for each pass and each file.
#[derive(Default)]
pub struct Uncached {
    /// Whether the file is on a disk of this computer, asked once.
    local: Option<bool>,
    direct: Option<File>,
    /// What the last unbuffered read took in, and the offset it starts at.
    chunk: Chunk,
}

#[derive(Default)]
struct Chunk {
    bounce: Vec<u8>,
    /// Where the aligned part of `bounce` starts.
    aligned: usize,
    at: u64,
    len: usize,
    /// Whether the read stopped at the end of the file, short of what it
    /// asked for, so nothing lies past `len`.
    eof: bool,
}

impl Uncached {
    /// Reads at `offset` and says whether the read went to the disk.
    ///
    /// The read is made through the cache instead, and returns `false`, for
    /// a file not on a disk of this computer ([`on_local_disk`]): a network
    /// share, whose server keeps a cache of its own that no flag here
    /// reaches, `\\wsl$` or a virtual machine's shared folder. Also where the
    /// file system refuses unbuffered reads. The engine then takes nothing
    /// that read for proof of damage. Any other error, a bad sector among
    /// them, is returned as `read_at` would return it.
    pub fn read_at(
        &mut self,
        file: &File,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<(usize, bool)> {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        };
        if !*self.local.get_or_insert_with(|| on_local_disk(file)) {
            return Ok((read_at(file, buf, offset)?, false));
        }
        match self.unbuffered_read_at(file, buf, offset) {
            Ok(n) => Ok((n, true)),
            Err(e)
                if matches!(
                    e.raw_os_error().map(|c| c as u32),
                    Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
                ) =>
            {
                Ok((read_at(file, buf, offset)?, false))
            }
            Err(e) => Err(e),
        }
    }

    fn unbuffered_read_at(
        &mut self,
        file: &File,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        const ALIGN: usize = 4096;
        if buf.is_empty() {
            return Ok(0);
        }
        let c = &self.chunk;
        // Only a read the chunk holds all of is answered from it, or the
        // part up to the end of the file. A short read anywhere else would
        // look like a volume that ended early to a caller comparing it with
        // a read through the cache, as `Storage::cache_agrees` does.
        let end = offset.saturating_add(buf.len() as u64);
        let inside =
            offset >= c.at && offset - c.at < c.len as u64 && (c.eof || end <= c.at + c.len as u64);
        if !inside {
            if self.direct.is_none() {
                self.direct = Some(reopen_unbuffered(file)?);
            }
            let Some(direct) = &self.direct else {
                unreachable!("made above")
            };
            let skip = (offset % ALIGN as u64) as usize;
            let len = (skip + buf.len())
                .max(UNCACHED_CHUNK)
                .next_multiple_of(ALIGN);
            let c = &mut self.chunk;
            if c.bounce.len() < len + ALIGN {
                c.bounce = vec![0u8; len + ALIGN];
                c.aligned = c.bounce.as_ptr().align_offset(ALIGN);
            }
            c.at = offset - skip as u64;
            c.len = 0;
            // At the end of the file the read stops there, wherever that is.
            c.eof = false;
            c.len = direct.seek_read(&mut c.bounce[c.aligned..c.aligned + len], c.at)?;
            c.eof = c.len < len;
            if c.len <= skip {
                return Ok(0);
            }
        }
        let c = &self.chunk;
        let from = (offset - c.at) as usize;
        let n = c.len.saturating_sub(from).min(buf.len());
        buf[..n].copy_from_slice(&c.bounce[c.aligned + from..][..n]);
        Ok(n)
    }
}

/// Whether `file` is on a disk of this computer, fixed or removable, where
/// an unbuffered read goes to the drive. Fails closed: anything that cannot
/// be shown to be one counts as not. A network share, `\\wsl$` or a virtual
/// machine's shared folder has no volume GUID, and a redirector that does not
/// answer for its protocol is still caught by that; a file that reports a
/// remote protocol is not one either way.
fn on_local_disk(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_REMOTE_PROTOCOL_INFO, FileRemoteProtocolInfo, GetDriveTypeW,
        GetFileInformationByHandleEx, VOLUME_NAME_GUID,
    };
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: all zeros is a valid value of the structure, which the call
    // fills, and its size is passed along.
    let mut info: FILE_REMOTE_PROTOCOL_INFO = unsafe { std::mem::zeroed() };
    let remote = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileRemoteProtocolInfo,
            (&raw mut info).cast(),
            size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32,
        ) != 0
    };
    if remote {
        return false;
    }
    // `\\?\Volume{GUID}\path`: the root is the part before the path.
    let Some(path) = final_path_with(file, VOLUME_NAME_GUID) else {
        return false;
    };
    let Some(volume) = path
        .strip_prefix(r"\\?\")
        .and_then(|p| p.split('\\').next())
    else {
        return false;
    };
    if !volume.starts_with("Volume{") {
        return false;
    }
    let root: Vec<u16> = format!(r"\\?\{volume}\")
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: a terminated wide string that outlives the call.
    matches!(
        unsafe { GetDriveTypeW(root.as_ptr()) },
        DRIVE_FIXED | DRIVE_REMOVABLE
    )
}

/// A second handle on `file` that reads past the system's cache: see
/// [`Uncached`].
fn reopen_unbuffered(file: &File) -> io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_NO_BUFFERING, FILE_SHARE_WRITE, ReOpenFile,
    };
    // SAFETY: `file` is an open handle for the whole call; the new one is
    // owned by the `File` made from it and closed when that drops.
    unsafe {
        let h = ReOpenFile(
            file.as_raw_handle(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_FLAG_NO_BUFFERING,
        );
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(h))
    }
}

pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match read_at(file, buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut std::mem::take(&mut buf)[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Available and total bytes for the caller. Query the destination just
/// as allocation_unit does with its directory handle. The share or drive
/// root can be on the other side of a mount, junction or symbolic link.
pub(crate) fn directory_space(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut avail, mut total, mut total_free) = (0, 0, 0);
    // Supply all three buffers. With a null last argument some shares
    // (including WSL) put filesystem-wide free bytes in the first output,
    // which can overstate what this caller may write.
    // SAFETY: the path is NUL-terminated and all outputs live through the call.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut total_free) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((avail, total))
}

pub fn available_space(path: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;

    if let Ok((avail, _)) = directory_space(path) {
        return Ok(avail);
    }
    match fs4::available_space(path) {
        // GetVolumePathNameW rejects subst drive roots. The resolved directory
        // gives fs4 the backing volume and preserves its quota-aware result.
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
            fs4::available_space(fs::canonicalize(path)?)
        }
        result => result,
    }
}

/// Compares backing volume GUIDs (DOS share prefixes on network paths).
pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, VOLUME_NAME_DOS, VOLUME_NAME_GUID,
    };

    let volume = |p: &Path| {
        let f = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(p)
            .ok()?;
        let path = final_path_with(&f, VOLUME_NAME_GUID)
            .or_else(|| final_path_with(&f, VOLUME_NAME_DOS))?;
        volume_prefix(&path)
    };
    volume(a).is_some_and(|v| Some(v) == volume(b))
}

fn volume_prefix(path: &str) -> Option<String> {
    match Path::new(path).components().next() {
        Some(Component::Prefix(prefix)) => {
            Some(prefix.as_os_str().to_string_lossy().to_lowercase())
        }
        _ => None,
    }
}

fn final_path_with(file: &File, flags: u32) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let handle = file.as_raw_handle();
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, flags) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u16; needed as usize];
    let len =
        unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags) };
    if len == 0 || len >= buf.len() as u32 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

pub fn apply_mode(_file: &File, _mode: Option<u32>) -> io::Result<()> {
    Ok(())
}

/// The stream Windows keeps a downloaded file's origin in (the Mark of the
/// Web), which SmartScreen and Office look at before opening the file.
fn zone_stream(path: &Path) -> std::path::PathBuf {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    stream.into()
}

/// Browsers write a few hundred bytes. Anything far past that is not a mark
/// a browser wrote.
const MAX_DOWNLOAD_MARK: usize = 16 * 1024;

/// What a mark too large to copy is replaced with: the Internet zone alone,
/// which is what SmartScreen goes by, without the addresses.
const INTERNET_ZONE: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

/// The download mark of the archive at `archive`, if it has one. Explorer
/// and 7-Zip copy it to every file they extract, so Windows still asks
/// before running a program that came out of a downloaded archive. An
/// archive on a file system without streams, such as FAT32, has none.
pub fn download_mark(archive: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;

    let stream = match File::open(zone_stream(archive)) {
        Ok(stream) => stream,
        Err(e) if e.kind() == io::ErrorKind::NotFound || streams_unsupported(&e) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let mut mark = Vec::new();
    stream
        .take(MAX_DOWNLOAD_MARK as u64 + 1)
        .read_to_end(&mut mark)?;
    if mark.len() > MAX_DOWNLOAD_MARK {
        return Ok(Some(INTERNET_ZONE.to_vec()));
    }
    Ok(Some(mark))
}

/// Gives `file`, open for writing, the download mark `mark`. The stream is
/// opened relative to the file's own handle, never by name, so nothing put
/// at the file's path in the meantime, such as a junction, can send it
/// elsewhere. It is closed before this returns: the caller sets the file's
/// modified time after it, since writing a stream changes the time. An
/// output on a file system without streams can't take it, as with Explorer.
pub fn mark_download(file: &File, mark: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: HANDLE,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *const std::ffi::c_void,
        security_quality_of_service: *const std::ffi::c_void,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtCreateFile(
            handle: *mut HANDLE,
            access: u32,
            attributes: *const ObjectAttributes,
            status: *mut IO_STATUS_BLOCK,
            allocation: *const i64,
            file_attributes: u32,
            share: u32,
            disposition: u32,
            options: u32,
            ea: *const std::ffi::c_void,
            ea_len: u32,
        ) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> u32;
    }
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    const FILE_OVERWRITE_IF: u32 = 5;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x40;

    let name: Vec<u16> = ":Zone.Identifier".encode_utf16().collect();
    let name = UnicodeString {
        length: (name.len() * 2) as u16,
        maximum_length: (name.len() * 2) as u16,
        buffer: name.as_ptr(),
    };
    let attributes = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: file.as_raw_handle(),
        object_name: &name,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: std::ptr::null(),
        security_quality_of_service: std::ptr::null(),
    };
    let mut stream: HANDLE = std::ptr::null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: every pointer is to a value that outlives the call, `file`'s
    // handle is open for as long as `file` is, and the handle written to
    // `stream` on success is owned below and closed once.
    let result = unsafe {
        NtCreateFile(
            &mut stream,
            FILE_GENERIC_WRITE,
            &attributes,
            &mut status,
            std::ptr::null(),
            0,
            0,
            FILE_OVERWRITE_IF,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
            std::ptr::null(),
            0,
        )
    };
    if result < 0 {
        // SAFETY: only maps one number to another.
        let e = io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(result) } as i32);
        return if streams_unsupported(&e) {
            Ok(())
        } else {
            Err(e)
        };
    }
    // SAFETY: the call succeeded, so `stream` is a handle this owns alone.
    let stream = File::from(unsafe { OwnedHandle::from_raw_handle(stream) });
    (&stream).write_all(mark)
}

/// What opening a `file:stream` name answers on a file system without
/// alternate data streams.
fn streams_unsupported(e: &io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INVALID_NAME: i32 = 123;
    matches!(
        e.raw_os_error(),
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_NAME)
    )
}

/// Windows symlinks need admin rights or developer mode, so the target is
/// stored in a small text file instead, the way Git does it.
pub fn create_symlink(link: &Path, target: &Path) -> io::Result<()> {
    // Written under the part name and renamed, so a crash mid-write leaves
    // nothing a resume could mistake for the link.
    let part = crate::engine::part_path(link);
    let text = target.to_string_lossy();
    // What a crashed run left is a file holding the start of the text. Any
    // other file at the name can be one another extraction into this folder
    // is writing, and is never removed or written to.
    if let Ok(meta) = fs::symlink_metadata(&part) {
        let leftover = meta.is_file()
            && meta.len() <= text.len() as u64
            && fs::read(&part).is_ok_and(|b| text.as_bytes().starts_with(&b));
        if !leftover {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is in the way of this link, and it does not hold the start of its \
                     target. Move it, then run the extraction again",
                    part.display()
                ),
            ));
        }
        fs::remove_file(&part)?;
    }
    stage_text_link(&part, text.as_bytes())?;
    crate::engine::crash_point("text-link-staged");
    fs::rename(&part, link)
}

fn stage_text_link(part: &Path, text: &[u8]) -> io::Result<()> {
    let mut file = create_new_no_follow(part).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => io::Error::new(
            e.kind(),
            format!(
                "{} appeared while the link was being made, so it was left in place. Run again",
                part.display()
            ),
        ),
        _ => e,
    })?;
    // Flushed before the rename, as an extracted file is, so a power cut
    // can't leave the link's name on text that never reached the disk. The
    // name itself is flushed by the caller.
    let written =
        io::Write::write_all(&mut file, text).and_then(|()| super::flush_link_copy(&file));
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(part);
        return Err(e);
    }
    Ok(())
}

/// Whether the file at `path` is the link this run made: the text
/// [`create_symlink`] stores. The length is checked before the bytes so a
/// big file is never read.
pub fn symlink_is_ours(path: &Path, target: &Path) -> bool {
    let want = target.to_string_lossy();
    // The link is the regular file create_symlink writes. The length is
    // checked before the bytes so a big file is never read.
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == want.len() as u64)
        && fs::read(path).is_ok_and(|b| b == want.as_bytes())
}

/// Whether two paths name one file, as a hard link and its target do. The
/// file index is unique per volume, and a hard link shares it.
pub fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let id = |p: &Path| -> Option<(u32, u64)> {
        let f = fs::File::open(p).ok()?;
        let mut i = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut i) } == 0 {
            return None;
        }
        Some((
            i.dwVolumeSerialNumber,
            (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow),
        ))
    };
    id(a).is_some_and(|x| Some(x) == id(b))
}

/// [`create_symlink`] where nothing is, failing with `AlreadyExists` where
/// something is.
pub fn create_symlink_new(link: &Path, target: &Path) -> io::Result<()> {
    new_text_link(link, target, &crate::engine::part_path(link))
}

/// Salvage first decodes the entry as a regular file, then learns from the
/// index that it is a link. Keep the second stage out of the first one's
/// way, or an interrupted link prevents the next run reaching the index.
pub(crate) fn create_salvaged_symlink(link: &Path, target: &Path) -> io::Result<()> {
    use crate::engine::part_path;
    new_text_link(link, target, &part_path(&part_path(link)))
}

fn new_text_link(link: &Path, target: &Path, part: &Path) -> io::Result<()> {
    let text = target.to_string_lossy();
    let created = match stage_text_link(part, text.as_bytes()) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // A crash can leave the complete target here. Never discard a
            // prefix in a shared folder or take another name for a file.
            if !staged_target(part, text.as_bytes())? {
                return Err(e);
            }
            false
        }
        Err(e) => return Err(e),
    };
    crate::engine::crash_point("text-link-staged");
    if let Err(e) = rename_no_replace(part, link) {
        if created {
            let _ = fs::remove_file(part);
        }
        return Err(e);
    }
    Ok(())
}

/// Check and flush the same file. A matching file could have been left
/// just before the flush, so the comparison alone is not enough.
fn staged_target(part: &Path, text: &[u8]) -> io::Result<bool> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    let Ok(mut file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(part)
    else {
        return Ok(false);
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != text.len() as u64 || file_link_count(&file)? != 1 {
        return Ok(false);
    }
    let mut bytes = vec![0; text.len()];
    file.read_exact(&mut bytes)?;
    if bytes != text {
        return Ok(false);
    }
    super::flush_link_copy(&file)?;
    Ok(true)
}

/// Credential Manager, where the saved password list is kept.
#[cfg(feature = "keychain")]
pub(crate) fn keychain() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    let store: std::sync::Arc<keyring_core::CredentialStore> =
        windows_native_keyring_store::Store::new()?;
    Ok(store)
}

/// Credential Manager is open to every program the person runs, packaged
/// or not.
#[cfg(feature = "keychain")]
pub(crate) fn keychain_sandbox() -> Option<&'static str> {
    None
}

/// Kept on this computer only. The store's default, Enterprise, roams
/// with a domain profile to every machine the person signs in to.
#[cfg(feature = "keychain")]
pub(crate) fn keychain_modifiers() -> &'static [(&'static str, &'static str)] {
    &[("persistence", "Local")]
}

/// Makes a real link at `link` to the folder `target`, for tests, which
/// fails without the rights [`create_symlink`] does without.
#[cfg(test)]
pub fn link_folder(link: &Path, target: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

const ERROR_INVALID_FUNCTION: i32 = 1;
const ERROR_NOT_SUPPORTED: i32 = 50;

/// `FSCTL_SET_ZERO_DATA` frees sparse ranges in chunks of 64 KiB at 64 KiB
/// offsets, whatever the cluster size of the volume ([MS-FSCC] 2.3.85 and
/// Appendix B <83>). `set zero data` rounds inwards to the unit, so a range
/// must start and end on
/// one to free anything, and the overlap has to be the same number: a punch
/// that started later than the unit it kept would leave that unit allocated
/// until the commit truncates.
pub(super) const PUNCH_UNIT: u64 = 64 << 10;

/// The whole units of `offset .. offset + len` a sparse punch frees. The
/// partial units at either end stay allocated, so a caller that needs the
/// space back must start and end on the unit.
fn sparse_range(offset: u64, len: u64) -> (u64, u64) {
    let start = offset.next_multiple_of(PUNCH_UNIT);
    let end = (offset + len) / PUNCH_UNIT * PUNCH_UNIT;
    (start, end)
}

/// Frees `len` bytes at `offset` without changing the file's length. Returns
/// `Ok(false)` when the filesystem can't (FAT32, exFAT).
pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
    };

    let (start, end) = sparse_range(offset, len);
    if start >= end {
        return Ok(true);
    }
    let (Ok(start), Ok(end)) = (i64::try_from(start), i64::try_from(end)) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let handle = file.as_raw_handle();
    let mut returned = 0u32;
    let failed = |e: io::Error| match e.raw_os_error() {
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) => Ok(false),
        _ => Err(e),
    };
    // Without the sparse flag NTFS answers FSCTL_SET_ZERO_DATA by writing
    // real zeros, which frees nothing.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return failed(io::Error::last_os_error());
    }
    let range = FILE_ZERO_DATA_INFORMATION {
        FileOffset: start,
        BeyondFinalZero: end,
    };
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_ZERO_DATA,
            (&raw const range).cast(),
            size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return failed(io::Error::last_os_error());
    }
    Ok(true)
}

/// The space check reserves a margin at each end of a punched range, wider
/// than the 64 KiB unit the filesystem frees. The extra room covers allocation
/// a filter driver or a remote volume reports as freed a moment late.
pub fn punch_margin(_dir: &Path) -> u64 {
    1 << 20
}

/// Both ends of a punch round inwards to the 64 KiB unit, so the next punch
/// reaches the start of the unit the last one kept.
pub fn punch_overlap(_dir: &Path) -> u64 {
    PUNCH_UNIT
}

/// `path` as a NUL-terminated wide string with a verbatim prefix, which is
/// what raw Win32 calls need to reach past MAX_PATH: Rust's std adds it to
/// its own calls, but `GetCompressedFileSizeW` takes the string as given.
/// Relative paths are made absolute against the current directory first, and
/// a path that already has a prefix keeps it once: a `\\.\` device path stays
/// as it is, since putting `\\?\` in front of it makes a name that
/// `GetCompressedFileSizeW` refuses.
fn verbatim_wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Prefix;

    let absolute = std::path::absolute(path)?;
    let mut wide: Vec<u16> = Vec::with_capacity(absolute.as_os_str().len() + 8);
    let mut skip = 0;
    match absolute.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(..) => {
                wide.extend(r"\\?\UNC\".encode_utf16());
                // The absolute form starts with the `\\` the prefix now has.
                skip = 2;
            }
            Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..) | Prefix::Verbatim(_) => {}
            // `\\.\C:\a` is a device path, not a long one: `\\?\\\.\C:\a`
            // names nothing `GetCompressedFileSizeW` can open.
            Prefix::DeviceNS(_) => {}
            _ => wide.extend(r"\\?\".encode_utf16()),
        },
        _ => wide.extend(r"\\?\".encode_utf16()),
    }
    wide.extend(absolute.as_os_str().encode_wide().skip(skip));
    wide.push(0);
    Ok(wide)
}

/// Bytes the file really occupies on disk, which for a sparse file is less
/// than its length.
pub fn allocated_bytes(path: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;

    const INVALID_FILE_SIZE: u32 = u32::MAX;
    let wide = verbatim_wide(path)?;
    let mut high = 0u32;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE {
        // The low half can legitimately be all ones; only an error code says
        // the call failed.
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(0) {
            return Err(e);
        }
    }
    Ok((u64::from(high) << 32) | u64::from(low))
}

/// NTFS shares no blocks between files, but a shadow copy keeps what it
/// covers. ReFS clones blocks, and does not tell for one file short of
/// walking its map.
pub fn held_elsewhere(file: &File) -> io::Result<super::Held> {
    let kind = file_system_name_of(file)?;
    Ok(if kind.eq_ignore_ascii_case("NTFS") {
        super::Held::Unlisted
    } else {
        super::Held::Unknown
    })
}

/// Never needed: [`held_elsewhere`] answers by the file system alone.
pub fn flush_to_ask(_dir: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Whether anything has the file at `path` open. This process counts too,
/// so the caller must hold no handle to it. A program that closed the file
/// and kept it mapped is not seen.
///
/// Asked by opening it without sharing, which Windows refuses while any
/// other handle can read, write or delete it. Until that handle closes, at
/// once, another program's open fails the same way. A virus scanner holds a
/// file for a moment, so a refusal is tried again before it is believed.
#[cfg_attr(
    not(any(test, debug_assertions)),
    expect(dead_code, reason = "only the debug build's in-place lab asks")
)]
pub fn open_elsewhere(path: &Path) -> io::Result<super::OpenElsewhere> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let alone = super::retry_held(is_held, std::thread::sleep, || {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    });
    match alone {
        Ok(_) => Ok(super::OpenElsewhere::No),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
            Ok(super::OpenElsewhere::Yes(holders(path)))
        }
        Err(e) => Err(e),
    }
}

/// The programs the Restart Manager says have the file open, which is what
/// Explorer names them by. Empty if it can't be asked.
fn holders(path: &Path) -> Vec<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::RestartManager::{
        CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
        RmStartSession,
    };
    const ERROR_MORE_DATA: u32 = 234;

    // It takes no verbatim paths.
    let plain = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let plain = std::path::PathBuf::from(shown_path(&plain));
    let wide: Vec<u16> = plain.as_os_str().encode_wide().chain([0]).collect();
    let mut session = 0u32;
    let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
    // SAFETY: the key has the length the call asks for.
    if unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) } != 0 {
        return Vec::new();
    }
    let files = [wide.as_ptr()];
    // SAFETY: one terminated path, and no programs or services.
    let registered = unsafe {
        RmRegisterResources(
            session,
            1,
            files.as_ptr(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
        )
    } == 0;
    let mut found: Vec<RM_PROCESS_INFO> = Vec::new();
    // The list can grow between two calls.
    for _ in 0..if registered { 5 } else { 0 } {
        let (mut needed, mut count, mut reasons) = (0u32, found.len() as u32, 0u32);
        // SAFETY: `count` is the length of the array, and says after the
        // call how much of it is filled.
        let r = unsafe {
            RmGetList(
                session,
                &mut needed,
                &mut count,
                found.as_mut_ptr(),
                &mut reasons,
            )
        };
        if r == ERROR_MORE_DATA {
            // SAFETY: integers only, for which all zeros is a value.
            found.resize_with(needed as usize + 4, || unsafe { std::mem::zeroed() });
            continue;
        }
        found.truncate(if r == 0 { count as usize } else { 0 });
        break;
    }
    // SAFETY: the session started above.
    unsafe { RmEndSession(session) };
    let mut names: Vec<String> = found
        .iter()
        .filter(|p| p.Process.dwProcessId != std::process::id())
        .map(|p| {
            let len = p.strAppName.iter().position(|&c| c == 0);
            String::from_utf16_lossy(&p.strAppName[..len.unwrap_or(p.strAppName.len())])
        })
        .filter(|n| !n.is_empty())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The largest allocation unit the space plan believes. Windows reports the
/// volume's real cluster size, which reaches 2 MiB on NTFS and 32 MiB on
/// exFAT, so nothing short of exFAT's largest is capped.
pub const MAX_ALLOCATION_UNIT: u64 = 32 << 20;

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

/// The cluster size of the volume holding `dir`: a file of one byte that
/// NTFS doesn't keep inside its file record takes this much. It is the
/// figure `GetDiskFreeSpaceW` gives, asked of an open handle instead of a
/// volume root, which subst drives and mounted folders make hard to find.
pub fn allocation_unit(dir: &Path) -> io::Result<u64> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    // FILE_FS_SIZE_INFORMATION, which only the native call returns.
    const FILE_FS_SIZE_INFORMATION: i32 = 3;
    #[repr(C)]
    #[derive(Default)]
    struct FsSize {
        total_units: i64,
        available_units: i64,
        sectors_per_unit: u32,
        bytes_per_sector: u32,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryVolumeInformationFile(
            handle: HANDLE,
            status: *mut IO_STATUS_BLOCK,
            info: *mut std::ffi::c_void,
            len: u32,
            class: i32,
        ) -> i32;
    }
    // No access rights are needed to ask about the volume, and a folder
    // opens only with backup semantics.
    let folder = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)?;
    let mut status = IO_STATUS_BLOCK::default();
    let mut size = FsSize::default();
    // SAFETY: the handle is open for as long as `folder` is, and `size` has
    // the layout and length this information class writes.
    let result = unsafe {
        NtQueryVolumeInformationFile(
            folder.as_raw_handle(),
            &mut status,
            (&raw mut size).cast(),
            std::mem::size_of::<FsSize>() as u32,
            FILE_FS_SIZE_INFORMATION,
        )
    };
    if result < 0 {
        return Err(io::Error::other(format!(
            "could not read the volume's cluster size (status {result:#x})"
        )));
    }
    Ok(u64::from(size.sectors_per_unit) * u64::from(size.bytes_per_sector))
}

/// Whether this system can treat different names as one file on a case-sensitive
/// filesystem. Moot here, since no folder counts as one.
pub const NORMALIZES_NAMES: bool = false;

/// Whether `dir` is known to keep apart names that differ only in case. NTFS
/// can, folder by folder, but that isn't checked, so the answer is no.
pub fn case_sensitive(_dir: &Path) -> bool {
    false
}

/// Whether a file with a long name made in `dir` gets a short one too, told
/// by making one there: the setting is per volume, and asking for it takes
/// an administrator. Where that fails the answer is yes.
pub(crate) fn gives_short_names(dir: &Path) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".hatchzip-probe-names-{}-{seq}",
        std::process::id()
    ));
    let Ok(file) = create_new_no_follow(&probe) else {
        return true;
    };
    let name = short_name(&probe);
    drop(file);
    let _ = fs::remove_file(&probe);
    !matches!(name, Ok(None))
}

/// The short name of the file or folder at `path`, if it has one besides its
/// own.
fn short_name(path: &Path) -> io::Result<Option<String>> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let wide = verbatim_wide(path)?;
    let mut found = WIN32_FIND_DATAW::default();
    // SAFETY: `wide` ends in a null, and `found` is a local the call fills.
    let search = unsafe { FindFirstFileW(wide.as_ptr(), &mut found) };
    if search == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the search was opened above and is closed only here.
    unsafe { FindClose(search) };
    let name = &found.cAlternateFileName;
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Ok((len > 0).then(|| String::from_utf16_lossy(&name[..len])))
}

/// Whether `dir` is known to ignore case. Unknown filesystems answer false.
pub fn ignores_case(dir: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
        FileCaseSensitiveInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
    };

    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 1;

    let Ok(f) = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
    else {
        return false;
    };
    if !f.metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }

    let handle = f.as_raw_handle();
    let mut fs_name = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return false;
    }
    let len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    let fs = String::from_utf16_lossy(&fs_name[..len]);
    if fs.eq_ignore_ascii_case("FAT")
        || fs.eq_ignore_ascii_case("FAT32")
        || fs.eq_ignore_ascii_case("exFAT")
    {
        return true;
    }
    if !fs.eq_ignore_ascii_case("NTFS") && !fs.eq_ignore_ascii_case("ReFS") {
        return false;
    }

    let mut info = FILE_CASE_SENSITIVE_INFO { Flags: 0 };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileCaseSensitiveInfo,
            (&raw mut info).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    ok != 0 && info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR == 0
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
) -> Option<std::time::SystemTime> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        SystemTimeToFileTime, TzSpecificLocalTimeToSystemTimeEx,
    };

    let local = SYSTEMTIME {
        wYear: year,
        wMonth: month.into(),
        wDayOfWeek: 0,
        wDay: day.into(),
        wHour: hour.into(),
        wMinute: minute.into(),
        wSecond: second.into(),
        wMilliseconds: 0,
    };
    let mut utc = SYSTEMTIME::default();
    // SAFETY: both pointers are to locals. A null zone means the active one.
    // The Ex variant is the one with dynamic daylight saving settings.
    if unsafe { TzSpecificLocalTimeToSystemTimeEx(std::ptr::null(), &local, &mut utc) } == 0 {
        return None;
    }
    let mut ticks = FILETIME::default();
    // SAFETY: both pointers are to locals.
    if unsafe { SystemTimeToFileTime(&utc, &mut ticks) } == 0 {
        return None;
    }
    crate::fsutil::from_filetime(
        (u64::from(ticks.dwHighDateTime) << 32) | u64::from(ticks.dwLowDateTime),
    )
}

/// How many names the file has on its filesystem.
pub fn link_count(path: &Path) -> io::Result<u64> {
    Ok(file_info(&File::open(path)?)?.nNumberOfLinks.into())
}

pub(crate) fn file_link_count(file: &File) -> io::Result<u64> {
    Ok(file_info(file)?.nNumberOfLinks.into())
}

pub(crate) fn file_id(file: &File) -> io::Result<super::FileId> {
    let info = file_info(file)?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the filesystem did not provide a file ID",
        ));
    }
    Ok([u64::from(info.dwVolumeSerialNumber), index])
}

fn file_info(
    file: &File,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// A moment as local wall-clock time: year, month, day, hour, minute and
/// second, as a ZIP entry's MS-DOS time records it.
pub fn local_parts(t: std::time::SystemTime) -> Option<(u16, u8, u8, u8, u8, u8)> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx,
    };

    const SECS_FROM_1601_TO_1970: i64 = 11_644_473_600;
    let secs = crate::fsutil::epoch_secs(t)?.checked_add(SECS_FROM_1601_TO_1970)?;
    let ticks = u64::try_from(secs).ok()?.checked_mul(10_000_000)?;
    let ticks = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: every pointer is to a local. A null zone means the active one,
    // with the daylight saving rules of the date given.
    unsafe {
        if FileTimeToSystemTime(&ticks, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) == 0
        {
            return None;
        }
    }
    Some((
        local.wYear,
        u8::try_from(local.wMonth).ok()?,
        u8::try_from(local.wDay).ok()?,
        u8::try_from(local.wHour).ok()?,
        u8::try_from(local.wMinute).ok()?,
        u8::try_from(local.wSecond.min(59)).ok()?,
    ))
}

/// The Unix mode a ZIP entry records for a file. Windows has none, so it
/// is made up from the type and the read-only attribute, as Info-ZIP does.
pub fn zip_mode(meta: &fs::Metadata) -> u32 {
    if meta.file_type().is_symlink() {
        0o120777
    } else if meta.is_dir() {
        0o40755
    } else if meta.permissions().readonly() {
        0o100444
    } else {
        0o100644
    }
}

/// The volume a file is on, to tell a mount point inside a folder. A
/// volume mounted in a folder is a mount-point reparse point, which
/// [`special_file`] refuses, so nothing is needed here.
pub fn device(_meta: &fs::Metadata) -> Option<u64> {
    None
}

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x4_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Why pack can't read this item faithfully, when it is something other
/// than a plain file, folder or symbolic link. `meta` is the item's own,
/// not followed. Rust calls every name-surrogate reparse point a link,
/// junctions and mounted volumes included, and calls other reparse points
/// files, though opening one without following it reaches its stub rather
/// than its data. So everything but a real symbolic link is refused here.
pub fn special_file(path: &Path, meta: &fs::Metadata) -> Option<&'static str> {
    use std::os::windows::fs::MetadataExt;
    let attrs = meta.file_attributes();
    if attrs
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        != 0
    {
        return Some(
            "a cloud placeholder or offline file whose data is not on this disk; make it \
             available offline first, or move it out of the folder",
        );
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return None;
    }
    match reparse_tag(path) {
        Some(IO_REPARSE_TAG_SYMLINK) => None,
        Some(IO_REPARSE_TAG_MOUNT_POINT) => {
            Some("a junction or a mounted drive, which pack does not follow")
        }
        _ => Some(
            "a reparse point that is not a symbolic link, such as a deduplicated or cloud \
             file, which pack cannot read faithfully",
        ),
    }
}

/// Whether the item's data is in the cloud or offline and not on this disk,
/// so that reading it, or listing it when it is a folder, would fetch it.
pub fn is_placeholder(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes()
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        != 0
}

/// Windows has no such switch for a whole process: a file is asked about
/// with [`is_placeholder`] just before it is opened.
pub struct NoDownloads;

impl NoDownloads {
    pub fn begin() -> Self {
        Self
    }
}

/// The reparse tag of the item at `path`, which the directory entry holds.
fn reparse_tag(path: &Path) -> Option<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};

    let wide = verbatim_wide(path).ok()?;
    // SAFETY: all zeros is a valid `WIN32_FIND_DATAW`.
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `wide` is NUL-terminated and `data` is a local the call fills.
    let find = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if find == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `find` came from `FindFirstFileW` and is closed once.
    unsafe { FindClose(find) };
    // `dwReserved0` is the tag when the entry is a reparse point.
    Some(data.dwReserved0)
}

pub(crate) fn edit_metadata_size(path: &Path, _original: &File) -> io::Result<u64> {
    Ok(download_mark(path)?.map_or(0, |mark| mark.len() as u64))
}

pub(crate) fn edit_metadata(path: &Path, original: &File, copy: &File) -> io::Result<()> {
    copy.set_permissions(original.metadata()?.permissions())?;
    if let Some(mark) = download_mark(path)? {
        mark_download(copy, &mark)?;
    }
    Ok(())
}

/// Renames `from` to `to`, failing with `AlreadyExists` instead of
/// replacing a file already at `to`: `fs::rename` passes
/// `MOVEFILE_REPLACE_EXISTING`, this does not. The new name is flushed
/// before the call returns, like [`rename_flushed`].
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let (f, t) = (verbatim_wide(from)?, verbatim_wide(to)?);
    // SAFETY: both strings are NUL-terminated and outlive the call.
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    flush_renamed(to)
}

/// Renames `from` to `to`, replacing what is at `to` like `fs::rename`.
/// `flush` flushes the new name before returning. It is false only when the
/// output is on the journal's volume and that volume is NTFS or ReFS: their
/// journal save writes through the log that holds the rename. `MOVEFILE_WRITE_THROUGH`
/// is not used either way: Microsoft documents its flush only for moves done
/// as copy and delete, not for a same-volume rename.
pub fn rename_flushed(from: &Path, to: &Path, flush: bool) -> io::Result<()> {
    fs::rename(from, to)?;
    if flush { flush_renamed(to) } else { Ok(()) }
}

/// A link target as a ZIP entry stores it, with `/` between components so
/// it works on every system it is extracted on.
pub fn zip_link_target(target: &Path) -> Option<String> {
    target.to_str().map(|t| t.replace('\\', "/"))
}

/// Folders pack refuses to take as a source, or a source that holds one:
/// Windows, the programs and their data, and the home folder whole.
pub fn system_folders() -> Vec<std::path::PathBuf> {
    let mut all: Vec<std::path::PathBuf> = [
        "SystemRoot",
        "windir",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(std::path::PathBuf::from)
    .collect();
    if let Some(home) = std::env::home_dir() {
        all.push(home.join("AppData"));
        all.push(home);
    }
    all
}

/// An archive path as UnRAR's C interface takes it: a wide string here.
#[cfg(feature = "rar")]
pub struct RarName(Vec<unrar_ng_sys::WCHAR>);

#[cfg(feature = "rar")]
pub(crate) fn decode_rar_path(name: &[unrar_ng_sys::WCHAR]) -> Option<String> {
    String::from_utf16(name).ok()
}

/// UnRAR opens archives only by path here: its descriptor hook is Unix only.
pub const RAR_HELD: bool = false;

/// UnRAR takes a volume handed over open only on Unix; on Windows every
/// archive is opened by its path, so nothing asks for this.
#[cfg(feature = "rar")]
pub(crate) fn rar_descriptor(file: File) -> std::ffi::c_int {
    drop(file);
    -1
}

#[cfg(feature = "rar")]
impl RarName {
    pub fn new(path: &Path) -> io::Result<Self> {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<unrar_ng_sys::WCHAR> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        wide.push(0);
        Ok(Self(wide))
    }

    pub fn open_data(&self, mode: std::ffi::c_uint) -> unrar_ng_sys::OpenArchiveDataEx {
        unrar_ng_sys::OpenArchiveDataEx::new(self.0.as_ptr(), mode)
    }
}

// UnRAR reads a registry key for its data path. The binding's build script
// asks for this library only when the machine building is Windows, which a
// cross build from elsewhere is not.
#[cfg(feature = "rar")]
#[link(name = "advapi32")]
unsafe extern "C" {}

/// `s` in the ANSI code page, or `None` when that is the same as UTF-8 or
/// some character has no exact form there (no best-fit substitutes).
pub fn ansi_bytes(s: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::Globalization::{
        CP_ACP, CP_UTF8, GetACP, WC_NO_BEST_FIT_CHARS, WideCharToMultiByte,
    };

    // SAFETY: GetACP takes no arguments and only reads a setting.
    if s.is_ascii() || unsafe { GetACP() } == CP_UTF8 {
        return None;
    }
    let wide: Vec<u16> = s.encode_utf16().collect();
    let len = i32::try_from(wide.len()).ok()?;
    let mut lossy = 0;
    // SAFETY: the buffers and their lengths match; a null output asks for the size.
    let need = unsafe {
        WideCharToMultiByte(
            CP_ACP,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            &mut lossy,
        )
    };
    if need <= 0 || lossy != 0 {
        return None;
    }
    let mut out = vec![0u8; need as usize];
    // SAFETY: as above, with `out` sized from the first call.
    let n = unsafe {
        WideCharToMultiByte(
            CP_ACP,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            len,
            out.as_mut_ptr(),
            need,
            std::ptr::null(),
            &mut lossy,
        )
    };
    if n != need || lossy != 0 || out == s.as_bytes() {
        return None;
    }
    Some(out)
}

/// The parts of `start..end` that hold data rather than a hole.
#[cfg(debug_assertions)]
pub(crate) fn data_ranges(file: &File, start: u64, end: u64) -> io::Result<Vec<(u64, u64)>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES,
    };
    let mut result = Vec::new();
    let mut at = start;
    while at < end {
        let query = FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: at as i64,
            Length: (end - at) as i64,
        };
        let mut ranges = [FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: 0,
            Length: 0,
        }; 64];
        let mut returned = 0u32;
        // SAFETY: the handle is open, and each buffer is a local of the size
        // passed for it that outlives this synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_QUERY_ALLOCATED_RANGES,
                (&raw const query).cast(),
                size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as u32,
                ranges.as_mut_ptr().cast(),
                size_of_val(&ranges) as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        // ERROR_MORE_DATA means the buffer is full and the rest is still to
        // be asked for.
        let more = if ok != 0 {
            false
        } else {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return Err(e);
            }
            true
        };
        let count = returned as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
        let previous = at;
        for range in &ranges[..count] {
            let lo = (range.FileOffset as u64).max(start);
            let hi = (range.FileOffset as u64)
                .saturating_add(range.Length as u64)
                .min(end);
            if lo < hi {
                result.push((lo, hi));
                at = hi;
            }
        }
        if !more {
            break;
        }
        // Stopping here would report the unasked rest as a hole.
        if at <= previous {
            return Err(io::Error::other("invalid allocated ranges"));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {

    #[test]
    fn free_space_matches_fs4_for_folders_and_falls_back_for_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let file = dir.join("not-a-folder");
        fs::write(&file, b"x").unwrap();
        // Other programs may write in between, so allow some drift.
        let close = |a: u64, b: u64| a.abs_diff(b) < 256 << 20;
        let (direct, total) = super::directory_space(dir).unwrap();
        assert!(close(direct, super::available_space(dir).unwrap()));
        assert!(close(direct, fs4::available_space(dir).unwrap()));
        assert_eq!(total, crate::fsutil::total_space(&dir.join("future")));
        assert!(super::allocation_unit(dir).unwrap() > 0);
        // GetDiskFreeSpaceExW refuses a file; the fs4 path answers.
        let via_file = super::available_space(&file).unwrap();
        assert!(close(via_file, direct));
    }

    #[test]
    fn a_staged_text_link_can_finish_without_replacing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let part = crate::engine::part_path(&link);
        let target = std::path::Path::new("target");
        super::stage_text_link(&part, b"target").unwrap();
        fs::write(&link, b"keep").unwrap();
        let err = super::create_symlink_new(&link, target).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&link).unwrap(), b"keep");
        assert_eq!(fs::read(&part).unwrap(), b"target");
        fs::remove_file(&link).unwrap();
        super::create_symlink_new(&link, target).unwrap();
        assert_eq!(fs::read(&link).unwrap(), b"target");
        assert!(!part.exists());
    }

    #[test]
    fn an_unrelated_part_is_not_taken_as_a_staged_link() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let part = crate::engine::part_path(&link);
        let expect_conflict = || {
            let err = super::create_symlink_new(&link, std::path::Path::new("target")).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            assert!(!link.exists());
        };
        fs::write(&part, b"other!").unwrap();
        expect_conflict();
        assert_eq!(fs::read(&part).unwrap(), b"other!");
        fs::write(&part, b"target").unwrap();
        let other = dir.path().join("other");
        if fs::hard_link(&part, &other).is_ok() {
            expect_conflict();
            assert!(super::same_file(&part, &other));
        }
    }

    #[test]
    fn a_symlink_is_not_taken_as_a_staged_text_link() {
        use std::os::windows::fs::symlink_file;
        use std::path::Path;
        use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let part = crate::engine::part_path(&link);
        let other = Path::new("other");
        // Following the part would find exactly the bytes a retry expects.
        fs::write(dir.path().join(other), b"target").unwrap();
        if let Err(e) = symlink_file(other, &part) {
            // Windows CI can create symlinks. A local account may not.
            assert!(
                e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32)
                    && std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_none(),
                "{e}"
            );
            let _ = writeln!(std::io::stderr(), "SKIPPED staged symlink test: {e}");
            return;
        }

        let err = super::create_symlink_new(&link, Path::new("target")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!link.exists());
        assert_eq!(fs::read_link(&part).unwrap(), other);
        assert_eq!(fs::read(&part).unwrap(), b"target");
    }

    #[test]
    fn a_new_text_link_replaces_neither_a_part_nor_a_final_file() {
        use std::{fs, io, path::Path};

        let dir = tempfile::tempdir().unwrap();
        let target = Path::new("target");
        for name in ["part", "final"] {
            let link = dir.path().join(name);
            let part = crate::engine::part_path(&link);
            let (there, absent) = if name == "part" {
                (&part, &link)
            } else {
                (&link, &part)
            };
            // Even a prefix of the same target is not ours in a shared folder.
            fs::write(there, b"tar").unwrap();
            let err = super::create_symlink_new(&link, target).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(there).unwrap(), b"tar");
            assert!(!absent.exists());
        }
    }

    /// A name's length as the 255 a name may have counts it: UTF-16 units.
    #[test]
    fn a_name_is_measured_as_this_system_counts_it() {
        use std::ffi::OsStr;
        assert_eq!(super::name_len(OsStr::new(&"\u{65e5}".repeat(100))), 100);
        assert_eq!(super::name_len(OsStr::new(&"\u{e9}".repeat(200))), 200);
        assert_eq!(super::name_len(OsStr::new(&"e".repeat(255))), 255);
    }
    use std::fs::{self, File};
    use std::io::Write;

    /// The second decoding of a damaged entry reads through a handle that
    /// bypasses the cache, in whole aligned blocks. Whatever the offset and
    /// length asked, the unbuffered read itself (no fallback) returns the
    /// bytes `read_at` does, on the archive's own handle, written or kept,
    /// and `Uncached` says it went to the disk. Windows offers no way to ask
    /// which pages of a file are cached, so this cannot show the read missed
    /// the cache; `FILE_FLAG_NO_BUFFERING` is what makes it.
    #[test]
    fn an_uncached_read_returns_what_a_cached_one_does() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("archive");
        let bytes: Vec<u8> = (0..(1u32 << 20) + 1234)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        fs::write(&path, &bytes).unwrap();
        let held = super::open_exclusive(&path).unwrap();
        let kept = File::open(&path).unwrap();
        let cases = [
            (0, 1),
            (0, 4096),
            (7, 4096),
            (4095, 2),
            (12_345, 300_000),
            ((1 << 20) - 100, 4096),
            (bytes.len() - 10, 4096),
            (bytes.len(), 10),
        ];
        for file in [&*held, &kept] {
            for (from, len) in cases {
                let mut buf = vec![0xaa; len];
                let mut pass = super::Uncached::default();
                let n = pass
                    .unbuffered_read_at(file, &mut buf, from as u64)
                    .unwrap();
                let mut want = vec![0xaa; len];
                let m = super::read_at(file, &mut want, from as u64).unwrap();
                assert_eq!((n, &buf[..n]), (m, &want[..m]), "{from} {len}");
                assert_eq!(buf[..n], bytes[from..from + n]);
                let mut again = vec![0xaa; len];
                let read = super::Uncached::default()
                    .read_at(file, &mut again, from as u64)
                    .unwrap();
                assert_eq!((read, again), ((n, true), buf));
            }
            // One pass reads the file in order, as a decoder does, across
            // the end of the first chunk and on to the end of the file.
            let mut pass = super::Uncached::default();
            let mut got = Vec::new();
            let mut buf = vec![0; 100_000];
            loop {
                match pass.read_at(file, &mut buf, got.len() as u64).unwrap() {
                    (0, _) => break,
                    (n, past) => {
                        assert!(past);
                        got.extend_from_slice(&buf[..n]);
                    }
                }
            }
            assert!(got == bytes, "a pass read other bytes than the file's");
            // And answers a read back inside what it took in.
            for (from, len) in cases {
                let mut buf = vec![0xaa; len];
                let (n, past) = pass.read_at(file, &mut buf, from as u64).unwrap();
                assert!(past && n <= len);
                assert_eq!(buf[..n], bytes[from..from + n], "{from} {len}");
                assert!(n > 0 || from == bytes.len(), "{from} {len}");
            }
            // A read that starts in the chunk and ends past it is read in
            // full, not cut at the chunk's end: `Storage::cache_agrees`
            // takes a short read for a volume that ended early.
            let mut pass = super::Uncached::default();
            let mut buf = vec![0; 10];
            assert_eq!(pass.read_at(file, &mut buf, 0).unwrap(), (10, true));
            let from = super::UNCACHED_CHUNK - 100;
            let mut buf = vec![0xaa; 1000];
            assert_eq!(
                pass.read_at(file, &mut buf, from as u64).unwrap(),
                (1000, true)
            );
            assert_eq!(buf, bytes[from..from + 1000]);
        }
    }

    #[test]
    fn shown_path_drops_the_verbatim_prefix() {
        use std::path::Path;
        let shown = |p: &str| super::shown_path(Path::new(p));
        assert_eq!(shown(r"\\?\C:\Users\a\game.zip"), r"C:\Users\a\game.zip");
        assert_eq!(
            shown(r"\\?\UNC\server\share\game.zip"),
            r"\\server\share\game.zip"
        );
        assert_eq!(shown(r"C:\plain\game.zip"), r"C:\plain\game.zip");
        // A volume GUID path has no plain form to fall back to.
        assert_eq!(shown(r"\\?\Volume{AAAA}\a"), r"\\?\Volume{AAAA}\a");
        // The path a canonical folder really comes back as.
        let canonical = fs::canonicalize(std::env::temp_dir()).unwrap();
        assert!(canonical.to_string_lossy().starts_with(r"\\?\"));
        assert!(!super::shown_path(&canonical).starts_with(r"\\?\"));
    }

    #[test]
    fn ansi_bytes_only_differs_from_utf8_outside_ascii() {
        use windows_sys::Win32::Globalization::GetACP;

        assert_eq!(super::ansi_bytes("plain ascii"), None);
        let e_acute = super::ansi_bytes("\u{e9}");
        if let Some(bytes) = &e_acute {
            assert_ne!(bytes.as_slice(), "\u{e9}".as_bytes());
        }
        // SAFETY: GetACP takes no arguments and only reads a setting.
        if unsafe { GetACP() } == 1252 {
            assert_eq!(e_acute, Some(vec![0xE9]));
        }
    }

    /// The ZIP fallback for names zip 9.5 reads as drive prefixes relies on
    /// this list being at least as strict as zip's own Windows check.
    #[test]
    fn device_names_are_reserved_as_zip_reserves_them() {
        for name in [
            "CON",
            "nul.txt",
            "COM1",
            "com\u{b9}",
            "LPT\u{b3}.log",
            "CONIN$",
            "conout$",
            "CLOCK$",
            "CONFIG$",
        ] {
            assert!(super::name_problem(name).is_some(), "{name} accepted");
        }
        for name in ["COM", "COM10", "console", "CLOCK", "LPT0x"] {
            assert!(super::name_problem(name).is_none(), "{name} refused");
        }
    }

    /// `FSCTL_SET_ZERO_DATA` frees sparse ranges in 64 KiB chunks at 64 KiB
    /// offsets whatever the volume's clusters are ([MS-FSCC]); deriving the
    /// unit from 16 clusters made it 8, 16 or 32 KiB on 512 B, 1 KiB and
    /// 2 KiB clusters, and a range aligned to those freed nothing (#232).
    #[test]
    fn sparse_punches_use_64_kib_at_small_cluster_sizes() {
        assert_eq!(super::PUNCH_UNIT, 64 << 10);
        for cluster in [512u64, 1024, 2048, 4096] {
            // A start inside the first unit, on a cluster boundary: the punch
            // must skip the whole unit, not round up to 16 clusters.
            let offset = super::PUNCH_UNIT + cluster;
            let (start, end) = super::sparse_range(offset, 3 * super::PUNCH_UNIT);
            assert_eq!(start, 2 * super::PUNCH_UNIT, "cluster {cluster}");
            assert_eq!(end, 4 * super::PUNCH_UNIT, "cluster {cluster}");

            // Less than one 64 KiB unit frees nothing, whatever the cluster
            // size.
            let (start, end) = super::sparse_range(0, 8 * cluster);
            assert!(start >= end, "cluster {cluster}: {start}..{end}");
        }
        assert_eq!(super::punch_overlap(&std::env::temp_dir()), 64 << 10);
    }

    /// The archive handle stays open for the whole run, so a truncation has
    /// to show up in free space before that handle closes. Rust's own
    /// `File::set_len` only makes NTFS release the clusters on close, which
    /// made the next batch believe the disk was full (#79).
    #[test]
    fn truncating_returns_space_before_the_handle_closes() {
        let dir = std::env::temp_dir().join(format!("hatchzip-set-len-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("archive.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(&vec![0u8; 32 << 20]).unwrap();
        file.sync_all().unwrap();

        let before = crate::fsutil::available_space(&dir).unwrap();
        super::set_len_now(&file, 0).unwrap();
        let after = crate::fsutil::available_space(&dir).unwrap();

        drop(file);
        let _ = fs::remove_dir_all(&dir);
        assert!(
            after >= before + (16 << 20),
            "free space stayed at {before} (now {after}) until the handle closed"
        );
    }

    #[test]
    fn ignores_case_matches_folder_behavior() {
        let tmp = tempfile::tempdir().unwrap();
        let upper = tmp.path().join("Probe.txt");
        fs::write(&upper, b"x").unwrap();
        assert_eq!(
            super::ignores_case(tmp.path()),
            tmp.path().join("probe.txt").exists()
        );
    }

    /// What Windows really names a file is asked for each kind of name, also
    /// once so many begin alike that it turns to checksums.
    #[test]
    fn short_names_are_the_ones_windows_gives() {
        use super::super::{stems_behind, stems_of};

        let names = [
            "Documents list.doc",
            "my file.txt",
            "a b.txt",
            "a.b.c.txt",
            ".gitignore",
            ".a",
            "x.jpeg",
            "...a.b.c",
            "a+b,c;d=e[f].txt",
            "\u{e9}t\u{e9}.txt",
            "x.\u{e9}",
            "\u{65e5}\u{672c}\u{8a9e}.txt",
            "\u{1f642}long.txt",
            "a~1 long name.txt",
            "DOCUME~1x.DOC",
            "1 2 3 4 5 6 7.txt",
            "v1.2.3 notes",
            "file (1).txt",
        ];
        let alike = (0..6).map(|i| format!("Documents list {i}.doc"));
        let names: Vec<String> = names.map(String::from).into_iter().chain(alike).collect();
        let tmp = tempfile::tempdir().unwrap();
        let gives = super::gives_short_names(tmp.path());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        for name in &names {
            let path = tmp.path().join(name);
            fs::write(&path, b"").unwrap();
            let short = super::short_name(&path).unwrap();
            assert_eq!(short.is_some(), gives, "{name} got {short:?}");
            if let Some(short) = short {
                let behind = stems_behind(&short);
                assert!(
                    stems_of(name).iter().any(|s| behind.contains(s)),
                    "{name} got {short}"
                );
            }
        }
    }

    #[test]
    fn same_filesystem_identifies_volume_even_while_archive_is_locked() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("archive.bin");
        let out = tmp.path().join("out");
        fs::write(&archive, b"data").unwrap();
        fs::create_dir(&out).unwrap();

        assert!(super::same_filesystem(&archive, &out));
        let _lock = super::open_exclusive(&archive).unwrap();
        assert!(super::same_filesystem(&archive, &out));
        assert!(!super::same_filesystem(
            &archive,
            &tmp.path().join("missing")
        ));
    }

    /// A file another program opened without sharing it can't be opened
    /// until that program lets go: within the waits it is read, and one
    /// that stays held comes back as held after about 2 s.
    #[test]
    fn a_file_another_program_has_open_is_waited_for() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("held.bin");
        fs::write(&path, b"data").unwrap();
        let hold = || {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap()
        };

        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(held);
        });
        let mut file = super::read_back_open(&path).unwrap();
        let mut buf = [0; 8];
        assert_eq!(super::read_back_read(&mut file, &mut buf).unwrap(), 4);
        release.join().unwrap();
        drop(file);

        let held = hold();
        let started = Instant::now();
        let e = super::read_back_open(&path).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(2000));
        assert_eq!(e.raw_os_error(), Some(super::ERROR_SHARING_VIOLATION));
        assert_eq!(super::unread_cause(&e), crate::platform::Unread::Held);
        drop(held);
        assert!(super::read_back_open(&path).is_ok());
    }

    /// A finished file another program opened without sharing it is
    /// flushed once that program lets go, and one that stays held fails the
    /// flush as held after the same waits, with every other file flushed.
    #[test]
    fn a_held_file_is_waited_for_before_its_flush() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..3)
            .map(|i| tmp.path().join(format!("{i}.bin")))
            .collect();
        for f in &files {
            fs::write(f, b"data").unwrap();
        }
        let hold = || {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&files[1])
                .unwrap()
        };

        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(held);
        });
        crate::platform::flush_files(&files, tmp.path()).unwrap();
        release.join().unwrap();

        let held = hold();
        let started = Instant::now();
        let (i, e) = crate::platform::flush_files(&files, tmp.path()).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(2000));
        assert_eq!(i, 1);
        assert_eq!(e.raw_os_error(), Some(super::ERROR_SHARING_VIOLATION));
        assert_eq!(super::unread_cause(&e), crate::platform::Unread::Held);
        drop(held);
        crate::platform::flush_files(&files, tmp.path()).unwrap();
    }

    /// The same for bytes another handle has locked, which fail the read
    /// and not the open.
    #[test]
    fn locked_bytes_are_waited_for() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("locked.bin");
        fs::write(&path, b"data").unwrap();
        let locker = || fs::OpenOptions::new().read(true).write(true).open(&path);

        let lock = locker().unwrap();
        lock.lock().unwrap();
        let mut file = super::read_back_open(&path).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(lock);
        });
        let mut buf = [0; 8];
        assert_eq!(super::read_back_read(&mut file, &mut buf).unwrap(), 4);
        release.join().unwrap();
        drop(file);

        let lock = locker().unwrap();
        lock.lock().unwrap();
        let mut file = super::read_back_open(&path).unwrap();
        let e = super::read_back_read(&mut file, &mut buf).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(super::ERROR_LOCK_VIOLATION));
        assert_eq!(super::unread_cause(&e), crate::platform::Unread::Held);
    }

    /// A file deleted while another program still has it open stays listed
    /// and refuses every open with access denied. That is told from a file
    /// the user may not read, and once the name is gone it reads the same.
    #[test]
    fn a_file_being_deleted_counts_as_removed() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("going.bin");
        fs::write(&path, b"data").unwrap();
        let open = File::open(&path).unwrap();
        let deleter = fs::OpenOptions::new()
            .access_mode(DELETE)
            .open(&path)
            .unwrap();
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the handle is open with delete access, and the buffer is
        // the structure this information class takes.
        let ok = unsafe {
            SetFileInformationByHandle(
                deleter.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        drop(deleter);

        let e = super::read_back_open(&path).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(super::ERROR_DELETE_PENDING), "{e}");
        assert_eq!(super::unread_cause(&e), crate::platform::Unread::Removed);

        drop(open);
        let e = super::read_back_open(&path).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        assert_eq!(super::unread_cause(&e), crate::platform::Unread::Removed);
    }

    /// The codes Windows has for a scanner's refusal. Microsoft Defender
    /// gave 225 for a read back and for a file being finished when it was
    /// tried.
    #[test]
    fn a_scanner_refusal_is_told_from_other_errors() {
        use crate::platform::Unread;
        let cause = |code| super::unread_cause(&std::io::Error::from_raw_os_error(code));
        assert_eq!(cause(super::ERROR_VIRUS_INFECTED), Unread::Blocked);
        assert_eq!(cause(super::ERROR_VIRUS_DELETED), Unread::Blocked);
        assert_eq!(cause(super::ERROR_DELETE_PENDING), Unread::Removed);
        assert_eq!(cause(2), Unread::Removed);
        assert_eq!(cause(3), Unread::Removed);
        assert_eq!(cause(super::ERROR_SHARING_VIOLATION), Unread::Held);
        assert_eq!(cause(super::ERROR_LOCK_VIOLATION), Unread::Held);
        assert_eq!(cause(super::ERROR_ACCESS_DENIED), Unread::Other);
        assert!(!super::mode_hides(Some(0o200)));
    }

    #[test]
    fn volume_prefix_distinguishes_volume_guids_and_unc_shares() {
        let a = super::volume_prefix(r"\\?\Volume{AAAA}\a");
        assert!(a.is_some());
        assert_eq!(a, super::volume_prefix(r"\\?\Volume{aaaa}\b"));
        assert_ne!(a, super::volume_prefix(r"\\?\Volume{bbbb}\a"));

        let share = super::volume_prefix(r"\\?\UNC\Host\Share\a");
        assert!(share.is_some());
        assert_eq!(share, super::volume_prefix(r"\\?\UNC\host\share\b"));
        assert_ne!(share, super::volume_prefix(r"\\?\UNC\host\other\a"));

        assert_eq!(super::volume_prefix(r"relative\path"), None);
    }

    /// Raw Win32 calls need the `\\?\` form to reach past MAX_PATH, so the
    /// one behind `allocated_bytes` gets it from a relative path too, and
    /// never twice.
    #[test]
    fn raw_win32_paths_take_one_verbatim_prefix() {
        use std::path::Path;

        let text = |wide: Vec<u16>| {
            assert_eq!(wide.last(), Some(&0));
            String::from_utf16_lossy(&wide[..wide.len() - 1])
        };
        assert_eq!(
            text(super::verbatim_wide(Path::new(r"C:\a\b")).unwrap()),
            r"\\?\C:\a\b"
        );
        assert_eq!(
            text(super::verbatim_wide(Path::new(r"\\?\C:\a\b")).unwrap()),
            r"\\?\C:\a\b"
        );
        assert_eq!(
            text(super::verbatim_wide(Path::new(r"\\host\share\a")).unwrap()),
            r"\\?\UNC\host\share\a"
        );
        assert_eq!(
            text(super::verbatim_wide(Path::new(r"\\?\UNC\host\share\a")).unwrap()),
            r"\\?\UNC\host\share\a"
        );
        // A device path takes no `\\?\` in front: the result would not open.
        assert_eq!(
            text(super::verbatim_wide(Path::new(r"\\.\C:\a\b")).unwrap()),
            r"\\.\C:\a\b"
        );
        assert_eq!(
            text(super::verbatim_wide(Path::new(r"\\.\COM1")).unwrap()),
            r"\\.\COM1"
        );
        let relative = std::path::absolute("relative").unwrap();
        assert_eq!(
            text(super::verbatim_wide(Path::new("relative")).unwrap()),
            format!(r"\\?\{}", relative.display())
        );
    }

    #[test]
    fn ntfs_may_have_shadow_copies() {
        use crate::platform::Held;
        let tmp = tempfile::tempdir().unwrap();
        let file = fs::File::create(tmp.path().join("file")).unwrap();
        let ntfs = super::file_system_name(tmp.path()).as_deref() == Some("NTFS");
        let want = if ntfs { Held::Unlisted } else { Held::Unknown };
        assert_eq!(super::held_elsewhere(&file).unwrap(), want);
    }

    /// An archive past MAX_PATH must still reach its file: `fs::create_dir_all`
    /// and `fs::write` add the prefix themselves, `GetCompressedFileSizeW`
    /// does not.
    #[test]
    fn allocated_bytes_reads_files_past_max_path() {
        use std::path::{Path, PathBuf};

        let tmp = tempfile::tempdir().unwrap();
        let mut dir = tmp.path().to_path_buf();
        while super::path_len(&dir) <= 260 {
            dir.push("long-path-section-0123456789");
        }
        let file = dir.join("archive.bin");
        let verbatim = |p: &Path| -> PathBuf { format!(r"\\?\{}", p.display()).into() };
        fs::create_dir_all(verbatim(&dir)).unwrap();
        let noise: Vec<u8> = (0..1usize << 20)
            .map(|i| (i * 31 % 251) as u8 + 1)
            .collect();
        fs::write(verbatim(&file), &noise).unwrap();

        let allocated = super::allocated_bytes(&file).unwrap();
        assert!(allocated >= 1 << 20, "only {allocated} bytes allocated");

        // NTFS frees punched space, but the runner's temp filesystem may not;
        // only a probe that works on the short path makes the long one required.
        if crate::fsutil::can_punch(tmp.path()) {
            assert!(
                crate::fsutil::can_punch(&dir),
                "punching was off for an archive past MAX_PATH"
            );
        }

        fs::remove_dir_all(verbatim(&dir)).unwrap();
    }

    #[test]
    fn raw_win32_path_helpers_work_past_max_path() {
        use std::path::{Path, PathBuf};

        let tmp = tempfile::tempdir().unwrap();
        let mut dir = tmp.path().to_path_buf();
        while super::path_len(&dir) <= 260 {
            dir.push("long-path-section-0123456789");
        }
        let from = dir.join("from.bin");
        let to = dir.join("to.bin");
        let verbatim = |p: &Path| -> PathBuf { format!(r"\\?\{}", p.display()).into() };
        fs::create_dir_all(verbatim(&dir)).unwrap();
        fs::write(verbatim(&from), b"payload").unwrap();

        super::rename_no_replace(&from, &to).unwrap();
        assert_eq!(fs::read(verbatim(&to)).unwrap(), b"payload");
        assert!(!verbatim(&from).exists());

        fs::write(verbatim(&from), b"second").unwrap();
        let err = super::rename_no_replace(&from, &to).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        assert!(super::alternate_stream(&to).unwrap().is_none());
        super::own_permissions(&to).unwrap();
        assert!(super::reparse_tag(&to).is_some());

        fs::remove_dir_all(verbatim(&dir)).unwrap();
    }

    /// `FlushFileBuffers` needs a write handle. A read-only entry, or one
    /// another program holds without write sharing, falls back to flushing
    /// its folder, so the rename is still durable.
    #[test]
    fn flushing_a_renamed_entry_survives_read_only_and_shared_opens() {
        use std::os::windows::fs::OpenOptionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("entry.bin");
        fs::write(&path, b"data").unwrap();

        let original = fs::metadata(&path).unwrap().permissions();
        let mut read_only = original.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&path, read_only).unwrap();
        super::flush_renamed(&path).unwrap();
        fs::set_permissions(&path, original).unwrap();

        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(super::FILE_SHARE_READ | super::FILE_SHARE_DELETE)
            .open(&path)
            .unwrap();
        super::flush_renamed(&path).unwrap();
        drop(held);
    }

    #[test]
    fn lost_metadata_does_not_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let dangling = tmp.path().join("dangling.link");
        match std::os::windows::fs::symlink_file(tmp.path().join("missing.txt"), &dangling) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(e) if e.raw_os_error() == Some(1314) => return,
            Err(e) => panic!("creating symlink failed: {e}"),
        }
        let meta = fs::symlink_metadata(&dangling).unwrap();
        assert!(super::lost_metadata(&dangling, &meta).unwrap().is_empty());

        let target = tmp.path().join("target.txt");
        fs::write(&target, b"data").unwrap();
        let ads = format!("{}:Zone.Identifier:$DATA", target.display());
        let _ = fs::write(&ads, b"[ZoneTransfer]\r\nZoneId=3\r\n");
        let live = tmp.path().join("live.link");
        std::os::windows::fs::symlink_file(&target, &live).unwrap();
        let live_meta = fs::symlink_metadata(&live).unwrap();
        assert!(super::lost_metadata(&live, &live_meta).unwrap().is_empty());
    }
}
