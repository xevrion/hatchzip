//! Linux: the AppImage. The new AppImage is checked, copied next to the
//! one that runs, checked again there, and renamed over it once the app
//! has quit, so the file is the old version or the new one, never a mix.
//! The person's own file name is kept. Packages (deb, rpm, Flatpak, Snap,
//! the AUR) are updated by their package manager and carry no helper.

use std::fs::{self, File};
use std::io::Read;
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
    let checked = copy_executable(staged, &incoming).and_then(|()| {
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

fn copy_executable(from: &Path, to: &Path) -> Result<(), String> {
    let mut source =
        File::open(from).map_err(|e| format!("could not read {}: {e}", from.display()))?;
    let mut target = File::options()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("could not create {}: {e}", to.display()))?;
    std::io::copy(&mut source, &mut target)
        .and_then(|_| target.set_permissions(fs::Permissions::from_mode(0o755)))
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

/// The processes of this AppImage, other than `except`: its runtime, whose
/// program is the AppImage file itself, and everything started from its
/// mount, which the runtime gives the file's path in `APPIMAGE`. The
/// runtime of a process in `except` is left out too: it lives as long as
/// the app it started. Only this user's processes can be read, which is
/// all an AppImage of this user's runs as.
pub fn running_from_install(program: &Path, except: &[u32]) -> Vec<PathBuf> {
    let target = program
        .canonicalize()
        .unwrap_or_else(|_| program.to_owned());
    let mut skip: Vec<u32> = except.to_vec();
    for &pid in except {
        if let Some(parent) = parent_of(pid)
            && exe_of(parent).as_deref() == Some(target.as_path())
        {
            skip.push(parent);
        }
    }
    let wanted = {
        let mut v = b"APPIMAGE=".to_vec();
        v.extend_from_slice(target.as_os_str().as_encoded_bytes());
        v
    };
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
        if skip.contains(&pid) {
            continue;
        }
        let Some(exe) = exe_of(pid) else { continue };
        let from_mount = fs::read(entry.path().join("environ"))
            .is_ok_and(|env| env.split(|&b| b == 0).any(|var| var == wanted.as_slice()));
        if exe == target || from_mount {
            found.push(exe);
        }
    }
    found
}

fn exe_of(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// The parent process, from `/proc/<pid>/stat`: the field after the
/// command name, which is in parentheses and may hold anything.
fn parent_of(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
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
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o755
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

    /// The AppImage's runtime (its program is the AppImage), a program
    /// started from its mount (it has `APPIMAGE`), and the runtime of the
    /// app that asked, which is left out with it.
    #[test]
    fn finds_what_runs_from_the_appimage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let appimage = dir.join("HatchZip.AppImage");
        std::fs::copy("/bin/sleep", &appimage).unwrap();
        let elsewhere = dir.join("hatchzip-gui");
        std::fs::copy("/bin/sleep", &elsewhere).unwrap();
        let me = std::process::id();
        assert!(super::running_from_install(&appimage, &[me]).is_empty());

        let mut runtime = Command::new(&appimage).arg("30").spawn().unwrap();
        let mut gui = Command::new(&elsewhere)
            .arg("30")
            .env("APPIMAGE", &appimage)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut found = super::running_from_install(&appimage, &[me]);
        found.sort();
        assert_eq!(found, [appimage.clone(), elsewhere.clone()]);
        assert_eq!(
            super::running_from_install(&appimage, &[me, gui.id()]),
            std::slice::from_ref(&appimage)
        );
        runtime.kill().unwrap();
        runtime.wait().unwrap();
        gui.kill().unwrap();
        gui.wait().unwrap();
        assert!(super::running_from_install(&appimage, &[me]).is_empty());

        // An app whose parent is the AppImage's runtime: excluding the app
        // excludes its runtime too.
        let shell = dir.join("Shell.AppImage");
        std::fs::copy("/bin/sh", &shell).unwrap();
        let mut parent = Command::new(&shell)
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(parent.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let child: u32 = line.trim().parse().unwrap();
        assert!(super::running_from_install(&shell, &[me, child]).is_empty());
        assert_eq!(super::running_from_install(&shell, &[me]).len(), 1);
        let _ = Command::new("kill").arg(child.to_string()).status();
        parent.wait().unwrap();
    }
}
