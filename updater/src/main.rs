//! The desktop app starts this program and reads the one line of JSON it
//! prints. See lib.rs for what it does on the network.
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

use std::process::ExitCode;

use hatchzip_updater::feed::{self, Decision};
use hatchzip_updater::fetch::Client;
use hatchzip_updater::version::Version;
use serde_json::{Value, json};

const USAGE: &str =
    "usage: hatchzip-updater check --current <version> [--seen <unix time>] [--asset <file name>]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") => respond(check(&args[1..])),
        Some("--version") => {
            println!("hatchzip-updater {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn respond(result: Result<Value, String>) -> ExitCode {
    match result {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            println!("{}", json!({"status": "error", "message": message}));
            ExitCode::FAILURE
        }
    }
}

struct CheckArgs {
    current: Version,
    seen: Option<u64>,
    asset: Option<String>,
}

fn parse_check(args: &[String]) -> Result<CheckArgs, String> {
    let mut current = None;
    let mut seen = None;
    let mut asset = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value; {USAGE}"))?;
        match flag.as_str() {
            "--current" => {
                current = Some(
                    Version::parse(value).ok_or_else(|| format!("{value:?} is not a version"))?,
                );
            }
            "--seen" => {
                seen = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("{value:?} is not a time in seconds"))?,
                );
            }
            "--asset" => {
                if !feed::safe_name(value) {
                    return Err(format!("{value:?} is not a download name"));
                }
                asset = Some(value.clone());
            }
            _ => return Err(format!("unknown option {flag}; {USAGE}")),
        }
    }
    Ok(CheckArgs {
        current: current.ok_or_else(|| format!("--current is required; {USAGE}"))?,
        seen,
        asset,
    })
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn check(args: &[String]) -> Result<Value, String> {
    let args = parse_check(args)?;
    let Some(keys) = hatchzip_updater::Keys::built_in() else {
        return Ok(json!({"status": "disabled"}));
    };
    let client = Client::github();
    let verified = client.fetch_feed(&keys).map_err(|e| e.to_string())?;
    let decision =
        feed::decide(verified, &args.current, args.seen, now()).map_err(|e| e.to_string())?;
    Ok(match decision {
        Decision::Current { published } => json!({"status": "current", "published": published}),
        Decision::Update(release) => {
            let asset = args
                .asset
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
