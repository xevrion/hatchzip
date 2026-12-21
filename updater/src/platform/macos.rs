//! macOS: the dmg. The new HatchZip.app is copied out of the disk image,
//! its code signature checked (valid, sealed, our bundle identifier and,
//! in release builds, our Developer ID team), and swapped with the old one
//! in one rename once the app has quit.
//!
//! Sparkle is not used: it would link networking into the app itself,
//! which the release's no-networking check exists to stop, and this helper
//! already fetches and verifies the download.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::install::Kind;

pub use super::unix::{msiexec, open_unwritable, spawn_detached, wait_for_exit};

/// HatchZip.app's CFBundleIdentifier (packaging/macos/Info.plist).
pub const BUNDLE_ID: &str = "io.github.xevrion.hatchzip";

/// The Developer ID team the release workflow signs with, built in from
/// the APPLE_TEAM_ID variable. A build without it (a local or unsigned
/// one) accepts any valid signature with our bundle identifier, as an
/// ad hoc signed app can't name a team.
fn team_id() -> Option<&'static str> {
    option_env!("HATCHZIP_TEAM_ID").filter(|t| !t.is_empty())
}

pub fn supports(kind: Kind) -> bool {
    kind == Kind::Dmg
}

/// The app bundle a program inside it belongs to:
/// `X.app/Contents/MacOS/hatchzip-gui` gives `X.app`.
pub fn bundle_of(program: &Path) -> Result<PathBuf, String> {
    let bundle = program
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|b| b.extension().is_some_and(|e| e == "app"))
        .ok_or_else(|| format!("{} is not inside an app bundle", program.display()))?;
    Ok(bundle.to_owned())
}

/// Refused before anything is downloaded: an app macOS runs from a
/// temporary copy (it was opened from Downloads without being moved), and
/// one in a folder this user can't write to.
pub fn preflight(_kind: Kind, relaunch: &Path) -> Result<(), String> {
    let bundle = bundle_of(relaunch)?;
    if bundle.to_string_lossy().contains("/AppTranslocation/") {
        return Err(
            "macOS runs HatchZip from a temporary copy. Move HatchZip to the Applications folder, open it from there, and update again."
                .into(),
        );
    }
    let parent = bundle
        .parent()
        .ok_or_else(|| format!("{} is not in a folder", bundle.display()))?;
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

fn run(command: &mut Command) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|e| format!("could not run {:?}: {e}", command.get_program()))?;
    let text = String::from_utf8_lossy(&output.stderr).into_owned()
        + &String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        Ok(text)
    } else {
        Err(format!(
            "{:?} failed: {}",
            command.get_program(),
            text.trim()
        ))
    }
}

/// The app's signature: valid and sealed over every file (`--strict
/// --deep`), for our bundle identifier and, when built in, our team.
/// Returns a word for the app to show.
pub fn verify_app(app: &Path) -> Result<String, String> {
    verify_app_for(app, team_id())
}

fn verify_app_for(app: &Path, team: Option<&str>) -> Result<String, String> {
    let mut verify = Command::new("/usr/bin/codesign");
    verify.args(["--verify", "--strict", "--deep"]);
    // On its own, --verify checks the app against the requirement the app
    // carries, which a self-made certificate meets too. With a team built
    // in, the requirement is ours: Apple's chain, our identifier, a
    // Developer ID certificate of our team.
    if let Some(team) = team {
        verify.arg(format!("-R={}", requirement(team)?));
    }
    run(verify.arg(app))
        .map_err(|e| format!("the new HatchZip.app's signature is not valid: {e}"))?;
    let details = run(Command::new("/usr/bin/codesign").arg("-dvv").arg(app))?;
    check_details(&details, team)
}

/// The code requirement a Developer ID release of HatchZip meets. The OID
/// marks Apple's Developer ID intermediate certificate.
fn requirement(team: &str) -> Result<String, String> {
    // A team ID is ten capital letters and digits; anything else could
    // change the requirement's meaning.
    if team.len() != 10
        || !team
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(format!("{team:?} is not a team ID"));
    }
    Ok(format!(
        "anchor apple generic and identifier \"{BUNDLE_ID}\" and certificate leaf[subject.OU] = \"{team}\" and certificate 1[field.1.2.840.113635.100.6.2.6] exists"
    ))
}

