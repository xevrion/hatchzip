//! Installing a verified download, in two processes.
//!
//! `install` runs from the installed helper while the app is still open:
//! it downloads and checks the update, copies itself into the work folder,
//! starts that copy as `apply` and returns, and the app quits. `apply`
//! waits for the app to be gone and for no HatchZip program to run from
//! the install folder, runs the installer, and starts the app again. It
//! runs from the copy because the installer replaces the helper's own
//! file, which Windows won't do while it runs.
//!
//! Nothing is installed while a HatchZip program runs from the install
//! folder: the app passes only its own process id, so an extraction in
//! another window or a `hatchzip` in a terminal keeps the update waiting,
//! and the installer's own closing of programs (`/CLOSEAPPLICATIONS`)
//! never meets one. A run that was interrupted earlier is not running and
//! is not touched: its journal sits next to its archive, and every
//! HatchZip version reads the journals older ones wrote, so the new
//! version resumes it.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::platform;

/// How long the app gets to quit after the helper says the update is ready.
pub const APP_QUIT_TIMEOUT: Duration = Duration::from_secs(120);

/// How long `apply` waits for other HatchZip programs to finish before it
/// gives up and starts the old version again. An extraction can take
/// hours; the update is simply offered again on the next check.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The Inno Setup installer, `HatchZip-x64-setup.exe`.
    Setup,
    /// The Windows Installer package, `HatchZip-x64.msi`.
    Msi,
    /// The macOS disk image, `HatchZip-aarch64.dmg`, holding HatchZip.app.
    Dmg,
    /// The Linux AppImage, `HatchZip-x86_64.AppImage`, a program in one file.
    AppImage,
}

impl Kind {
    /// The installer a download is, from its name; `None` for anything
    /// that is not one, such as the portable zip.
    pub fn of_asset(name: &str) -> Option<Self> {
        if name.ends_with("-setup.exe") {
            Some(Kind::Setup)
        } else if name.ends_with(".msi") {
            Some(Kind::Msi)
        } else if name.ends_with(".dmg") {
            Some(Kind::Dmg)
        } else if name.ends_with(".AppImage") {
            Some(Kind::AppImage)
        } else {
            None
        }
    }

    /// Whether installing runs the download (a setup or an MSI) rather than
    /// copying what it holds into place (a dmg).
    pub fn runs_installer(self) -> bool {
        matches!(self, Kind::Setup | Kind::Msi)
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Setup => "setup",
            Kind::Msi => "msi",
            Kind::Dmg => "dmg",
            Kind::AppImage => "appimage",
        }
    }

    /// The program to run and its arguments. Both installers run without a
    /// window or a question, write a log next to the download, and never
    /// restart Windows; both install for this user only, so no admin
    /// prompt appears. A dmg is not run; `None`.
    pub fn command(self, file: &Path, log: &Path) -> Option<(PathBuf, Vec<OsString>)> {
        Some(match self {
            Kind::Setup => {
                let mut log_arg = OsString::from("/LOG=");
                log_arg.push(log);
                (
                    file.to_owned(),
                    vec![
                        "/VERYSILENT".into(),
                        "/SUPPRESSMSGBOXES".into(),
                        "/NORESTART".into(),
                        "/CLOSEAPPLICATIONS".into(),
                        log_arg,
                    ],
                )
            }
            Kind::Msi => (
                platform::msiexec(),
                vec![
                    "/i".into(),
                    file.as_os_str().to_owned(),
                    "/qn".into(),
                    "/norestart".into(),
                    "/l*v".into(),
                    log.as_os_str().to_owned(),
                ],
            ),
            Kind::Dmg | Kind::AppImage => return None,
        })
    }

    /// 3010 and 1641 are Windows Installer's "done, a restart would finish
    /// it", which /norestart leaves to the person.
    pub fn succeeded(self, code: Option<i32>) -> bool {
        match self {
            Kind::Setup => code == Some(0),
            Kind::Msi => matches!(code, Some(0 | 1641 | 3010)),
            Kind::Dmg | Kind::AppImage => false,
        }
    }
}

const WORK_PREFIX: &str = "hatchzip-update-";

