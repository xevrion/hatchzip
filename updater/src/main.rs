//! The desktop app starts this program and reads the JSON lines it prints.
//! See lib.rs for what it does on the network, install.rs for installing.
//!
//! ```text
//! hatchzip-updater check --current 0.2.0 [--seen 1765800000] [--asset HatchZip-x64-setup.exe]
//! ```
//!
//! prints one of
//!
//! ```text
//! {"status":"update","version":"0.2.1","published":1766000000,"notes":"...","page":"https://...","asset":{"name":"...","size":123}}
//! {"status":"current","published":1766000000}
//! {"status":"disabled"}
//! {"status":"error","message":"..."}
//! ```
//!
//! `published` is saved by the app and passed back as `--seen`, so an older
//! feed is refused later. `asset` is null when the release has no download
//! of that name.
//!
//! ```text
//! hatchzip-updater install --current 0.2.0 --version 0.2.1 --asset HatchZip-x64-setup.exe \
//!     --app-pid 1234 --relaunch C:\...\hatchzip-gui.exe [--seen 1765800000]
//! ```
//!
//! prints `{"status":"downloading","done":..,"total":..}` lines, then one of
//! `{"status":"ready","version":"0.2.1","signature":"valid"}` (quit now:
//! the update installs once the app is gone, and the app is started again),
//! `{"status":"busy","programs":["hatchzip.exe"]}` (other HatchZip programs
//! run from the install folder; nothing was downloaded), `disabled` or
//! `error`. `--version` is the version the person agreed to; a feed that
//! names another is refused.
//!
//! ```text
//! hatchzip-updater result
//! ```
//!
//! prints how the last install ended, `{"status":"installed"|"busy"|"failed"|"running",...}`,
//! once, or `{"status":"none"}`.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use hatchzip_updater::Keys;
use hatchzip_updater::feed::{self, Decision, Verified, safe_name};
use hatchzip_updater::fetch::Client;
use hatchzip_updater::install::{self, Apply, Kind};
use hatchzip_updater::platform;
use hatchzip_updater::version::Version;
use serde_json::{Value, json};