/// Gatekeeper's verdict, which includes notarization. The download carries
/// no quarantine flag, so macOS would never ask on its own.
fn assess(app: &Path) -> Result<(), String> {
    run(Command::new("/usr/sbin/spctl")
        .args(["--assess", "--type", "execute"])
        .arg(app))
    .map(drop)
    .map_err(|e| format!("Gatekeeper refuses the new HatchZip.app: {e}"))
}

fn check_details(details: &str, team: Option<&str>) -> Result<String, String> {
    let field = |name: &str| {
        details
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
            .map(str::trim)
    };
    if field("Identifier") != Some(BUNDLE_ID) {
        return Err(format!(
            "the new HatchZip.app is signed as {:?}, not {BUNDLE_ID}",
            field("Identifier").unwrap_or("nothing")
        ));
    }
    let Some(team) = team else {
        return Ok("valid".into());
    };
    let developer_id = details
        .lines()
        .any(|l| l.starts_with("Authority=Developer ID Application: "));
    if field("TeamIdentifier") != Some(team) || !developer_id {
        return Err(format!(
            "the new HatchZip.app is not signed with HatchZip's Developer ID (team {team})"
        ));
    }
    Ok(format!("developer id {team}"))
}

/// Mounts the dmg read-only where nothing else sees it, checks the app in
/// it, and copies it into the work folder. Returns the copy and what its
/// signature is.
pub fn stage(_kind: Kind, dmg: &Path, work: &Path) -> Result<(PathBuf, String), String> {
    let mount = work.join("mount");
    std::fs::create_dir(&mount).map_err(|e| format!("could not make {}: {e}", mount.display()))?;
    run(Command::new("/usr/bin/hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-quiet"])
        .arg("-mountpoint")
        .arg(&mount)
        .arg(dmg))?;
    let staged = work.join("HatchZip.app");
    let copied = verify_app(&mount.join("HatchZip.app")).and_then(|_| {
        run(Command::new("/usr/bin/ditto")
            .arg(mount.join("HatchZip.app"))
            .arg(&staged))
    });
    let _ = run(Command::new("/usr/bin/hdiutil")
        .args(["detach", "-quiet", "-force"])
        .arg(&mount));
    copied?;
    let _ = std::fs::remove_file(dmg);
    let signature = verify_app(&staged)?;
    Ok((staged, signature))
}

/// Swaps the staged app with the installed one in a single rename, so the
/// install is either the old app or the new one, never half of each. The
/// copy is made next to the installed app first, since a swap can't cross
/// volumes, and checked there again.
/// Copies the staged app next to the installed one (a swap can't cross
/// volumes) and checks the copy there: signature, and with a team built in
/// Gatekeeper's verdict. Done before waiting for the app's programs to
/// stop, so the swap follows the last check closely.
pub fn prepare(
    _kind: Kind,
    staged: &Path,
    relaunch: &Path,
    _sha256: Option<&str>,
) -> Result<PathBuf, String> {
    let bundle = bundle_of(relaunch)?;
    let parent = bundle
        .parent()
        .ok_or_else(|| format!("{} is not in a folder", bundle.display()))?;
    let incoming = parent.join(format!(".HatchZip-update-{}.app", std::process::id()));
    let _ = std::fs::remove_dir_all(&incoming);
    let checked = run(Command::new("/usr/bin/ditto").arg(staged).arg(&incoming))
        .and_then(|_| verify_app(&incoming))
        .and_then(|_| match team_id() {
            Some(_) => assess(&incoming),
            None => Ok(()),
        });
    if let Err(e) = checked {
        discard(&incoming);
        return Err(e);
    }
    Ok(incoming)
}

/// Drops a prepared copy that won't be used.
pub fn discard(prepared: &Path) {
    let _ = std::fs::remove_dir_all(prepared);
}

