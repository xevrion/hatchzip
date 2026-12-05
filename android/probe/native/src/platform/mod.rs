//! What differs between Linux-family kernels (Linux and Android) and the
//! other Unix systems the probe's own tests run on. As in `hatchzip-core`,
//! this module is the only place with a `cfg` on the operating system, and
//! each file provides the same items.

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::*;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod other;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub use other::*;

/// Free space and identity of the filesystem a descriptor is on.
pub struct Space {
    /// The filesystem's magic number, where the system reports one.
    pub magic: Option<u64>,
    pub fsid: String,
    pub block_size: u64,
    pub fragment_size: u64,
    pub blocks: u64,
    pub blocks_free: u64,
    /// Blocks an unprivileged process may use: what an extractor plans with.
    pub blocks_available: u64,
    pub name_max: u64,
}

/// The mount a path is on, from the process's own view of the mount table.
pub struct Mount {
    pub point: String,
    pub fs: String,
    pub source: String,
    pub device: String,
    pub options: String,
}