/// A new folder for one install's download, log and running copy of the
/// helper, under `platform::work_parent` (this user's temporary folder, or
/// on Linux the updater's state folder), with a random name so no
/// path in it can be prepared beforehand. Folders of earlier installs are
/// removed first once a day old, long after any `apply` that ran from one
/// has given up (its waits add up to well under an hour).
pub fn new_work_dir() -> std::io::Result<PathBuf> {
    let temp = platform::work_parent();
    fs::create_dir_all(&temp)?;
    clean_old_work_dirs(&temp, std::time::SystemTime::now());
    Ok(tempfile::Builder::new()
        .prefix(WORK_PREFIX)
        .tempdir_in(temp)?
        .keep())
}

fn clean_old_work_dirs(temp: &Path, now: std::time::SystemTime) {
    let day_ago = now.checked_sub(Duration::from_secs(24 * 60 * 60));
    if let (Some(day_ago), Ok(entries)) = (day_ago, fs::read_dir(temp)) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < day_ago);
            if name.to_string_lossy().starts_with(WORK_PREFIX)
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && old
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// What `apply` leaves for the app to read on its next start, through
/// `hatchzip-updater result`: in this user's own app data, not a name in
/// the shared temporary folder.
pub fn result_file() -> PathBuf {
    platform::state_dir().join("update-result.json")
}

/// How long an installer may run before `apply` stops waiting for it. It
/// is not stopped, since a half-run installer is worse; the app is then
/// not started again either, as the installer may still be replacing it.
pub const INSTALLER_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    Installed {
        version: String,
        /// Something left over that the person may want to remove.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Other HatchZip programs were still running; nothing was changed.
    Busy {
        version: String,
        programs: Vec<String>,
    },
    Failed {
        version: String,
        message: String,
    },
    /// The installer had not finished after [`INSTALLER_TIMEOUT`].
    Running {
        version: String,
        log: String,
    },
}