/// Swaps the prepared copy with the installed app in a single rename, so
/// the install is either the old app or the new one, never half of each,
/// then deletes the old one. Returns a note when that delete fails: the
/// update is in place, but the old app is left behind under a hidden name.
pub fn put_in_place(
    _kind: Kind,
    prepared: &Path,
    relaunch: &Path,
) -> Result<Option<String>, String> {
    let bundle = bundle_of(relaunch)?;
    if let Err(e) = swap(prepared, &bundle) {
        discard(prepared);
        return Err(e);
    }
    // `prepared` now holds the old app.
    Ok(std::fs::remove_dir_all(prepared).err().map(|e| {
        format!(
            "the old HatchZip.app could not be deleted from {}: {e}",
            prepared.display()
        )
    }))
}

fn swap(a: &Path, b: &Path) -> Result<(), String> {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|e| e.to_string());
    let (from, to) = (c(a)?, c(b)?);
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(format!(
            "could not put the new HatchZip.app in place of {}: {}",
            b.display(),
            std::io::Error::last_os_error()
        ))
    }
}

/// Through Launch Services, as the Dock or Finder would open it.
pub fn relaunch(program: &Path) {
    match bundle_of(program) {
        Ok(bundle) => {
            let _ = Command::new("/usr/bin/open").arg(bundle).spawn();
        }
        Err(_) => {
            let _ = Command::new(program).spawn();
        }
    }
}

/// The running programs whose file is directly in `dir`, other than
/// `except`.
pub fn running_from(dir: &Path, except: &[u32]) -> Vec<PathBuf> {
    // The kernel reports resolved paths.
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    let mut pids = vec![0 as libc::pid_t; 8192];
    let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(0);
    // SAFETY: `pids` has room for `bytes` bytes.
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    let n = usize::try_from(n).unwrap_or(0).min(pids.len());
    let mut found = Vec::new();
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    for &pid in &pids[..n] {
        if pid <= 0 || except.contains(&(pid as u32)) {
            continue;
        }
        // SAFETY: `buf` has room for the size given.
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        let Ok(len) = usize::try_from(len) else {
            continue;
        };
        if len == 0 {
            continue;
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len]));
        if path.parent() == Some(dir.as_path()) {
            found.push(path);
        }
    }
    found
}

/// The HatchZip programs running from the install `program` belongs to:
/// everything in its folder.
pub fn running_from_install(program: &Path, except: &[u32]) -> Vec<PathBuf> {
    program
        .parent()
        .map(|dir| running_from(dir, except))
        .unwrap_or_default()
}

/// Where the work folders go: this user's own temporary folder.
pub fn work_parent() -> PathBuf {
    std::env::temp_dir()
}

/// ~/Library/Application Support/HatchZip/updater.
pub fn state_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Library/Application Support/HatchZip/updater")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{bundle_of, check_details};

    const SIGNED: &str = "Executable=/Applications/HatchZip.app/Contents/MacOS/hatchzip-gui