const USAGE: &str =
    "usage: hatchzip-updater check --current <version> [--seen <unix time>] [--asset <file name>]
       hatchzip-updater install --current <version> --version <version> --asset <file name>
           --app-pid <pid> --relaunch <program> [--seen <unix time>]
       hatchzip-updater result";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let command = args.first().and_then(|a| a.to_str()).unwrap_or("");
    let rest = args.get(1..).unwrap_or(&[]);
    match command {
        "check" => respond(Flags::parse(rest).and_then(|f| check(&f))),
        "install" => respond(Flags::parse(rest).and_then(|f| install(&f))),
        // Started by `install` from its copy in the work folder; not for
        // the app.
        "apply" => respond(Flags::parse(rest).and_then(|f| apply(&f))),
        "result" => respond(Ok(result())),
        "--version" => {
            say(&json!({"version": env!("CARGO_PKG_VERSION")}));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// One JSON line. The app may have quit and closed the pipe by the time
/// an install says anything more, so a failed write is ignored.
fn say(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn respond(result: Result<Value, String>) -> ExitCode {
    match result {
        Ok(value) => {
            say(&value);
            ExitCode::SUCCESS
        }
        Err(message) => {
            say(&json!({"status": "error", "message": message}));
            ExitCode::FAILURE
        }
    }
}

/// `--name value` pairs, each name at most once.
struct Flags(Vec<(String, OsString)>);

impl Flags {
    fn parse(args: &[OsString]) -> Result<Self, String> {
        let mut pairs: Vec<(String, OsString)> = Vec::new();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let name = flag
                .to_str()
                .and_then(|f| f.strip_prefix("--"))
                .ok_or_else(|| format!("unexpected {flag:?}; {USAGE}"))?;
            let value = it
                .next()
                .ok_or_else(|| format!("--{name} needs a value; {USAGE}"))?;
            if pairs.iter().any(|(n, _)| n == name) {
                return Err(format!("--{name} is given twice"));
            }
            pairs.push((name.to_owned(), value.clone()));
        }
        Ok(Self(pairs))
    }

    fn raw(&self, name: &str) -> Option<&OsString> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    fn text(&self, name: &str) -> Result<Option<&str>, String> {
        self.raw(name)
            .map(|v| v.to_str().ok_or_else(|| format!("--{name} is not text")))
            .transpose()
    }

    fn required(&self, name: &str) -> Result<&str, String> {
        self.text(name)?
            .ok_or_else(|| format!("--{name} is required; {USAGE}"))
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        self.raw(name)
            .map(PathBuf::from)
            .ok_or_else(|| format!("--{name} is required; {USAGE}"))
    }

    fn version(&self, name: &str) -> Result<Version, String> {
        let value = self.required(name)?;
        Version::parse(value).ok_or_else(|| format!("{value:?} is not a version"))
    }

    fn number(&self, name: &str) -> Result<Option<u64>, String> {
        self.text(name)?
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| format!("--{name}: {v:?} is not a number"))
            })
            .transpose()
    }

    fn pid(&self) -> Result<u32, String> {
        self.number("app-pid")?
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p != 0)
            .ok_or_else(|| format!("--app-pid is required and must be a process id; {USAGE}"))
    }

    fn asset(&self) -> Result<Option<String>, String> {
        match self.text("asset")? {
            Some(name) if !safe_name(name) => Err(format!("{name:?} is not a download name")),
            other => Ok(other.map(str::to_owned)),
        }
    }

    /// Only the names a subcommand takes, so a misspelt one is an error
    /// rather than ignored.
    fn only(&self, names: &[&str]) -> Result<(), String> {
        match self.0.iter().find(|(n, _)| !names.contains(&n.as_str())) {
            Some((n, _)) => Err(format!("unknown option --{n}; {USAGE}")),
            None => Ok(()),
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What the latest release means for `current`.
fn latest(
    client: &Client,
    keys: &Keys,
    current: &Version,
    seen: Option<u64>,
) -> Result<Decision, String> {
    let verified = client.fetch_feed(keys).map_err(|e| e.to_string())?;
    feed::decide(verified, current, seen, now()).map_err(|e| e.to_string())
}

fn check(flags: &Flags) -> Result<Value, String> {
    flags.only(&["current", "seen", "asset"])?;
    let current = flags.version("current")?;
    let seen = flags.number("seen")?;
    let asset = flags.asset()?;
    let Some(keys) = Keys::built_in() else {
        return Ok(json!({"status": "disabled"}));
    };
    let client = Client::github();
    Ok(match latest(&client, &keys, &current, seen)? {
        Decision::Current { published } => json!({"status": "current", "published": published}),
        Decision::Update(release) => {
            let asset = asset
                .as_deref()
                .and_then(|name| release.asset(name))
                .map(|a| json!({"name": a.name, "size": a.size}));
            json!({
                "status": "update",
                "version": release.feed.version,
                "published": release.feed.published,
                "notes": release.feed.notes,
                "page": client.release_page(&release.version),
                "asset": asset,
            })
        }
    })
}

fn install(flags: &Flags) -> Result<Value, String> {
    flags.only(&["current", "version", "asset", "app-pid", "relaunch", "seen"])?;
    let current = flags.version("current")?;
    let wanted = flags.version("version")?;
    let asset_name = flags
        .asset()?
        .ok_or_else(|| format!("--asset is required; {USAGE}"))?;
    // What to do with the download is told by its name, here and again in
    // `apply`, so a portable zip can't be run as a setup.
    let kind = Kind::of_asset(&asset_name)
        .filter(|&k| platform::supports(k))
        .ok_or_else(|| {
            format!(
                "{asset_name} is not something HatchZip can install here; open its download instead"
            )
        })?;
    let app_pid = flags.pid()?;
    let relaunch = flags.path("relaunch")?;
    let seen = flags.number("seen")?;
    platform::preflight(kind, &relaunch)?;

    // Refused before anything is downloaded, and checked again before the
    // installer runs.
    let busy = install::busy(&relaunch, &[std::process::id(), app_pid]);
    if !busy.is_empty() {
        return Ok(json!({"status": "busy", "programs": busy}));
    }

    let Some(keys) = Keys::built_in() else {
        return Ok(json!({"status": "disabled"}));
    };
    let client = Client::github();
    let release = chosen_release(latest(&client, &keys, &current, seen)?, &current, &wanted)?;
    let asset = release
        .asset(&asset_name)
        .ok_or_else(|| format!("{wanted} has no {asset_name}"))?
        .clone();

    let work = install::new_work_dir()
        .map_err(|e| format!("could not make a folder for the download: {e}"))?;
    let file = work.join(&asset.name);
    let mut last_percent = None;
    client
        .download(&release, &asset, &keys, &file, |done, total| {
            let percent = done * 100 / total.max(1);
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                say(&json!({"status": "downloading", "done": done, "total": total}));
            }
        })
        .map_err(|e| e.to_string())?;

    // Signed by the release key already; the system's own signature is
    // checked too: Authenticode on Windows, the app's code signature and
    // team on macOS, where the app is also copied out of the dmg here.
    let (staged, signature) = platform::stage(kind, &file, &work)?;

    // The installer replaces this program's file, which Windows won't do
    // while it runs, and on macOS the app this program is in is replaced,
    // so the rest runs from a copy.
    let exe = std::env::current_exe().map_err(|e| format!("could not find this program: {e}"))?;
    let copy = work.join(exe.file_name().unwrap_or("hatchzip-updater".as_ref()));
    std::fs::copy(&exe, &copy).map_err(|e| format!("could not copy {}: {e}", exe.display()))?;
    let mut apply = Command::new(&copy);
    apply
        .arg("apply")
        .arg("--file")
        .arg(&staged)
        .args(["--asset", &asset.name])
        .args(["--version", &release.feed.version])
        .args(["--app-pid", &app_pid.to_string()])
        .arg("--relaunch")
        .arg(&relaunch)
        .current_dir(&work)
        // Not a program of the AppImage: it runs from the work folder.
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A dmg's app is a folder, checked again by its code signature; the
    // others are checked again by their hash.
    if kind != Kind::Dmg {
        apply.args(["--sha256", &asset.sha256]);
    }
    platform::spawn_detached(&mut apply)
        .map_err(|e| format!("could not start the install: {e}"))?;
    Ok(json!({"status": "ready", "version": release.feed.version, "signature": signature}))
}

fn apply(flags: &Flags) -> Result<Value, String> {
    flags.only(&["file", "asset", "sha256", "version", "app-pid", "relaunch"])?;
    let file = flags.path("file")?;
    let asset = flags.asset()?.ok_or("--asset is required")?;
    let kind = Kind::of_asset(&asset)
        .filter(|&k| platform::supports(k))
        .ok_or_else(|| format!("{asset} is not something HatchZip can install here"))?;
    let sha256 = flags.text("sha256")?.map(str::to_owned);
    // An installer or an AppImage is used as the file it was downloaded as,
    // with its hash.
    if kind != Kind::Dmg
        && (sha256.is_none() || file.file_name().and_then(|n| n.to_str()) != Some(asset.as_str()))
    {
        return Err(format!(
            "{} is not the {asset} that was checked",
            file.display()
        ));
    }
    let job = Apply {
        file,
        sha256,
        kind,
        version: flags.required("version")?.to_owned(),
        app_pid: flags.pid()?,
        relaunch: flags.path("relaunch")?,
        quit_timeout: install::APP_QUIT_TIMEOUT,
        busy_timeout: install::BUSY_TIMEOUT,
        result: install::result_file(),
    };
    serde_json::to_value(install::apply(&job)).map_err(|e| e.to_string())
}

fn chosen_release(
    decision: Decision,
    current: &Version,
    wanted: &Version,
) -> Result<Verified, String> {
    match decision {
        Decision::Update(release) if release.version.same_text(wanted) => Ok(release),
        Decision::Update(release) => Err(format!(
            "the latest version is {} now, not {wanted}; check for updates again",
            release.version
        )),
        Decision::Current { .. } => Err(format!(
            "{wanted} is not newer than {current}, so it was not installed"
        )),
    }
}

fn result() -> Value {
    let path = install::result_file();
    let value = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<install::Outcome>(&bytes).ok())
        .and_then(|o| serde_json::to_value(o).ok());
    let _ = std::fs::remove_file(&path);
    value.unwrap_or_else(|| json!({"status": "none"}))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use hatchzip_updater::feed::{Decision, Feed, Verified};
    use hatchzip_updater::version::Version;

    use super::{Flags, chosen_release};

    #[test]
    fn refuses_pid_zero() {
        let flags = Flags::parse(&[OsString::from("--app-pid"), OsString::from("0")]).unwrap();
        assert!(flags.pid().is_err());

        let flags = Flags::parse(&[OsString::from("--app-pid"), OsString::from("42")]).unwrap();
        assert_eq!(flags.pid().unwrap(), 42);
    }

    #[test]
    fn install_requires_exact_version_text() {
        let current = Version::parse("0.2.0").unwrap();
        let release = Verified {
            feed: Feed {
                product: "hatchzip".into(),
                version: "0.2.1+abc".into(),
                published: 1,
                notes: String::new(),
                assets: Vec::new(),
            },
            version: Version::parse("0.2.1+abc").unwrap(),
        };
        let same = Version::parse("0.2.1+abc").unwrap();
        let different_build = Version::parse("0.2.1+def").unwrap();
        assert!(chosen_release(Decision::Update(release.clone()), &current, &same).is_ok());
        assert!(chosen_release(Decision::Update(release), &current, &different_build).is_err());
    }
}