/// The HatchZip programs other than `except` running from the install
/// `program` (the app the helper starts again) belongs to, as names.
pub fn busy(program: &Path, except: &[u32]) -> Vec<String> {
    platform::running_from_install(program, except)
        .iter()
        .map(|p| {
            p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Waits until nothing but `except` runs from the install, or `timeout`
/// passes. Returns what was still running then, or nothing.
pub fn wait_until_idle(program: &Path, except: &[u32], timeout: Duration) -> Vec<String> {
    let start = Instant::now();
    loop {
        let running = busy(program, except);
        if running.is_empty() || start.elapsed() >= timeout {
            return running;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

pub struct Apply {
    /// The installer to run, or for a dmg the app copied out of it.
    pub file: PathBuf,
    /// The installer's SHA-256, checked again before it runs. A dmg's app
    /// is a folder; its code signature is checked again instead.
    pub sha256: Option<String>,
    pub kind: Kind,
    pub version: String,
    pub app_pid: u32,
    pub relaunch: PathBuf,
    /// [`APP_QUIT_TIMEOUT`] and [`BUSY_TIMEOUT`], shorter in the tests.
    pub quit_timeout: Duration,
    pub busy_timeout: Duration,
    /// [`result_file`], elsewhere in the tests.
    pub result: PathBuf,
}

/// The second half, run from the copy in the work folder after the app
/// was told to quit. Starts the app again, new version or old, except
/// when the app never quit (it is still open) or the installer is still
/// running.
pub fn apply(job: &Apply) -> Outcome {
    let (outcome, relaunch) = apply_inner(job);
    if let Some(dir) = job.result.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_vec(&outcome) {
        let _ = fs::write(&job.result, text);
    }
    if relaunch {
        platform::relaunch(&job.relaunch);
    }
    if matches!(outcome, Outcome::Installed { .. }) {
        let _ = fs::remove_file(&job.file);
        let _ = fs::remove_dir_all(&job.file);
    }
    outcome
}

/// The outcome, and whether to start the app again.
fn apply_inner(job: &Apply) -> (Outcome, bool) {
    let failed = |message: String| Outcome::Failed {
        version: job.version.clone(),
        message,
    };
    if !platform::wait_for_exit(job.app_pid, job.quit_timeout) {
        return (
            failed("HatchZip did not quit, so the update was not installed".into()),
            false,
        );
    }
    let outcome = installed(job, failed);
    let relaunch = !matches!(outcome, Outcome::Running { .. });
    (outcome, relaunch)
}

fn installed(job: &Apply, failed: impl Fn(String) -> Outcome) -> Outcome {
    let program = job.relaunch.as_path();
    let busy = |programs| Outcome::Busy {
        version: job.version.clone(),
        programs,
    };
    if !job.kind.runs_installer() {
        // A dmg's app or an AppImage: copied next to the old one and
        // checked there, then, once nothing runs from the old one, put in
        // its place in one rename.
        let prepared =
            match platform::prepare(job.kind, &job.file, &job.relaunch, job.sha256.as_deref()) {
                Ok(prepared) => prepared,
                Err(message) => return failed(message),
            };
        let mut still = wait_until_idle(program, &[std::process::id()], job.busy_timeout);
        if still.is_empty() {
            // Once more right before the swap, which is a single rename.
            still = self::busy(program, &[std::process::id()]);
        }
        if !still.is_empty() {
            platform::discard(&prepared);
            return busy(still);
        }
        return match platform::put_in_place(job.kind, &prepared, &job.relaunch) {
            Ok(note) => Outcome::Installed {
                version: job.version.clone(),
                note,
            },
            Err(message) => failed(message),
        };
    }
    let Some(sha256) = job.sha256.as_deref() else {
        return failed(format!("{} has no SHA-256 to check", job.file.display()));
    };
    let still = wait_until_idle(program, &[std::process::id()], job.busy_timeout);
    if !still.is_empty() {
        return busy(still);
    }
    // The file was checked against the release key a moment ago. It is
    // opened so that nothing can write to it while it stays open, checked
    // again through that handle, and kept open until the installer is done,
    // so what runs is what was checked.
    let (_held, bytes) = match platform::open_unwritable(&job.file).and_then(|mut f| {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut bytes).map(|_| (f, bytes))
    }) {
        Ok(read) => read,
        Err(e) => return failed(format!("could not read {}: {e}", job.file.display())),
    };
    if crate::fetch::sha256_hex(&bytes) != sha256 {
        return failed(format!(
            "{} changed after it was checked",
            job.file.display()
        ));
    }
    drop(bytes);
    let log = job.file.with_extension("log");
    let Some((program, args)) = job.kind.command(&job.file, &log) else {
        return failed(format!("a {} has no installer to run", job.kind.name()));
    };
    let mut child = match std::process::Command::new(&program).args(&args).spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("could not start {}: {e}", program.display())),
    };
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < INSTALLER_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(None) => {
                return Outcome::Running {
                    version: job.version.clone(),
                    log: log.display().to_string(),
                };
            }
            Err(e) => return failed(format!("could not wait for the installer: {e}")),
        }
    };
    if job.kind.succeeded(status.code()) {
        Outcome::Installed {
            version: job.version.clone(),
            note: None,
        }
    } else {
        failed(format!(
            "the {} installer stopped with {status}; its log is {}",
            job.kind.name(),
            log.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{Kind, Outcome};

    #[test]
    fn installer_command_lines() {
        let file =
            Path::new(r"C:\Users\a b\AppData\Local\Temp\hatchzip-update\HatchZip-x64-setup.exe");
        let log = Path::new(r"C:\t\setup.log");
        let (program, args) = Kind::Setup.command(file, log).unwrap();
        assert_eq!(program, file);
        assert_eq!(
            args,
            [
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CLOSEAPPLICATIONS",
                r"/LOG=C:\t\setup.log"
            ]
        );
        let (program, args) = Kind::Msi.command(Path::new("x.msi"), log).unwrap();
        assert!(Kind::Dmg.command(Path::new("x.dmg"), log).is_none());
        assert!(program.ends_with("msiexec.exe") || program == Path::new("msiexec"));
        assert_eq!(
            args,
            [
                "/i",
                "x.msi",
                "/qn",
                "/norestart",
                "/l*v",
                r"C:\t\setup.log"
            ]
        );
    }

    #[test]
    fn exit_codes() {
        assert!(Kind::Setup.succeeded(Some(0)));
        assert!(!Kind::Setup.succeeded(Some(3010)));
        assert!(!Kind::Setup.succeeded(None));
        assert!(Kind::Msi.succeeded(Some(3010)));
        assert!(!Kind::Msi.succeeded(Some(1603)));
    }

    #[test]
    fn outcome_json() {
        let o = Outcome::Busy {
            version: "0.2.1".into(),
            programs: vec!["hatchzip.exe".into()],
        };
        assert_eq!(
            serde_json::to_string(&o).unwrap(),
            r#"{"status":"busy","version":"0.2.1","programs":["hatchzip.exe"]}"#
        );
        assert_eq!(Kind::of_asset("HatchZip-x64-setup.exe"), Some(Kind::Setup));
        assert_eq!(Kind::of_asset("HatchZip-x64.msi"), Some(Kind::Msi));
        assert_eq!(Kind::of_asset("HatchZip-x64-portable.zip"), None);
        assert_eq!(Kind::of_asset("HatchZip-aarch64.dmg"), Some(Kind::Dmg));
        assert_eq!(
            Kind::of_asset("HatchZip-x86_64.AppImage"),
            Some(Kind::AppImage)
        );
    }

    #[test]
    fn clock_near_epoch_skips_cleanup_without_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = tmp.path().join("hatchzip-update-recent");
        std::fs::create_dir(&kept).unwrap();
        super::clean_old_work_dirs(tmp.path(), std::time::SystemTime::UNIX_EPOCH);
        assert!(kept.exists());
    }

    /// The whole second half with stand-ins: a copy of whoami.exe as the
    /// "installer" (it fails on the setup's switches, which is enough to
    /// see it ran) and as the app to start again.
    #[cfg(windows)]
    #[test]
    fn apply_waits_runs_the_installer_and_starts_the_app_again() {
        use std::process::{Command, Stdio};
        use std::time::Duration;

        use super::{Apply, apply};

        let system =
            std::path::PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
        let tmp = tempfile::tempdir().unwrap();
        let app_dir = tmp.path().join("app");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let app = app_dir.join("hatchzip-gui.exe");
        std::fs::copy(system.join("whoami.exe"), &app).unwrap();
        let setup = work.join("HatchZip-x64-setup.exe");
        std::fs::copy(system.join("whoami.exe"), &setup).unwrap();
        let sha256 = crate::fetch::sha256_hex(&std::fs::read(&setup).unwrap());
        // The "app": already gone, as when it quit after `install` said ready.
        let mut gone = Command::new(&app).stdout(Stdio::null()).spawn().unwrap();
        let pid = gone.id();
        gone.wait().unwrap();
        let job = |sha256: &str| Apply {
            file: setup.clone(),
            sha256: Some(sha256.to_owned()),
            kind: Kind::Setup,
            version: "0.2.1".into(),
            app_pid: pid,
            relaunch: app.clone(),
            quit_timeout: Duration::from_secs(5),
            busy_timeout: Duration::from_secs(3),
            result: work.join("result.json"),
        };

        // A changed file is not run.
        let outcome = apply(&job(&"0".repeat(64)));
        assert!(
            matches!(&outcome, Outcome::Failed { message, .. } if message.contains("changed")),
            "{outcome:?}"
        );
        // The app apply started again (whoami) exits at once; give it time,
        // or the next run counts it as busy.
        std::thread::sleep(Duration::from_secs(2));

        // A HatchZip program still running from the install folder: the
        // installer is not run, and the outcome is saved for the app.
        let ping = app_dir.join("hatchzip.exe");
        std::fs::copy(system.join("PING.EXE"), &ping).unwrap();
        let mut busy = Command::new(&ping)
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let outcome = apply(&job(&sha256));
        busy.kill().unwrap();
        let _ = busy.wait();
        assert_eq!(
            outcome,
            Outcome::Busy {
                version: "0.2.1".into(),
                programs: vec!["hatchzip.exe".into()]
            }
        );
        let saved: Outcome =
            serde_json::from_slice(&std::fs::read(work.join("result.json")).unwrap()).unwrap();
        assert_eq!(saved, outcome);
        // Wait for the app apply started again to finish before the next run
        // counts it as busy.
        std::thread::sleep(Duration::from_secs(2));

        // The app never quit: nothing installed, and no second copy of it
        // started next to the one still open.
        let mut open_app = Command::new(&ping)
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut still_open = job(&sha256);
        still_open.app_pid = open_app.id();
        still_open.quit_timeout = Duration::from_secs(1);
        let outcome = apply(&still_open);
        assert!(
            matches!(&outcome, Outcome::Failed { message, .. } if message.contains("did not quit")),
            "{outcome:?}"
        );
        assert_eq!(
            super::busy(&app, &[std::process::id(), open_app.id()]),
            Vec::<String>::new(),
            "the app was started again"
        );
        open_app.kill().unwrap();
        let _ = open_app.wait();

        // Nothing else running: the installer runs (and fails on switches
        // whoami doesn't take), and the log path is in the message.
        let outcome = apply(&job(&sha256));
        assert!(
            matches!(&outcome, Outcome::Failed { message, .. } if message.contains("setup installer stopped")),
            "{outcome:?}"
        );
    }
}