Identifier=io.github.xevrion.hatchzip
Format=app bundle with Mach-O thin (arm64)
Authority=Developer ID Application: Example Person (ABCDE12345)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
TeamIdentifier=ABCDE12345
";

    #[test]
    fn signature_details() {
        assert!(check_details(SIGNED, Some("ABCDE12345")).is_ok());
        assert!(check_details(SIGNED, None).is_ok());
        assert!(check_details(SIGNED, Some("ZZZZZ99999")).is_err());
        let other_app = SIGNED.replace("io.github.xevrion.hatchzip", "com.example.other");
        assert!(check_details(&other_app, None).is_err());
        let ad_hoc =
            "Identifier=io.github.xevrion.hatchzip\nSignature=adhoc\nTeamIdentifier=not set\n";
        assert!(check_details(ad_hoc, None).is_ok());
        assert!(check_details(ad_hoc, Some("ABCDE12345")).is_err());
    }

    #[test]
    fn the_bundle_of_the_app() {
        assert_eq!(
            bundle_of(Path::new(
                "/Applications/HatchZip.app/Contents/MacOS/hatchzip-gui"
            ))
            .unwrap(),
            Path::new("/Applications/HatchZip.app")
        );
        assert!(bundle_of(Path::new("/usr/local/bin/hatchzip-gui")).is_err());
    }

    #[test]
    fn finds_a_program_running_from_a_folder() {
        // A copy of sleep in a folder of its own: the test's own folder may
        // hold other test processes (nextest runs each test as one), so
        // nothing there can be expected to be absent.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let sleep = dir.join("hatchzip");
        std::fs::copy("/bin/sleep", &sleep).unwrap();
        let mut child = std::process::Command::new(&sleep)
            .arg("30")
            .spawn()
            .unwrap();
        let me = std::process::id();
        assert_eq!(
            super::running_from(&dir, &[me]),
            std::slice::from_ref(&sleep)
        );
        assert!(super::running_from(&dir, &[me, child.id()]).is_empty());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(super::running_from(&dir, &[me]).is_empty());
    }

    #[test]
    fn swaps_two_folders_in_one_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a.app"), tmp.path().join("b.app"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(a.join("which"), "new").unwrap();
        std::fs::write(b.join("which"), "old").unwrap();
        super::swap(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(b.join("which")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(a.join("which")).unwrap(), "old");
    }

    /// An ad hoc signed HatchZip.app whose program prints `version`.
    fn make_app(at: &Path, version: &str) {
        let macos = at.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(
            at.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{}</string>
<key>CFBundleExecutable</key><string>hatchzip-gui</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>"#,
                super::BUNDLE_ID
            ),
        )
        .unwrap();
        std::fs::create_dir_all(at.join("Contents/Resources")).unwrap();
        let program = macos.join("hatchzip-gui");
        std::fs::copy("/bin/echo", &program).unwrap();
        std::fs::write(at.join("Contents/Resources/version.txt"), version).unwrap();
        let status = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(at)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    }

    /// The whole macOS path with a real disk image: copied out and checked,
    /// then swapped with the installed app.
    #[test]
    fn stages_a_dmg_and_swaps_the_app() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        make_app(&source.join("HatchZip.app"), "0.2.1");
        let dmg = tmp.path().join("HatchZip-aarch64.dmg");
        let made = std::process::Command::new("/usr/bin/hdiutil")
            .args(["create", "-quiet", "-format", "UDZO", "-srcfolder"])
            .arg(&source)
            .arg(&dmg)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");

        let work = tmp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let (staged, signature) = super::stage(crate::install::Kind::Dmg, &dmg, &work).unwrap();
        assert_eq!(signature, "valid");
        assert!(!dmg.exists(), "the dmg is removed once copied out");

        let apps = tmp.path().join("Applications");
        let installed = apps.join("HatchZip.app");
        make_app(&installed, "0.2.0");
        let program = installed.join("Contents/MacOS/hatchzip-gui");
        super::preflight(crate::install::Kind::Dmg, &program).unwrap();
        let prepared = super::prepare(crate::install::Kind::Dmg, &staged, &program, None).unwrap();
        assert_eq!(
            super::put_in_place(crate::install::Kind::Dmg, &prepared, &program).unwrap(),
            None
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/Resources/version.txt")).unwrap(),
            "0.2.1"
        );
        super::verify_app(&installed).unwrap();
        // Only the app is left: the old one and the copy are gone.
        let left: Vec<_> = std::fs::read_dir(&apps)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, ["HatchZip.app"]);
    }

    #[test]
    fn a_pinned_requirement_refuses_an_ad_hoc_app() {
        // What a self-made signature meets on its own, but not ours.
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("HatchZip.app");
        make_app(&app, "0.2.1");
        assert!(super::verify_app_for(&app, None).is_ok());
        let err = super::verify_app_for(&app, Some("ABCDE12345")).unwrap_err();
        assert!(err.contains("not valid"), "{err}");
        assert!(super::requirement("ABC\" or true").is_err());
        assert!(super::requirement("abcde12345").is_err());
    }

    #[test]
    fn a_changed_app_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("HatchZip.app");
        make_app(&app, "0.2.1");
        super::verify_app(&app).unwrap();
        std::fs::write(app.join("Contents/Resources/version.txt"), "9.9.9").unwrap();
        assert!(super::verify_app(&app).is_err());
    }
}
