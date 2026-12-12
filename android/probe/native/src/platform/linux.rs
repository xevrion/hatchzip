//! Linux and Android.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use super::{Mount, Space};
use crate::sys;

pub const CAN_PUNCH: bool = true;

/// Frees a range in the middle of a file without changing its length.
pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let too_big = || io::Error::from_raw_os_error(libc::EFBIG);
    let offset = libc::off64_t::try_from(offset).map_err(|_| too_big())?;
    let len = libc::off64_t::try_from(len).map_err(|_| too_big())?;
    // `fallocate64`, since plain `fallocate` takes a 32-bit offset on
    // armeabi-v7a.
    // SAFETY: the descriptor is open for as long as `file` is borrowed.
    sys::check(unsafe {
        libc::fallocate64(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            offset,
            len,
        )
    })
}

/// One flush for the whole filesystem a descriptor is on: what the engine
/// does per batch on Linux. Through FUSE it may not reach the disk below.
pub fn syncfs(file: &File) -> io::Result<()> {
    // SAFETY: the descriptor is open for as long as `file` is borrowed.
    sys::check(unsafe { libc::syncfs(file.as_raw_fd()) })
}

/// `fstatfs`, not `fstatvfs`: it also gives the filesystem's magic number
/// (FUSE or the filesystem below it), both halves of the id, and its fields
/// are 64 bits wide on 32-bit Android too. bionic builds `statvfs` from the
/// same call, so the free-space figures are the ones `statvfs` reports.
// The field types differ between Linux, 32-bit and 64-bit Android.
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
pub fn space(file: &File) -> io::Result<Space> {
    // SAFETY: `fstatfs` fills the struct; all-zero is a valid value for it.
    let st = unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        sys::check(libc::fstatfs(file.as_raw_fd(), &mut st))?;
        st
    };
    // The id is two C ints on both systems, in a struct libc keeps private.
    // SAFETY: the field is exactly that large and plain data.
    let id: [libc::c_int; 2] = unsafe { std::mem::transmute_copy(&st.f_fsid) };
    let block_size = st.f_bsize as u64;
    let fragment_size = match st.f_frsize as u64 {
        0 => block_size,
        size => size,
    };
    Ok(Space {
        magic: Some(st.f_type as u64 & 0xffff_ffff),
        fsid: format!("{:08x}:{:08x}", id[0] as u32, id[1] as u32),
        block_size,
        fragment_size,
        blocks: st.f_blocks as u64,
        blocks_free: st.f_bfree as u64,
        blocks_available: st.f_bavail as u64,
        name_max: st.f_namelen as u64,
    })
}

/// The path that reopens an open descriptor.
pub fn fd_path(fd: RawFd) -> Option<PathBuf> {
    Some(PathBuf::from(format!("/proc/self/fd/{fd}")))
}

/// Changes on every boot, so two result files show whether a reboot really
/// happened between them. Not readable from every process.
pub fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned())
}

/// The longest mount point that contains `path`; the last one listed wins,
/// since a later mount covers an earlier one at the same place.
pub fn mount_of(path: &Path) -> Option<Mount> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let mut best: Option<Mount> = None;
    for line in table.lines() {
        let Some(mount) = parse_mount(line) else {
            continue;
        };
        if !path.starts_with(&mount.point) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|b| mount.point.len() >= b.point.len())
        {
            best = Some(mount);
        }
    }
    best
}

/// One line of `/proc/self/mountinfo`:
/// `36 35 98:0 /root /mount/point rw,noatime shared:1 - ext4 /dev/sda1 rw`.
fn parse_mount(line: &str) -> Option<Mount> {
    let (left, right) = line.split_once(" - ")?;
    let mut left = left.split(' ');
    let device = left.nth(2)?;
    let point = left.nth(1)?;
    let options = left.next()?;
    let mut right = right.split(' ');
    let fs = right.next()?;
    let source = right.next()?;
    let super_options = right.next().unwrap_or("");
    Some(Mount {
        point: unescape(point),
        fs: fs.to_owned(),
        source: unescape(source),
        device: device.to_owned(),
        options: format!("{options};{super_options}"),
    })
}

/// The kernel writes spaces, tabs, line breaks and backslashes in a mount
/// path as a backslash and three octal digits.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes.get(i + 1..i + 4).and_then(|digits| {
            let digits = std::str::from_utf8(digits).ok()?;
            u8::from_str_radix(digits, 8).ok()
        });
        match octal {
            Some(byte) if bytes[i] == b'\\' => {
                out.push(byte);
                i += 4;
            }
            _ => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_line_is_read() {
        let line = "98 92 0:71 / /storage/emulated rw,nosuid,nodev,noexec,noatime master:30 - fuse /dev/fuse rw,lazytime,user_id=0,group_id=0,allow_other";
        let mount = parse_mount(line).unwrap();
        assert_eq!(mount.point, "/storage/emulated");
        assert_eq!(mount.fs, "fuse");
        assert_eq!(mount.source, "/dev/fuse");
        assert_eq!(mount.device, "0:71");
        assert!(mount.options.starts_with("rw,nosuid"));
        assert!(mount.options.ends_with("allow_other"));
    }

    #[test]
    fn a_mount_line_without_optional_fields_is_read() {
        let mount = parse_mount("21 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw").unwrap();
        assert_eq!(mount.point, "/");
        assert_eq!(mount.fs, "ext4");
    }

    #[test]
    fn octal_escapes_in_a_mount_point() {
        assert_eq!(unescape("/mnt/my\\040disk"), "/mnt/my disk");
        assert_eq!(unescape("/mnt/back\\134slash"), "/mnt/back\\slash");
        assert_eq!(unescape("/plain"), "/plain");
        assert_eq!(unescape("/odd\\9"), "/odd\\9");
    }

    #[test]
    fn the_root_mount_is_found() {
        let mount = mount_of(Path::new("/")).expect("a mount table");
        assert_eq!(mount.point, "/");
    }
}
