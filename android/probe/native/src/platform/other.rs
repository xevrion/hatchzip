//! Other Unix systems (macOS). The probe measures Android; this exists so
//! its plumbing can be built and unit-tested on a developer's machine. The
//! checks that need a Linux kernel report themselves as skipped.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use super::{Mount, Space};
use crate::sys;

pub const CAN_PUNCH: bool = false;

pub fn punch_hole(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
}

pub fn syncfs(_file: &File) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

// The field types differ between systems.
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
pub fn space(file: &File) -> io::Result<Space> {
    // SAFETY: `fstatvfs` fills the struct; all-zero is a valid value for it.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        sys::check(libc::fstatvfs(file.as_raw_fd(), &mut st))?;
        st
    };
    Ok(Space {
        magic: None,
        fsid: format!("{:016x}", st.f_fsid as u64),
        block_size: st.f_bsize as u64,
        fragment_size: st.f_frsize as u64,
        blocks: st.f_blocks as u64,
        blocks_free: st.f_bfree as u64,
        blocks_available: st.f_bavail as u64,
        name_max: st.f_namemax as u64,
    })
}

pub fn fd_path(_fd: RawFd) -> Option<PathBuf> {
    None
}

pub fn boot_id() -> Option<String> {
    None
}

pub fn mount_of(_path: &Path) -> Option<Mount> {
    None
}
