//! `extract --wait-for-space`: a run that stops for want of space waits
//! for it and resumes, and one that gives up leaves what running it
//! without the option leaves. The free space is faked with a file the test
//! rewrites while the run waits.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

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

fn resume(archive: &Path, out: &Path, wait: &str, free: &Path) -> std::process::Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
    cmd.args([
        "extract",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--keep-free",
        "0",
        "--yes",
        wait,
    ])
    .env("HATCHZIP_STATE_DIR", state_dir())
    .env("HATCHZIP_FREE_FILE", free)
    .env("HATCHZIP_WAIT_POLL_MS", "100")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd.spawn().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn waits_then_completes_when_space_appears() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let (archive, out) = started(tmp.path(), &files);
    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();

    let child = resume(&archive, &out, "--wait-for-space=1m", &free);
    std::thread::sleep(Duration::from_millis(1500));
    fs::write(&free, "1000000000000").unwrap();
    let done = child.wait_with_output().unwrap();

    assert_ok(&done);
    let said = text(&done);
    assert!(said.contains("Waiting for"), "{said}");
    assert!(said.contains("more free space"), "{said}");
    assert!(said.contains("Resuming"), "{said}");
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn gives_up_at_the_limit_and_stays_resumable() {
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

    // Without the option the same run exits the same way.
    let plain = hatchzip(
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
    );
    assert_eq!(waited.status.code(), plain.status.code());
    assert_eq!(waited.status.code(), Some(3));

    // Space comes back: the same command finishes it.
    fs::write(&free, "1000000000000").unwrap();
    let rest = hatchzip(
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
    );
    assert_ok(&rest);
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
