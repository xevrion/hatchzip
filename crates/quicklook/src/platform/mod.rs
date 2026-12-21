//! Everything that differs between systems. Only macOS has Quick Look; the
//! crate builds elsewhere so the workspace's checks and the page's tests
//! run on every system. Nothing outside this module uses `cfg(target_os)`.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(target_os = "macos"))]
mod other;
#[cfg(not(target_os = "macos"))]
pub use other::*;
