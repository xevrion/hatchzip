//! Systems the updater does not install on yet.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::Trust;

pub const INSTALLS: bool = false;

pub fn authenticode(_path: &Path) -> Trust {
    Trust::Unsigned
}

pub fn wait_for_exit(_pid: u32, _timeout: Duration) -> bool {
    false
}

pub fn running_from(_dir: &Path, _except: &[u32]) -> Vec<PathBuf> {
    Vec::new()
}

pub fn spawn_detached(command: &mut Command) -> std::io::Result<std::process::Child> {
    command.spawn()
}

pub fn state_dir() -> PathBuf {
    std::env::temp_dir().join("hatchzip-updater")
}

pub fn open_unwritable(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

pub fn msiexec() -> PathBuf {
    PathBuf::from("msiexec")
}
