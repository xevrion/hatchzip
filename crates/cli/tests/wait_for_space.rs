//! `extract --wait-for-space`: a run that stops for want of space waits
//! for it and resumes, and one that gives up leaves what running it
//! without the option leaves. The free space is faked with a file the test
//! rewrites while the run waits.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use common::*;
use tempfile::TempDir;

/// A run that crashed after its first commit, so a journal holds progress.
fn started(tmp: &Path, files: &Files) -> (PathBuf, PathBuf) {
    let archive = zip_of(tmp, "game.zip", files);
    let out = tmp.join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    (archive, out)
}

fn resume(archive: &Path, out: &Path, wait: &str, free: &Path) -> Child {
    start(archive, out, &[wait], &[], free)
}

fn start(archive: &Path, out: &Path, extra: &[&str], env: &[(&str, &str)], free: &Path) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
    cmd.args([
        "extract",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--keep-free",
        "0",
        "--yes",
    ])
    .args(extra)
    .envs(env.iter().copied())
    .env("HATCHZIP_STATE_DIR", state_dir())
    .env("HATCHZIP_FREE_FILE", free)
    .env("HATCHZIP_WAIT_POLL_MS", "100")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd.spawn().unwrap()
}

/// A resumed run, read until it says it is waiting. Returns what it said so
/// far and the rest of its standard error to read once it ends.
fn until_waiting(child: &mut Child) -> (String, BufReader<std::process::ChildStderr>) {
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut said = String::new();
    loop {
        let mut line = String::new();
        let n = err.read_line(&mut line).unwrap();
        assert!(n > 0, "the run ended without waiting: {said}");
        said.push_str(&line);
        if line.contains("Waiting for") {
            return (said, err);
        }
    }
}

fn finish(
    child: Child,
    mut err: BufReader<std::process::ChildStderr>,
    said: String,
) -> (Output, String) {
    let mut rest = String::new();
    err.read_to_string(&mut rest).unwrap();
    let done = child.wait_with_output().unwrap();
    let all = format!("{said}{rest}{}", String::from_utf8_lossy(&done.stdout));
    (done, all)
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// What a stopped run leaves: the archive, its journal files and the output.
type State = (
    Vec<(PathBuf, Vec<u8>)>,
    Vec<Option<Vec<u8>>>,
    BTreeMap<String, Node>,
);

fn state(archive: &Path, out: &Path) -> State {
    let sides = side_files(archive)
        .into_iter()
        .chain([folders_file(archive)])
        .map(|p| fs::read(p).ok())
        .collect();
    (snapshot(archive), sides, manifest(out))
}

fn plain(archive: &Path, out: &Path, free: &Path) -> Output {
    hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ],
        &[("HATCHZIP_FREE_FILE", free.to_str().unwrap())],
    )
}

#[test]
fn waits_then_completes_when_space_appears() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let mut child = resume(&archive, &out, "--wait-for-space=1m", &free);
    let (said, err) = until_waiting(&mut child);
    fs::write(&free, "1000000000000").unwrap();
    let (done, said) = finish(child, err, said);

    assert_ok(&done);
    assert!(said.contains("Waiting for"), "{said}");
    assert!(said.contains("more free space"), "{said}");
    assert!(said.contains("Resuming"), "{said}");
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn gives_up_at_the_limit_and_leaves_what_a_plain_run_leaves() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let waited = resume(&archive, &out, "--wait-for-space=1", &free)
        .wait_with_output()
        .unwrap();
    assert!(
        text(&waited).contains("Gave up waiting"),
        "{}",
        text(&waited)
    );
    let after_wait = state(&archive, &out);

    // Without the option the same run exits the same way and leaves the
    // same bytes.
    let plain_run = plain(&archive, &out, &free);
    assert_eq!(waited.status.code(), plain_run.status.code());
    assert_eq!(waited.status.code(), Some(3));
    assert!(after_wait == state(&archive, &out), "the state differs");

    // Space comes back: the same command finishes it.
    fs::write(&free, "1000000000000").unwrap();
    let rest = plain(&archive, &out, &free);
    assert_ok(&rest);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Ctrl+C while waiting.
