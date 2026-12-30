mod common;

use common::*;
use std::fs;
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

fn once(dir: &Path, settle: &str, flags: &[&str]) {
    let mut args = vec![
        "watch",
        dir.to_str().unwrap(),
        "--once",
        "--settle",
        settle,
        "--keep-free",
        "0",
    ];
    args.extend(flags);
    assert_ok(&hatchzip(&args, &[]));
}

fn receipts(dir: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(dir.join(".hatchzip-watch.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn keeps_the_archive_and_remembers_it_after_restart() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let archive = zip_of(dir, "bundle.zip", &files);
    let original = fs::read(&archive).unwrap();
    once(dir, "0", &[]);
    assert_tree(&dir.join("bundle"), &files);
    assert_eq!(fs::read(&archive).unwrap(), original);
    fs::remove_dir_all(dir.join("bundle")).unwrap();
    once(dir, "0", &["--in-place"]);
    assert!(!dir.join("bundle").exists());
    assert!(archive.exists());
    let log = receipts(dir);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["archive"], "bundle.zip");
    assert_eq!(log[0]["result"], "done");
    assert_eq!(log[0]["files"], files.len());
    assert_eq!(log[0]["bytes"], files.values().map(Vec::len).sum::<usize>());
    assert!(log[0]["duration_ms"].is_number());
}

#[test]
fn growth_restarts_the_settle_period_across_timer_runs() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let archive = zip_of(dir, "bundle.zip", &files);
    let bytes = fs::read(&archive).unwrap();
    fs::write(&archive, &bytes[..100]).unwrap();
    once(dir, "1", &[]);
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(&archive, bytes).unwrap();
    once(dir, "1", &[]);
    assert!(receipts(dir).is_empty());
    assert!(!dir.join("bundle").exists());
    std::thread::sleep(Duration::from_millis(1100));
    once(dir, "1", &[]);
    assert_tree(&dir.join("bundle"), &files);
}

#[test]
fn download_markers_and_locked_files_block_in_place_extraction() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let archive = zip_of(dir, "bundle.zip", &files);
    for suffix in ["zip.part", "crdownload", "zip.!qB", "tmp"] {
        let marker = archive.with_extension(suffix);
        fs::write(&marker, []).unwrap();
        once(dir, "0", &["--in-place"]);
        fs::remove_file(marker).unwrap();
        assert!(archive.exists());
    }
    let lock = fs::File::options().write(true).open(&archive).unwrap();
    lock.try_lock().unwrap();
    once(dir, "0", &["--in-place"]);
    assert!(receipts(dir).is_empty());
    drop(lock);
    let output = dir.join("out");
    once(dir, "0", &["--in-place", "-o", output.to_str().unwrap()]);
    assert_consumed(&archive);
    assert_tree(&output.join("bundle"), &files);
}

#[test]
fn missing_middle_or_final_volume_waits() {
    for missing in ["002", "003"] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let files = sample_files();
        let first = split_up(&zip_of(dir, "bundle.zip", &files), 3);
        let part = first.with_extension(missing);
        let bytes = fs::read(&part).unwrap();
        fs::remove_file(&part).unwrap();
        once(dir, "0", &["--in-place"]);
        assert!(receipts(dir).is_empty());
        assert!(!dir.join("bundle").exists());
        fs::write(&part, bytes).unwrap();
        once(dir, "0", &["--in-place"]);
        assert_tree(&dir.join("bundle"), &files);
        assert!(!first.exists());
        assert!(!part.exists());
    }
}

#[test]
fn failed_file_is_only_retried_when_changed() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("bundle.zip"), b"broken").unwrap();
    assert!(
        !hatchzip(
            &["watch", dir.to_str().unwrap(), "--once", "--settle", "0"],
            &[]
        )
        .status
        .success()
    );
    once(dir, "0", &[]);
    let log = receipts(dir);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["result"], "failed");
    assert!(log[0]["reason"].is_string());
    let files = sample_files();
    zip_of(dir, "bundle.zip", &files);
    once(dir, "0", &[]);
    assert_tree(&dir.join("bundle"), &files);
    assert_eq!(receipts(dir).len(), 2);
}

#[test]
fn resumes_a_killed_extraction() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let archive = zip_of(dir, "bundle.zip", &files);
    let args = [
        "watch",
        dir.to_str().unwrap(),
        "--once",
        "--in-place",
        "--settle",
        "0",
        "--keep-free",
        "0",
    ];
    let crash = hatchzip(
        &args,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "5"),
        ],
    );
    assert!(!crash.status.success());
    assert!(dir.join("bundle.zip.hatchzip").exists());
    assert!(receipts(dir).is_empty());
    assert_ok(&hatchzip(&args, &[]));
    assert_consumed(&archive);
    assert_tree(&dir.join("bundle"), &files);
    assert_eq!(receipts(dir).len(), 1);
}

#[test]
fn native_split_zip_waits_for_its_index() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let first = split_zip_of(dir, &files, &Split::default());
    let index = first.with_extension("zip");
    let bytes = fs::read(&index).unwrap();
    fs::remove_file(&index).unwrap();
    once(dir, "0", &[]);
    assert!(receipts(dir).is_empty());
    fs::write(index, bytes).unwrap();
    once(dir, "0", &[]);
    assert_tree(&dir.join("game"), &files);
    assert_eq!(receipts(dir).len(), 1);
}
