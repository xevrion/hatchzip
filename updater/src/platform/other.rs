//! Systems the updater does not install on yet: Linux until the AppImage
//! is handled.

use std::path::{Path, PathBuf};

use crate::install::Kind;

pub use super::unix::{msiexec, open_unwritable, spawn_detached, wait_for_exit};

pub fn supports(_kind: Kind) -> bool {
    false
}

pub fn preflight(_kind: Kind, _relaunch: &Path) -> Result<(), String> {
    Err("this system can't install updates from HatchZip yet".into())
}

pub fn stage(_kind: Kind, _download: &Path, _work: &Path) -> Result<(PathBuf, String), String> {
    Err("this system can't install updates from HatchZip yet".into())
}

pub fn prepare(_kind: Kind, _staged: &Path, _relaunch: &Path) -> Result<PathBuf, String> {
    Err("this system can't install updates from HatchZip yet".into())
}

pub fn discard(_prepared: &Path) {}

pub fn put_in_place(
    _kind: Kind,
    _prepared: &Path,
    _relaunch: &Path,
) -> Result<Option<String>, String> {
    Err("this system can't install updates from HatchZip yet".into())
}

pub fn relaunch(program: &Path) {
    let _ = std::process::Command::new(program).spawn();
}

pub fn running_from(_dir: &Path, _except: &[u32]) -> Vec<PathBuf> {
    Vec::new()
}

pub fn state_dir() -> PathBuf {
    std::env::temp_dir().join("hatchzip-updater")
}
