//! Linux: the AppImage. The new AppImage is checked, copied next to the
//! one that runs, checked again there, and renamed over it once the app
//! has quit, so the file is the old version or the new one, never a mix.
//! The person's own file name is kept. Packages (deb, rpm, Flatpak, Snap,
//! the AUR) are updated by their package manager and carry no helper.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::install::Kind;

pub use super::unix::{msiexec, open_unwritable, spawn_detached, wait_for_exit};

pub fn supports(kind: Kind) -> bool {
    kind == Kind::AppImage
}

/// Refused before anything is downloaded: the app must name the AppImage
/// file it runs from (not a path inside its temporary mount), in a folder
/// this user can write to.
pub fn preflight(_kind: Kind, relaunch: &Path) -> Result<(), String> {
    let is_appimage = relaunch
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".appimage"));
    if !is_appimage || !relaunch.is_file() {
        return Err(format!(
            "{} is not an AppImage file, so it can't be replaced",
            relaunch.display()
        ));
    }
    let parent = relaunch
        .parent()
        .ok_or_else(|| format!("{} is not in a folder", relaunch.display()))?;
    remove_stale_copies(parent);
    tempfile::Builder::new()
        .prefix(".hatchzip-update-check-")
        .tempdir_in(parent)
        .map(drop)
        .map_err(|e| {
            format!(
                "HatchZip can't replace itself in {}: {e}. Download the new version from the release page instead.",
                parent.display()
            )
        })
}

/// Copies an earlier install left next to the AppImage when it stopped
/// before the rename (a power cut, a killed helper).
fn remove_stale_copies(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".HatchZip-update-") && name.ends_with(".AppImage") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// An AppImage of type 2: an ELF program with `AI` and 2 at byte 8.
fn looks_like_appimage(file: &Path) -> Result<(), String> {
    let mut head = [0u8; 11];
    File::open(file)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| format!("could not read {}: {e}", file.display()))?;
    if &head[..4] != b"\x7fELF" || &head[8..11] != b"AI\x02" {
        return Err(format!("{} is not an AppImage", file.display()));
    }
    Ok(())
}

/// The download was checked against the release key already; here it is
/// only checked to be an AppImage. It stays in the work folder until
/// `apply` copies it next to the installed one.
pub fn stage(_kind: Kind, download: &Path, _work: &Path) -> Result<(PathBuf, String), String> {
    looks_like_appimage(download)?;
    Ok((download.to_owned(), "release key".into()))
}

/// Copies the AppImage next to the installed one (a rename can't cross
/// file systems), executable, and checks the copy's SHA-256 against the
/// one the release key signed.
pub fn prepare(
    _kind: Kind,
    staged: &Path,
    relaunch: &Path,
    sha256: Option<&str>,
) -> Result<PathBuf, String> {
    let sha256 = sha256.ok_or("an AppImage is installed only with its SHA-256")?;
    let parent = relaunch
        .parent()
        .ok_or_else(|| format!("{} is not in a folder", relaunch.display()))?;
    let incoming = parent.join(format!(".HatchZip-update-{}.AppImage", std::process::id()));
    let _ = fs::remove_file(&incoming);
    // The installed file's permissions, which the person may have set; at
    // least executable.
    let mode = fs::metadata(relaunch)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o755)
        | 0o100;
    let checked = copy_executable(staged, &incoming, mode).and_then(|()| {
        let bytes = fs::read(&incoming)
            .map_err(|e| format!("could not read {}: {e}", incoming.display()))?;
        if crate::fetch::sha256_hex(&bytes) != sha256 {
            return Err(format!("{} changed after it was checked", staged.display()));
        }
        looks_like_appimage(&incoming)
    });
    if let Err(e) = checked {
        discard(&incoming);
        return Err(e);
    }
    Ok(incoming)
}

fn copy_executable(from: &Path, to: &Path, mode: u32) -> Result<(), String> {
    let mut source =
        File::open(from).map_err(|e| format!("could not read {}: {e}", from.display()))?;
    let mut target = File::options()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("could not create {}: {e}", to.display()))?;
    std::io::copy(&mut source, &mut target)
        .and_then(|_| target.set_permissions(fs::Permissions::from_mode(mode)))
        .and_then(|()| target.sync_all())
        .map_err(|e| format!("could not write {}: {e}", to.display()))
}

pub fn discard(prepared: &Path) {
    let _ = fs::remove_file(prepared);
}

