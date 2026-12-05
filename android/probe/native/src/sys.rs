//! Calls that are the same on every Unix the probe builds for.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// The names of the error numbers the checks are likely to meet. The numbers
/// differ between Linux and macOS, so a result file carries both.
pub fn errno_name(code: i32) -> &'static str {
    const NAMES: &[(i32, &str)] = &[
        (libc::EPERM, "EPERM"),
        (libc::ENOENT, "ENOENT"),
        (libc::EIO, "EIO"),
        (libc::EBADF, "EBADF"),
        (libc::EAGAIN, "EAGAIN"),
        (libc::EWOULDBLOCK, "EWOULDBLOCK"),
        (libc::EACCES, "EACCES"),
        (libc::EBUSY, "EBUSY"),
        (libc::EEXIST, "EEXIST"),
        (libc::EXDEV, "EXDEV"),
        (libc::ENOTDIR, "ENOTDIR"),
        (libc::EISDIR, "EISDIR"),
        (libc::EINVAL, "EINVAL"),
        (libc::EFBIG, "EFBIG"),
        (libc::ENOSPC, "ENOSPC"),
        (libc::ESPIPE, "ESPIPE"),
        (libc::EROFS, "EROFS"),
        (libc::EMLINK, "EMLINK"),
        (libc::ENAMETOOLONG, "ENAMETOOLONG"),
        (libc::ENOSYS, "ENOSYS"),
        (libc::ENOTEMPTY, "ENOTEMPTY"),
        (libc::ELOOP, "ELOOP"),
        (libc::EOVERFLOW, "EOVERFLOW"),
        (libc::EOPNOTSUPP, "EOPNOTSUPP"),
        (libc::ENOTSUP, "ENOTSUP"),
        (libc::EDQUOT, "EDQUOT"),
        (libc::ETXTBSY, "ETXTBSY"),
    ];
    NAMES
        .iter()
        .find(|(number, _)| *number == code)
        .map_or("", |(_, name)| name)
}

pub fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `flock`, called directly: Rust's `File::try_lock` reports "unsupported"
/// on Android, and the question is what the kernel says.
pub fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    // SAFETY: the descriptor is open for as long as `file` is borrowed.
    check(unsafe { libc::flock(file.as_raw_fd(), operation) })
}

/// The flags the descriptor was opened with (`fcntl(F_GETFL)`).
pub fn open_flags(file: &File) -> io::Result<libc::c_int> {
    // SAFETY: as above; F_GETFL takes no third argument.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    check(flags).map(|()| flags)
}

pub fn kernel_release() -> String {
    // SAFETY: `uname` fills the struct it is given; every field is a
    // NUL-terminated array.
    unsafe {
        let mut name: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut name) != 0 {
            return String::new();
        }
        std::ffi::CStr::from_ptr(name.release.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

pub fn page_size() -> u64 {
    // SAFETY: no pointers involved.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size).unwrap_or(0)
}

pub fn uid() -> u64 {
    // SAFETY: no pointers involved, cannot fail.
    u64::from(unsafe { libc::getuid() })
}
