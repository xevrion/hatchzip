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
/// closing ends it, and with nothing open but its standard streams: a
/// descriptor the app inherited without close-on-exec, such as an AppImage
/// runtime's, would otherwise keep what it belongs to alive as long as
/// `apply` runs. They are marked close-on-exec rather than closed, so the
/// pipe std reports a failed exec through stays open until the exec, and a
/// program that can't start is an error here, not a silent exit.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<std::process::Child> {
    // SAFETY: sysconf before the fork; after it, only fcntl, which is
    // async-signal-safe, on numbers this process may not even have open.
    let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let max = libc::c_int::try_from(max)
        .unwrap_or(65_536)
        .clamp(256, 65_536);
    unsafe {
        command.pre_exec(move || {
            for fd in 3..max {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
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

#[cfg(test)]
mod tests {
    /// A descriptor open without close-on-exec stays out of the child,
    /// where a plain start would pass it on.
    #[test]
    fn a_detached_program_gets_only_its_standard_streams() {
        let tmp = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(tmp.path().join("held")).unwrap();
        // A copy without close-on-exec, as a runtime's pipe has, at a number
        // well above any the shell or ls open for themselves (a runtime's
        // is 1023), so a number they reuse can't be mistaken for it.
        let fd = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&file), libc::F_DUPFD, 200) };
        assert!(fd >= 200);
        let open_in_child = |detached: bool, name: &str| {
            let out = tmp.path().join(name);
            let mut command = std::process::Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!("ls /dev/fd > {}", out.display()));
            let mut child = if detached {
                super::spawn_detached(&mut command).unwrap()
            } else {
                command.spawn().unwrap()
            };
            child.wait().unwrap();
            std::fs::read_to_string(&out)
                .unwrap()
                .lines()
                .filter_map(|l| l.trim().parse::<i32>().ok())
                .collect::<Vec<_>>()
        };
        let plain = open_in_child(false, "plain");
        let detached = open_in_child(true, "detached");
        unsafe { libc::close(fd) };
        assert!(plain.contains(&fd), "the test's descriptor: {plain:?}");
        assert!(!detached.contains(&fd), "{detached:?}");
    }

    /// A program that can't be started is an error, as with a plain start:
    /// missing, or not executable (a temporary folder mounted noexec looks
    /// the same to exec).
    #[test]
    fn a_program_that_cannot_start_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        assert!(super::spawn_detached(&mut std::process::Command::new(&missing)).is_err());
        let plain_file = tmp.path().join("not-a-program");
        std::fs::write(&plain_file, b"#!/bin/sh\nexit 0\n").unwrap();
        assert!(super::spawn_detached(&mut std::process::Command::new(&plain_file)).is_err());
    }
}