/// Renames the prepared copy over the installed AppImage: one step on the
/// same file system, so the file is the old version or the new one.
pub fn put_in_place(
    _kind: Kind,
    prepared: &Path,
    relaunch: &Path,
) -> Result<Option<String>, String> {
    fs::rename(prepared, relaunch).map_err(|e| {
        discard(prepared);
        format!(
            "could not put the new AppImage in place of {}: {e}",
            relaunch.display()
        )
    })?;
    // The rename is in the folder's entries; flushed, it survives a crash.
    if let Some(dir) = relaunch.parent() {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(None)
}

/// Starts the AppImage again, without the variables the old one's runtime
/// set, which would point at its mount, now gone.
pub fn relaunch(program: &Path) {
    let mut app = Command::new(program);
    for var in ["APPDIR", "APPIMAGE", "ARGV0", "OWD"] {
        app.env_remove(var);
    }
    if let Some(dir) = program.parent() {
        app.current_dir(dir);
    }
    let _ = app.process_group(0).spawn();
}

/// The processes of this AppImage, other than `except`: every program
/// running from its mount. The AppImage runtime gives a program it starts
/// two variables, `APPIMAGE` (the AppImage file) and `APPDIR` (the mount,
/// or the folder it was extracted to), and such a program's own file lies
/// under `APPDIR`. Both are checked, as other programs the app started,
/// such as the browser, inherit the variables but run from elsewhere.
///
/// The runtime itself is not counted. In FUSE mode it forks a process
/// that serves the mount and outlives the app by a moment, with neither
/// variable, while the original process becomes the app; extracted, it
/// waits for the app to end and then removes the folder. Either way the
/// app is what holds the install, and only this user's processes, which
/// an AppImage of this user's runs as, can be read.
pub fn running_from_install(program: &Path, except: &[u32]) -> Vec<PathBuf> {
    let target = program
        .canonicalize()
        .unwrap_or_else(|_| program.to_owned());
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if except.contains(&pid) {
            continue;
        }
        let Some(exe) = exe_of(pid) else { continue };
        let Ok(env) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        if from_mount_of(&target, &exe, &env) {
            found.push(exe);
        }
    }
    found
}

/// Whether a process with program `exe` and environment `env` (as
/// `/proc/<pid>/environ` holds it) runs from the mount of `target`.
fn from_mount_of(target: &Path, exe: &Path, env: &[u8]) -> bool {
    let var = |name: &[u8]| {
        env.split(|&b| b == 0)
            .find_map(|v| v.strip_prefix(name)?.strip_prefix(b"="))
            .map(|v| PathBuf::from(std::ffi::OsStr::from_bytes(v)))
    };
    let (Some(appimage), Some(appdir)) = (var(b"APPIMAGE"), var(b"APPDIR")) else {
        return false;
    };
    let appimage = appimage.canonicalize().unwrap_or(appimage);
    // The kernel reports the program's resolved path.
    let appdir = appdir.canonicalize().unwrap_or(appdir);
    appimage == target && appdir.is_absolute() && exe.starts_with(&appdir)
}

