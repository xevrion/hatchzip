//! Talking to the update helper, `hatchzip-updater` (updater/ in the
//! repository), the one HatchZip program that uses the network. The app
//! itself never connects: it starts the helper, only once the person has
//! turned update checks on, and reads the JSON lines it prints.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::platform;
use crate::updates::VERSION;

/// The longest line read from the helper.
const MAX_LINE: u64 = 1 << 20;

/// A check is due once a day.
pub const CHECK_EVERY: u64 = 24 * 60 * 60;

/// Whether a check is due, given when the last one ended. A time ahead of
/// the clock, from a clock set back since, counts as due.
pub fn due(last: Option<u64>, now: u64) -> bool {
    match last {
        None => true,
        Some(last) if last > now => true,
        Some(last) => now - last >= CHECK_EVERY,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub published: u64,
    /// As the release page has them, Markdown. Shown with
    /// [`plain_notes`], as text: nothing in them is ever opened.
    pub notes: String,
    pub page: String,
    /// The download that replaces this install, when the release has it.
    pub asset: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Update(Release),
    Current {
        published: u64,
    },
    /// A helper built without a release key.
    Disabled,
    Failed(String),
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_owned)
}

fn message(v: &Value) -> String {
    text(v, "message").unwrap_or_else(|| "the update helper gave no reason".into())
}

pub fn parse_check(line: &str) -> Check {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Check::Failed(format!("the update helper said {line:?}"));
    };
    let published = v.get("published").and_then(Value::as_u64);
    match v.get("status").and_then(Value::as_str) {
        Some("update") => {
            let (Some(version), Some(published), Some(page)) =
                (text(&v, "version"), published, text(&v, "page"))
            else {
                return Check::Failed(format!("the update helper said {line:?}"));
            };
            Check::Update(Release {
                version,
                published,
                notes: text(&v, "notes").unwrap_or_default(),
                page,
                asset: v
                    .get("asset")
                    .and_then(|a| a.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        }
        Some("current") => published.map_or_else(
            || Check::Failed(format!("the update helper said {line:?}")),
            |published| Check::Current { published },
        ),
        Some("disabled") => Check::Disabled,
        _ => Check::Failed(message(&v)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Install {
    /// Downloaded and checked; the app quits now and the helper installs
    /// it once the app is gone.
    Ready,
    /// Other HatchZip programs run from the install folder.
    Busy(Vec<String>),
    Disabled,
    Failed(String),
}

/// One line of `install`'s output: progress, the end, or nothing known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Downloading { done: u64, total: u64 },
    End(Install),
    Other,
}

pub fn parse_install_line(line: &str) -> Line {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Line::Other;
    };
    match v.get("status").and_then(Value::as_str) {
        Some("downloading") => Line::Downloading {
            done: v.get("done").and_then(Value::as_u64).unwrap_or(0),
            total: v.get("total").and_then(Value::as_u64).unwrap_or(0),
        },
        Some("ready") => Line::End(Install::Ready),
        Some("busy") => Line::End(Install::Busy(
            v.get("programs")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|p| p.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        )),
        Some("disabled") => Line::End(Install::Disabled),
        Some("error") => Line::End(Install::Failed(message(&v))),
        _ => Line::Other,
    }
}

/// How the last install the helper ran ended, read once on the next start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastResult {
    Installed,
    Busy {
        version: String,
        programs: Vec<String>,
    },
    Failed {
        version: String,
        message: String,
    },
    /// The installer was still running when the helper stopped waiting.
    Running {
        version: String,
    },
}

pub fn parse_result(line: &str) -> Option<LastResult> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    let version = text(&v, "version").unwrap_or_default();
    Some(match v.get("status").and_then(Value::as_str)? {
        "installed" => LastResult::Installed,
        "busy" => LastResult::Busy {
            version,
            programs: v
                .get("programs")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|p| p.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        },
        "failed" => LastResult::Failed {
            message: message(&v),
            version,
        },
        "running" => LastResult::Running { version },
        _ => return None,
    })
}

/// Release notes as plain text: headings without their marks, links as
/// their words, emphasis and code marks dropped. Lists keep their dashes.
pub fn plain_notes(markdown: &str) -> String {
    let mut out = Vec::new();
    for line in markdown.lines() {
        let line = line.trim_end();
        let line = line.trim_start_matches('#').trim_start();
        out.push(unlink(line).replace("**", "").replace('`', ""));
    }
    // No run of blank lines longer than one.
    let mut text = String::new();
    let mut blank = false;
    for line in out {
        if line.is_empty() {
            if !blank && !text.is_empty() {
                text.push('\n');
            }
            blank = true;
        } else {
            text.push_str(&line);
            text.push('\n');
            blank = false;
        }
    }
    text.trim_end().to_owned()
}

/// `[words](address)` becomes `words`. The address may hold parentheses
/// of its own, as Markdown allows when they are balanced.
fn unlink(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find("](") else { break };
        let address = &after[close + 2..];
        let mut depth = 1usize;
        let Some(end) = address.char_indices().find_map(|(i, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(i)
        }) else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(&after[..close]);
        rest = &address[end + 1..];
    }
    out.push_str(rest);
    out
}

