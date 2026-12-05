//! Everything that differs between operating systems. Each file provides the
//! same items; nothing outside this module may use `cfg(target_os)`.

use std::path::Path;

#[cfg(unix)]
mod unix;
#[cfg(all(test, unix))]
pub use unix::link_folder;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(windows))]
pub use fs4::available_space;

/// `s` in the system's legacy code page (the "ANSI" one on Windows), or
/// `None` when that is the same as UTF-8 or some character has no exact
/// form there. 7-Zip on Windows decrypts ZIP entries with a password in it.
#[cfg(not(windows))]
pub fn ansi_bytes(_s: &str) -> Option<Vec<u8>> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("HatchZip has no platform module for this system yet; add one in src/platform/");

/// What tells whether a file is still the one that was read: its size, its
/// modification and change times, and which file on which volume it is.
/// Pack compares it before it removes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub size: u64,
    /// Seconds and nanoseconds from 1970 on Unix; 100 ns ticks since 1601
    /// and zero on Windows. Only ever compared with another one made here.
    pub mtime: (i64, u32),
    /// The time of the last change to the file or its attributes.
    pub ctime: (i64, u32),
    /// The inode number, or the file ID on Windows.
    pub file: u64,
    /// The device, or the volume's serial number on Windows.
    pub volume: u64,
}

/// An absolute environment variable as a path. Relative values are ignored,
/// so a crafted variable cannot send profile state into the archive's folder.
pub fn absolute_env(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name)
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Path bytes for record hashing and comparison; folds case only when the folder ignores it.
pub fn path_key(path: &Path) -> Vec<u8> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(crate::fsutil::existing_ancestor)
        .unwrap_or_else(|| crate::fsutil::existing_ancestor(path));
    path_key_with(path, ignores_case(&dir))
}

fn path_key_with(path: &Path, fold: bool) -> Vec<u8> {
    if fold {
        path.to_string_lossy().to_lowercase().into_bytes()
    } else {
        path.as_os_str().as_encoded_bytes().to_vec()
    }
}

/// The overlap is what the next punch steps back to free the block the last
/// one kept, so it can never exceed the margin the space estimate reserves.
#[cfg(test)]
mod punch_tests {
    #[test]
    fn the_overlap_fits_inside_the_margin() {
        let dir = std::env::temp_dir();
        let margin = super::punch_margin(&dir);
        let overlap = super::punch_overlap(&dir);
        assert!(overlap > 0, "the overlap is {overlap}");
        assert!(overlap <= margin, "overlap {overlap} > margin {margin}");
    }

    #[test]
    fn path_key_folds_only_when_asked() {
        let p = super::Path::new("/tmp/Game.zip");
        assert_eq!(super::path_key_with(p, true), b"/tmp/game.zip");
        assert_eq!(super::path_key_with(p, false), b"/tmp/Game.zip");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// Every filesystem a Linux test run lands on (ext4, XFS, btrfs, tmpfs)
    /// can punch holes, so a probe that says otherwise is broken.
    #[test]
    fn linux_temp_dirs_can_punch() {
        assert!(crate::fsutil::can_punch(&std::env::temp_dir()));
    }

    /// CI runs on ext4, so there a no would be a bug, and the tests that
    /// extract names that differ only in case would quietly test the refusal
    /// instead. A build root on overlayfs or ZFS is rightly unknown.
    #[test]
    fn ci_temp_dirs_keep_case_apart() {
        if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some() {
            assert!(super::case_sensitive(&std::env::temp_dir()));
            assert!(!super::ignores_case(&std::env::temp_dir()));
        }
    }
}