#[cfg(unix)]
#[test]
fn ctrl_c_while_waiting_stays_resumable() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let mut child = resume(&archive, &out, "--wait-for-space=1h", &free);
    let (said, err) = until_waiting(&mut child);
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let (done, said) = finish(child, err, said);

    assert_eq!(done.status.code(), Some(130), "{said}");
    assert!(said.contains("paused"), "{said}");
    let after_stop = state(&archive, &out);

    // A plain run from there stops with no space and changes nothing.
    assert_eq!(plain(&archive, &out, &free).status.code(), Some(3));
    assert!(after_stop == state(&archive, &out), "the state differs");

    fs::write(&free, "1000000000000").unwrap();
    assert_ok(&plain(&archive, &out, &free));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

const SNAPSHOT: (&str, &str) = ("HATCHZIP_SNAPSHOT_ONLY", "1");
const HELD: &str = "A snapshot held the archive's data";

/// Space a snapshot held comes back by itself, so a run waits for it without
/// being asked to.
#[test]
fn space_a_snapshot_held_is_waited_for() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let mut child = start(&archive, &out, &[], &[SNAPSHOT], &free);
    let (said, err) = until_waiting(&mut child);
    fs::write(&free, "1000000000000").unwrap();
    let (done, said) = finish(child, err, said);

    assert_ok(&done);
    assert!(said.contains(HELD), "{said}");
    assert!(said.contains("Giving up in 60 s"), "{said}");
    assert!(said.contains("Resuming"), "{said}");
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// The space does not come back: the run ends as it does without a snapshot,
/// and resumes.
#[test]
fn a_wait_for_a_snapshot_that_runs_out_leaves_what_a_plain_run_leaves() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let short = ("HATCHZIP_SNAPSHOT_WAIT_MS", "300");
    let waited = start(&archive, &out, &[], &[SNAPSHOT, short], &free)
        .wait_with_output()
        .unwrap();
    assert!(text(&waited).contains(HELD), "{}", text(&waited));
    assert!(
        text(&waited).contains("Gave up waiting"),
        "{}",
        text(&waited)
    );
    let after_wait = state(&archive, &out);

    let plain_run = plain(&archive, &out, &free);
    assert!(
        !text(&plain_run).contains("Waiting for"),
        "{}",
        text(&plain_run)
    );
    assert_eq!(waited.status.code(), Some(3));
    assert_eq!(plain_run.status.code(), Some(3));
    assert!(after_wait == state(&archive, &out), "the state differs");

    fs::write(&free, "1000000000000").unwrap();
    assert_ok(&plain(&archive, &out, &free));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// The same for a run whose disk fills while it writes, and not only for one
/// that is short as it resumes.
#[test]
fn a_disk_that_fills_with_a_snapshot_is_waited_for() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = zip_of(tmp.path(), "game.zip", &files);
    let out = tmp.path().join("out");
    let free = tmp.path().join("free");
    fs::write(&free, "1000000000000").unwrap();

    let full = ("HATCHZIP_FULL_ABOVE", "0");
    let short = ("HATCHZIP_SNAPSHOT_WAIT_MS", "300");
    let waited = start(&archive, &out, &[], &[SNAPSHOT, short, full], &free)
        .wait_with_output()
        .unwrap();
    let said = text(&waited);
    assert_eq!(waited.status.code(), Some(1), "{said}");
    assert!(said.contains(HELD), "{said}");
    assert!(said.contains("Gave up waiting"), "{said}");

    assert_ok(&plain(&archive, &out, &free));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Ctrl+C ends a wait nobody asked for like any other.
#[cfg(unix)]
#[test]
fn ctrl_c_stops_a_wait_for_a_snapshot() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let mut child = start(&archive, &out, &[], &[SNAPSHOT], &free);
    let (said, err) = until_waiting(&mut child);
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let (done, said) = finish(child, err, said);
    assert_eq!(done.status.code(), Some(130), "{said}");

    fs::write(&free, "1000000000000").unwrap();
    assert_ok(&plain(&archive, &out, &free));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn the_time_limit_is_checked() {
    for bad in ["--wait-for-space=0", "--wait-for-space=soon"] {
        let out = hatchzip(&["extract", "x.zip", bad], &[]);
        assert_eq!(out.status.code(), Some(2), "{bad}");
    }
}
