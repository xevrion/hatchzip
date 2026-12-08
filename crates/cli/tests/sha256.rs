//! `extract --sha256`: the archive is compared with the hash before
//! anything is modified.

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

use common::*;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn files() -> Files {
    let mut files = Files::new();
    files.insert("one.txt".into(), noise(20_000, 1));
    files.insert("sub/two.txt".into(), noise(20_000, 2));
    files.insert("three.txt".into(), noise(20_000, 3));
    files
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn run(archive: &Path, out: &Path, sha: &str, env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--sha256",
            sha,
        ],
        env,
    )
}

#[test]
fn a_matching_hash_extracts() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap());
    let out = tmp.path().join("out");

    // Upper case is the same hash.
    let done = run(&archive, &out, &sha.to_uppercase(), &[]);
    assert_ok(&done);
    assert!(String::from_utf8_lossy(&done.stdout).contains("SHA-256 matches"));
    assert_tree(&out, &files());
    assert_consumed(&archive);
}

#[test]
fn a_different_hash_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = snapshot(&archive);
    let out = tmp.path().join("out");

    let run = run(&archive, &out, &hex(b"something else"), &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("SHA-256 does not match"), "{stderr}");
    assert!(stderr.contains("Nothing was modified"), "{stderr}");
    assert_unchanged(&before);
    assert_no_side_files(&archive);
    assert!(!out.exists(), "the output folder should not exist");
}

#[test]
fn a_split_set_is_hashed_as_its_volumes_joined() {
    let tmp = TempDir::new().unwrap();
    let whole = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&whole).unwrap());
    let first = split_up(&whole, 3);
    let before = snapshot(&first);
    assert_eq!(before.len(), 3);
    let out = tmp.path().join("out");

    // The hash of the first volume alone is not the set's.
    let wrong = run(&first, &out, &hex(&before[0].1), &[]);
    assert!(!wrong.status.success());
    assert_unchanged(&before);
    assert_no_side_files(&first);

    assert_ok(&run(&first, &out, &sha, &[]));
    assert_tree(&out, &files());
}

#[test]
fn a_resumed_extraction_skips_the_check() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap());
    let out = tmp.path().join("out");

    let crashed = run(
        &archive,
        &out,
        &sha,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    assert!(side_files(&archive)[0].exists());

    // The archive is cut now, so this hash cannot match, and is not asked to.
    let resumed = run(&archive, &out, &sha, &[]);
    assert_ok(&resumed);
    let stdout = String::from_utf8_lossy(&resumed.stdout);
    assert!(stdout.contains("Skipping --sha256"), "{stdout}");
    assert_tree(&out, &files());
    assert_consumed(&archive);
}

#[test]
fn bad_hex_is_refused_before_anything_is_read() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = snapshot(&archive);
    let out = tmp.path().join("out");

    for bad in ["", "abc", &"z".repeat(64), &"a".repeat(63)] {
        let run = run(&archive, &out, bad, &[]);
        assert!(!run.status.success(), "{bad:?}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("64 hexadecimal digits"), "{stderr}");
    }
    assert_unchanged(&before);
    assert_no_side_files(&archive);
}

#[test]
fn two_archives_cannot_share_one_hash() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let (one, two) = (tar_of(&a, "a.tar", &files()), tar_of(&b, "b.tar", &files()));
    let before = [snapshot(&one), snapshot(&two)];
    let sha = hex(&fs::read(&one).unwrap());

    let run = hatchzip(
        &[
            "extract",
            one.to_str().unwrap(),
            two.to_str().unwrap(),
            "--sha256",
            &sha,
            "--yes",
        ],
        &[],
    );
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("one archive"));
    assert_unchanged(&before[0]);
    assert_unchanged(&before[1]);
}
