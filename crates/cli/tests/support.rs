//! The one support line after a run that freed a lot of space: shown once
//! to a person at a terminal, never in output a script reads.
//!
//! The tests can't extract 5 GB or own a terminal, so they lower the
//! threshold and stand in for a terminal with the debug-only switches.
//! Every case clears `CI` and `HATCHZIP_NO_SUPPORT`, which CI and a
//! developer's profile may set, unless it is testing them.

mod common;

use std::path::Path;

use common::*;
use tempfile::TempDir;

const LINE: &str = "HatchZip saved you";

/// Extracts a fresh copy of the sample with `env` on top of a terminal that
/// earns the line, and a state folder of its own in `state`.
fn run(
    dir: &Path,
    state: &Path,
    name: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> (String, String) {
    let archive = zip_of(dir, &format!("{name}.zip"), &sample_files());
    let out = dir.join(name);
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut all = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    all.extend_from_slice(args);
    let mut vars = vec![
        ("HATCHZIP_STATE_DIR", state.to_str().unwrap()),
        ("HATCHZIP_TEST_STDERR_IS_TERMINAL", "1"),
        ("HATCHZIP_SUPPORT_MIN", "1"),
        ("CI", ""),
        ("HATCHZIP_NO_SUPPORT", ""),
    ];
    vars.extend_from_slice(env);
    let run = hatchzip(&all, &vars);
    assert_ok(&run);
    (
        String::from_utf8_lossy(&run.stdout).into_owned(),
        String::from_utf8_lossy(&run.stderr).into_owned(),
    )
}

#[test]
fn shows_once_on_stderr_then_waits() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    let (stdout, stderr) = run(dir.path(), &state, "first", &[], &[]);
    assert!(stderr.contains(LINE), "stderr:\n{stderr}");
    assert!(
        stderr.contains("https://hatchzip.dev/sponsor.html?utm_source=cli"),
        "stderr:\n{stderr}"
    );
    assert!(!stdout.contains(LINE), "stdout:\n{stdout}");
    assert_eq!(stderr.matches(LINE).count(), 1);

    // The next big run within 30 days stays quiet.
    let (_, stderr) = run(dir.path(), &state, "second", &[], &[]);
    assert!(!stderr.contains(LINE), "stderr:\n{stderr}");
}

#[test]
fn a_chinese_locale_gets_the_chinese_page() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    let (_, stderr) = run(dir.path(), &state, "zh", &[], &[("LC_ALL", "zh_CN.UTF-8")]);
    assert!(
        stderr.contains("https://hatchzip.dev/zh-sponsor.html?utm_source=cli"),
        "stderr:\n{stderr}"
    );
}

/// A name, extra arguments and extra environment for one run.
type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)]);

#[test]
fn silent_where_it_must_be() {
    let cases: [Case; 6] = [
        (
            "not-a-terminal",
            &[],
            &[("HATCHZIP_TEST_STDERR_IS_TERMINAL", "")],
        ),
        ("quiet", &["--quiet"], &[]),
        ("ci", &[], &[("CI", "true")]),
        ("switched-off", &[], &[("HATCHZIP_NO_SUPPORT", "1")]),
        ("kept", &["--keep-archive"], &[]),
        ("small", &[], &[("HATCHZIP_SUPPORT_MIN", "1000000000000")]),
    ];
    for (name, args, env) in cases {
        let dir = TempDir::new().unwrap();
        let state = dir.path().join("state");
        let (stdout, stderr) = run(dir.path(), &state, name, args, env);
        assert!(
            !stderr.contains(LINE) && !stdout.contains(LINE),
            "{name}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        // Not shown means not counted: the next run that qualifies may show it.
        assert!(
            !state.join("support-shown").exists(),
            "{name} recorded a line it did not show"
        );
    }
}

const NOTE: &str = "If the computer crashes or loses power";

/// The note on what a crash does comes once, before the first run that
/// removes its archive, and only to a person at a terminal.
#[test]
fn the_safety_note_shows_once_before_a_removing_run() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    for (name, args, env) in [
        ("kept", &["--keep-archive"][..], &[][..]),
        ("quiet", &["--quiet"][..], &[][..]),
        (
            "not-a-terminal",
            &[][..],
            &[("HATCHZIP_TEST_STDERR_IS_TERMINAL", "")][..],
        ),
    ] {
        let (stdout, stderr) = run(dir.path(), &state, name, args, env);
        assert!(
            !stderr.contains(NOTE) && !stdout.contains(NOTE),
            "{name}\nstderr:\n{stderr}"
        );
        assert!(!state.join("safety-note-shown").exists(), "{name}");
    }
    // Turned down at the question (no --yes, no terminal to ask on): the
    // note was printed, but nothing started, so it isn't used up.
    let archive = zip_of(dir.path(), "declined.zip", &sample_files());
    let declined = hatchzip(
        &["extract", archive.to_str().unwrap(), "--keep-free", "0"],
        &[
            ("HATCHZIP_STATE_DIR", state.to_str().unwrap()),
            ("HATCHZIP_TEST_STDERR_IS_TERMINAL", "1"),
            ("CI", ""),
        ],
    );
    assert!(!declined.status.success());
    assert!(String::from_utf8_lossy(&declined.stderr).contains(NOTE));
    assert!(archive.exists());
    assert!(!state.join("safety-note-shown").exists());

    let (stdout, stderr) = run(dir.path(), &state, "first", &[], &[]);
    assert_eq!(stderr.matches(NOTE).count(), 1, "stderr:\n{stderr}");
    assert!(stderr.contains("hatchzip restore"), "stderr:\n{stderr}");
    assert!(!stdout.contains(NOTE), "stdout:\n{stdout}");
    let (_, stderr) = run(dir.path(), &state, "second", &[], &[]);
    assert!(!stderr.contains(NOTE), "stderr:\n{stderr}");
}
