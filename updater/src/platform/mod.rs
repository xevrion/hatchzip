//! What differs per system. Only Windows installs updates so far; the
//! others report that they can't, and the app opens the release page.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
pub use other::*;

/// A file's Authenticode signature, where the system has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    Valid,
    Unsigned,
    /// Signed, but Windows does not trust it: the HRESULT it gave.
    Invalid(i32),
}
