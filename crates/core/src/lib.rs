//! The engine behind HatchZip: extracts ZIP, 7z, tar, `.tar.gz` and RAR archives,
//! split or not, while truncating the archive behind itself (or, for a
//! `.tar.gz`, punching out what it has decoded), so the disk only ever has to
//! hold about the output.
//!
//! RAR needs the `rar` feature, which compiles UnRAR's C++ source under its
//! own license (`LICENSE-UNRAR`); without it, RAR archives are refused before
//! anything is touched.
//!
//! Front ends start in [`session`]: locate an archive, open it (fresh or
//! half-extracted), get a [`session::SpacePlan`], then hand a [`engine::Run`]
//! the job. [`restore`] turns a half-extracted archive back into a normal
//! one instead. [`pack`] goes the other way, a folder into a new ZIP.
//! [`listing`] checks an archive known only from its index, before it is
//! on disk.

pub mod archive;
mod chosen;
pub mod convert;
mod download_mark;
pub mod engine;
pub mod extracted;
mod folders;
mod fsutil;
pub mod journal;
pub mod listing;
mod ownership;
pub mod pack;
mod platform;
pub mod renames;
pub mod replace;
pub mod restore;
pub mod salvage;
#[cfg(feature = "keychain")]
pub mod saved;
pub mod session;
mod sfv;
pub mod sha256;
mod sparse;
pub mod stream;
pub mod support;
pub mod writers;

pub use engine::human;
/// The unit the disk holding a path allocates files in, which the space
/// plan rounds every file up to. Public for the command line's tests only.
#[doc(hidden)]
pub use fsutil::{Alloc, allocation_unit};
pub use listing::one_line;
/// A path as people should read it: without the `\\?\` prefix Windows paths
/// carry inside the engine.
pub use platform::shown_path;
/// Used by the desktop history to recognize a paused archive on disk.
pub use platform::{Identity as FileIdentity, meta_identity};
