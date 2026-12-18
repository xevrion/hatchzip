//! What differs per system. Each system's file provides the same items:
//! which downloads it installs, the checks before and after the download,
//! putting the new version in place, and the process handling `apply`
//! needs. Windows installs the setup and the MSI, macOS the dmg; the others
//! install nothing yet, and the app opens the release page there.

#[cfg(unix)]
mod unix;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(all(unix, not(target_os = "macos")))]
mod other;
#[cfg(all(unix, not(target_os = "macos")))]
pub use other::*;

/// A file's Authenticode signature, where the system has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    Valid,
    Unsigned,
    /// Signed, but Windows does not trust it: the HRESULT it gave.
    Invalid(i32),
}