fn exe_of(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Where the work folders go: in the updater's state folder, not `/tmp`,
/// which is often mounted noexec, so the copy of the helper there could
/// not start and no update could install.
pub fn work_parent() -> PathBuf {
    state_dir().join("work")
}

/// `$XDG_STATE_HOME/hatchzip/updater`, or `~/.local/state/hatchzip/updater`.
pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("hatchzip")
        .join("updater")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use crate::install::Kind;

    fn fake_appimage(at: &Path, body: &[u8]) {
        let mut bytes = b"\x7fELF\x02\x01\x01\x00AI\x02".to_vec();
        bytes.extend_from_slice(body);
        std::fs::write(at, bytes).unwrap();
    }

    #[test]
    fn only_an_appimage_is_staged() {
        let tmp = tempfile::tempdir().unwrap();
        let good = tmp.path().join("HatchZip-x86_64.AppImage");
        fake_appimage(&good, b"new");
        assert!(super::stage(Kind::AppImage, &good, tmp.path()).is_ok());
        let elf = tmp.path().join("plain");
        std::fs::write(&elf, b"\x7fELF\x02\x01\x01\x00\x00\x00\x00rest").unwrap();
        assert!(super::stage(Kind::AppImage, &elf, tmp.path()).is_err());
    }

    #[test]
    fn replaces_the_appimage_in_one_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let apps = tmp.path().join("Applications");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&apps).unwrap();
        let staged = work.join("HatchZip-x86_64.AppImage");
        fake_appimage(&staged, b"0.2.1");
        let sha = crate::fetch::sha256_hex(&std::fs::read(&staged).unwrap());
        // The person's own name for the file is kept.
        let installed = apps.join("HatchZip-0.2.0.AppImage");
        fake_appimage(&installed, b"0.2.0");
        // The person's permissions are kept: here, executable by the owner
        // only.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A copy an earlier install left behind is cleared up.
        std::fs::write(apps.join(".HatchZip-update-1.AppImage"), b"old").unwrap();
        super::preflight(Kind::AppImage, &installed).unwrap();

        // A copy that doesn't match the signed hash is refused and removed.
        assert!(
            super::prepare(Kind::AppImage, &staged, &installed, Some(&"0".repeat(64))).is_err()
        );
        assert_eq!(std::fs::read_dir(&apps).unwrap().count(), 1);

        let prepared = super::prepare(Kind::AppImage, &staged, &installed, Some(&sha)).unwrap();
        super::put_in_place(Kind::AppImage, &prepared, &installed).unwrap();
        assert_eq!(
            std::fs::read(&installed).unwrap(),
            std::fs::read(&staged).unwrap()
        );
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::read_dir(&apps).unwrap().count(), 1);
    }

    #[test]
    fn a_path_inside_the_mount_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let gui = tmp.path().join("hatchzip-gui");
        std::fs::write(&gui, b"x").unwrap();
        assert!(super::preflight(Kind::AppImage, &gui).is_err());
    }

    /// Starts a program this test just copied. While another test thread
    /// forks, the child holds the copy's write handle until its exec, and
    /// Linux refuses to run a file open for writing (ETXTBSY); it passes
    /// in a moment.
    fn spawn_copy(command: &mut Command) -> std::process::Child {
        for _ in 0..50 {
            match command.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result.unwrap(),
            }
        }
        panic!("the copied program stayed busy");
    }

    #[test]
    fn what_counts_as_running_from_the_mount() {
        let target = Path::new("/home/a/Applications/HatchZip.AppImage");
        let env = |appimage: &str, appdir: &str| {
            format!("HOME=/home/a\0APPIMAGE={appimage}\0APPDIR={appdir}\0").into_bytes()
        };
        let mount = "/tmp/.mount_HatchZabc";
        let app = Path::new("/tmp/.mount_HatchZabc/usr/bin/hatchzip-gui");
        assert!(super::from_mount_of(
            target,
            app,
            &env(target.to_str().unwrap(), mount)
        ));
        // The browser the app opened: same variables, its own program.
        let browser = Path::new("/usr/lib/firefox/firefox");
        assert!(!super::from_mount_of(
            target,
            browser,
            &env(target.to_str().unwrap(), mount)
        ));
        // Another AppImage's app, and a process with no variables at all,
        // such as the runtime's mount process.
        assert!(!super::from_mount_of(
            target,
            app,
            &env("/home/a/Other.AppImage", mount)
        ));
        assert!(!super::from_mount_of(target, target, b"HOME=/home/a\0"));
    }

    /// Processes as the runtime leaves them: the app, under the mount with
    /// both variables; a program it started elsewhere with them inherited;
    /// and the mount process, whose program is the AppImage, with neither.
    #[test]
    fn finds_what_runs_from_the_appimage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let appimage = dir.join("HatchZip.AppImage");
        std::fs::copy("/bin/sleep", &appimage).unwrap();
        let mount = dir.join(".mount_HatchZ");
        std::fs::create_dir_all(mount.join("usr/bin")).unwrap();
        let gui = mount.join("usr/bin/hatchzip-gui");
        std::fs::copy("/bin/sleep", &gui).unwrap();
        let elsewhere = dir.join("browser");
        std::fs::copy("/bin/sleep", &elsewhere).unwrap();
        let me = std::process::id();

        let spawn = |program: &Path, vars: bool| {
            let mut c = Command::new(program);
            c.arg("30").stdout(Stdio::null());
            if vars {
                c.env("APPIMAGE", &appimage).env("APPDIR", &mount);
            }
            spawn_copy(&mut c)
        };
        let mut daemon = spawn(&appimage, false);
        let mut browser = spawn(&elsewhere, true);
        assert!(super::running_from_install(&appimage, &[me]).is_empty());
        let mut app = spawn(&gui, true);
        assert_eq!(
            super::running_from_install(&appimage, &[me]),
            std::slice::from_ref(&gui)
        );
        assert!(super::running_from_install(&appimage, &[me, app.id()]).is_empty());
        for child in [&mut daemon, &mut browser, &mut app] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    /// With a real AppImage made with the release's runtime, which CI builds
    /// and names in HATCHZIP_TEST_APPIMAGE: its AppRun runs `sleep`. In
    /// FUSE mode, the only one CI runs, the original process becomes the
    /// app and the runtime's mount process must not count.
    #[test]
    #[ignore = "needs an AppImage built with the release runtime; CI provides one"]
    fn a_real_appimage() {
        let appimage = std::path::PathBuf::from(
            std::env::var_os("HATCHZIP_TEST_APPIMAGE").expect("HATCHZIP_TEST_APPIMAGE"),
        )
        .canonicalize()
        .unwrap();
        let me = std::process::id();
        let mut app = Command::new(&appimage).arg("30").spawn().unwrap();
        // The runtime mounts, then becomes the app.
        let start = std::time::Instant::now();
        let mut found = Vec::new();
        while found.is_empty() && start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(200));
            found = super::running_from_install(&appimage, &[me]);
        }
        eprintln!("running from {}: {found:?}", appimage.display());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            super::running_from_install(&appimage, &[me, app.id()]).is_empty(),
            "something but the app counted"
        );
        app.kill().unwrap();
        app.wait().unwrap();
        assert!(super::running_from_install(&appimage, &[me]).is_empty());
    }
}