/// What runs the helper. Tests answer for it instead of a program.
pub trait Helper: Send + Sync {
    /// The lines the helper prints for `args`, handed to `line` one at a
    /// time as they come. `line` returns false to stop reading: an
    /// install's `apply` half keeps running after `ready`, and its output
    /// is not waited for.
    fn run(&self, args: &[String], line: &mut dyn FnMut(&str) -> bool) -> Result<(), String>;
}

/// The helper program next to the app.
pub struct Program(pub std::path::PathBuf);

impl Helper for Program {
    fn run(&self, args: &[String], line: &mut dyn FnMut(&str) -> bool) -> Result<(), String> {
        let mut command = Command::new(&self.0);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        platform::hide_console(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", self.0.display()))?;
        if let Some(out) = child.stdout.take() {
            let mut out = BufReader::new(out);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                // A line longer than any the helper writes (release notes
                // included) ends the reading rather than filling memory.
                match (&mut out).take(MAX_LINE).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if !buf.ends_with(b"\n") && buf.len() as u64 >= MAX_LINE => break,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&buf);
                if !line(text.trim_end()) {
                    break;
                }
            }
        }
        // The helper exits on its own once it has said everything; it is
        // reaped on another thread so a slow exit never holds the caller.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

pub fn check(helper: &dyn Helper, seen: Option<u64>, asset: Option<&str>) -> Check {
    let mut args = vec!["check".to_owned(), "--current".into(), VERSION.into()];
    if let Some(seen) = seen {
        args.extend(["--seen".into(), seen.to_string()]);
    }
    if let Some(asset) = asset {
        args.extend(["--asset".into(), asset.to_owned()]);
    }
    let mut answer = None;
    let ran = helper.run(&args, &mut |line| {
        if line.trim().is_empty() {
            return true;
        }
        answer = Some(parse_check(line));
        false
    });
    match (ran, answer) {
        (_, Some(answer)) => answer,
        (Err(e), None) => Check::Failed(e),
        (Ok(()), None) => Check::Failed("the update helper gave no answer".into()),
    }
}

/// Downloads and checks the release's download for this install. Reads
/// the helper's output only until it says how it ended.
pub fn install(
    helper: &dyn Helper,
    release: &Release,
    asset: &str,
    seen: Option<u64>,
    relaunch: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Install {
    let mut args = vec![
        "install".to_owned(),
        "--current".into(),
        VERSION.into(),
        "--version".into(),
        release.version.clone(),
        "--asset".into(),
        asset.to_owned(),
        "--app-pid".into(),
        std::process::id().to_string(),
        "--relaunch".into(),
        relaunch.display().to_string(),
    ];
    if let Some(seen) = seen {
        args.extend(["--seen".into(), seen.to_string()]);
    }
    let mut end = None;
    let ran = helper.run(&args, &mut |line| match parse_install_line(line) {
        Line::Downloading { done, total } => {
            progress(done, total);
            true
        }
        Line::End(how) => {
            end = Some(how);
            false
        }
        Line::Other => true,
    });
    match (ran, end) {
        (_, Some(end)) => end,
        (Err(e), None) => Install::Failed(e),
        (Ok(()), None) => Install::Failed("the update helper stopped without an answer".into()),
    }
}

pub fn last_result(helper: &dyn Helper) -> Option<LastResult> {
    let mut result = None;
    let _ = helper.run(&["result".to_owned()], &mut |line| {
        result = parse_result(line);
        false
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_due_once_a_day() {
        assert!(due(None, 100));
        assert!(!due(Some(100), 100 + CHECK_EVERY - 1));
        assert!(due(Some(100), 100 + CHECK_EVERY));
        // A clock set back since the last check.
        assert!(due(Some(500), 100));
    }

    #[test]
    fn reads_what_check_prints() {
        let line = r#"{"status":"update","version":"0.2.1","published":1766000000,"notes":"- Fixed","page":"https://github.com/xevrion/hatchzip/releases/tag/v0.2.1","asset":{"name":"HatchZip-x64-setup.exe","size":5}}"#;
        assert_eq!(
            parse_check(line),
            Check::Update(Release {
                version: "0.2.1".into(),
                published: 1_766_000_000,
                notes: "- Fixed".into(),
                page: "https://github.com/xevrion/hatchzip/releases/tag/v0.2.1".into(),
                asset: Some("HatchZip-x64-setup.exe".into()),
            })
        );
        let no_asset = line.replace(r#"{"name":"HatchZip-x64-setup.exe","size":5}"#, "null");
        assert!(matches!(parse_check(&no_asset), Check::Update(r) if r.asset.is_none()));
        assert_eq!(
            parse_check(r#"{"status":"current","published":5}"#),
            Check::Current { published: 5 }
        );
        assert_eq!(parse_check(r#"{"status":"disabled"}"#), Check::Disabled);
        assert_eq!(
            parse_check(r#"{"status":"error","message":"no network"}"#),
            Check::Failed("no network".into())
        );
        assert!(matches!(parse_check("garbage"), Check::Failed(_)));
        assert!(matches!(
            parse_check(r#"{"status":"update","version":"0.2.1"}"#),
            Check::Failed(_)
        ));
    }

    #[test]
    fn reads_what_install_prints() {
        assert_eq!(
            parse_install_line(r#"{"status":"downloading","done":5,"total":10}"#),
            Line::Downloading { done: 5, total: 10 }
        );
        assert_eq!(
            parse_install_line(r#"{"status":"ready","version":"0.2.1","signature":"valid"}"#),
            Line::End(Install::Ready)
        );
        assert_eq!(
            parse_install_line(r#"{"status":"busy","programs":["hatchzip.exe"]}"#),
            Line::End(Install::Busy(vec!["hatchzip.exe".into()]))
        );
        assert_eq!(
            parse_install_line(r#"{"status":"error","message":"x"}"#),
            Line::End(Install::Failed("x".into()))
        );
        assert_eq!(parse_install_line("noise"), Line::Other);
    }

    #[test]
    fn reads_the_last_result() {
        assert_eq!(
            parse_result(r#"{"status":"installed","version":"0.2.1"}"#),
            Some(LastResult::Installed)
        );
        assert_eq!(
            parse_result(r#"{"status":"failed","version":"0.2.1","message":"m"}"#),
            Some(LastResult::Failed {
                version: "0.2.1".into(),
                message: "m".into()
            })
        );
        assert_eq!(parse_result(r#"{"status":"none"}"#), None);
    }

    #[test]
    fn notes_as_plain_text() {
        let notes = "### Fixed\n\n\n- **Bold** fix in `zip` ([#12](https://github.com/x/y/pull/12)).\n- [A link](javascript:alert(1)) stays words.\n";
        assert_eq!(
            plain_notes(notes),
            "Fixed\n\n- Bold fix in zip (#12).\n- A link stays words."
        );
    }

    struct Fake(Vec<&'static str>);

    impl Helper for Fake {
        fn run(&self, _args: &[String], line: &mut dyn FnMut(&str) -> bool) -> Result<(), String> {
            for l in &self.0 {
                if !line(l) {
                    break;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn install_stops_reading_at_ready() {
        let fake = Fake(vec![
            r#"{"status":"downloading","done":1,"total":2}"#,
            r#"{"status":"ready","version":"0.2.1"}"#,
            r#"{"status":"error","message":"never read"}"#,
        ]);
        let release = Release {
            version: "0.2.1".into(),
            published: 1,
            notes: String::new(),
            page: String::new(),
            asset: None,
        };
        let mut seen = Vec::new();
        let end = install(&fake, &release, "a", None, Path::new("x"), |d, t| {
            seen.push((d, t))
        });
        assert_eq!(end, Install::Ready);
        assert_eq!(seen, [(1, 2)]);
        assert_eq!(
            install(
                &Fake(vec![]),
                &release,
                "a",
                None,
                Path::new("x"),
                |_, _| {}
            ),
            Install::Failed("the update helper stopped without an answer".into())
        );
    }
}
