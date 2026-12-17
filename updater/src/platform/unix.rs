//! What macOS and Linux do the same way.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Whether the process is gone within `timeout`. `apply` is not the app's
/// parent (the app started `install`, which started `apply` and exited),
/// so the app's exit is seen as the pid no longer existing.
pub fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    let start = Instant::now();
    loop {
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// In a session of its own, so neither the app quitting nor its terminal
/// closing ends it.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<std::process::Child> {
    command.process_group(0).spawn()
}

/// The work folder is made by `tempfile` (mode 0700) under this user's
/// temporary folder, so nobody else can write to the file; Unix has no
/// share mode to deny writes with.
pub fn open_unwritable(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Only Windows has it.
pub fn msiexec() -> PathBuf {
    PathBuf::from("msiexec")
}
