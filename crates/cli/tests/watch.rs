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
    once(dir, "0", &[]);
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
fn download_markers_and_locked_files_block_extraction() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let archive = zip_of(dir, "bundle.zip", &files);
    for suffix in [
        "zip.part",
        "zip.part.1",
        "crdownload",
        "zip.!qB",
        "tmp",
        "zip.aria2",
        "zip.st",
        "zip.partial",
        "zip.download",
    ] {
        let marker = archive.with_extension(suffix);
        fs::write(&marker, []).unwrap();
        once(dir, "0", &[]);
        fs::remove_file(marker).unwrap();
        assert!(archive.exists());
    }
    let lock = fs::File::options().write(true).open(&archive).unwrap();
    lock.try_lock().unwrap();
    once(dir, "0", &[]);
    assert!(receipts(dir).is_empty());
    drop(lock);
    // Not a downloader's record: it sits beside no archive of that name.
    fs::write(archive.with_extension("st"), []).unwrap();
    let output = dir.join("out");
    once(dir, "0", &["-o", output.to_str().unwrap()]);
    assert!(archive.exists());
    assert_no_side_files(&archive);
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
        once(dir, "0", &[]);
        assert!(receipts(dir).is_empty());
        assert!(!dir.join("bundle").exists());
        fs::write(&part, bytes).unwrap();
        once(dir, "0", &[]);
        assert_tree(&dir.join("bundle"), &files);
        assert!(first.exists());
        assert!(part.exists());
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
    assert!(archive.exists());
    assert_no_side_files(&archive);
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

#[test]
fn watch_never_removes_an_active_download() {
    use std::io::Write;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let archive = targz_of(dir, "live.tar.gz", &sample_files());
    let bytes = fs::read(&archive).unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&archive).unwrap();
    let run = hatchzip(
        &["watch", dir.to_str().unwrap(), "--once", "--in-place"],
        &[],
    );
    assert_eq!(run.status.code(), Some(2));
    once(dir, "0", &[]);
    writer.write_all(b"next member").unwrap();
    assert_eq!(
        fs::read(&archive).unwrap(),
        [bytes.as_slice(), b"next member"].concat()
    );
}

#[test]
fn computed_output_never_follows_a_link() {
    for custom in [false, true] {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let dir = tmp.path();
        zip_of(dir, "game.zip", &sample_files());
        let parent = if custom {
            dir.join("out")
        } else {
            dir.to_owned()
        };
        fs::create_dir_all(&parent).unwrap();
        if !dangling_link(outside.path(), &parent.join("game")) {
            return;
        }
        let mut args = vec!["watch", dir.to_str().unwrap(), "--once", "--settle", "0"];
        if custom {
            args.extend(["-o", parent.to_str().unwrap()]);
        }
        let run = hatchzip(&args, &[]);
        assert_eq!(run.status.code(), Some(1));
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        assert!(
            receipts(dir)[0]["reason"]
                .as_str()
                .unwrap()
                .contains("link")
        );
    }
}

#[test]
fn same_size_and_mtime_do_not_hide_a_new_file() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let path = zip_of(dir, "game.zip", &files);
    once(dir, "0", &[]);
    fs::remove_dir_all(dir.join("game")).unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    let replacement = dir.join("other");
    fs::copy(&path, &replacement).unwrap();
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::remove_file(&path).unwrap();
    fs::rename(replacement, path).unwrap();
    once(dir, "0", &[]);
    assert_tree(&dir.join("game"), &files);
    assert_eq!(receipts(dir).len(), 2);
}

#[test]
fn invalid_state_is_set_aside_without_following_links() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let path = dir.join(".hatchzip-watch.json");
    let target = dir.join("target");
    fs::write(&target, "{}").unwrap();
    for bad in ["invalid", "huge", "link"] {
        match bad {
            "huge" => fs::File::create(&path).unwrap().set_len(16 << 20).unwrap(),
            "link" if !dangling_link(&target, &path) => return,
            "link" => (),
            _ => fs::write(&path, "bad json").unwrap(),
        }
        let out = hatchzip(&["watch", dir.to_str().unwrap(), "--once"], &[]);
        assert_ok(&out);
        assert!(String::from_utf8_lossy(&out.stderr).contains("warning:"));
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
    }
}

#[test]
fn old_timestamps_survive_restart() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let path = zip_of(dir, "old.zip", &sample_files());
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH - Duration::from_secs(86400))
        .unwrap();
    once(dir, "0", &[]);
    once(dir, "0", &[]);
    assert_eq!(receipts(dir).len(), 1);
}

#[cfg(unix)]
#[test]
fn unreadable_archive_is_reported_once() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let path = zip_of(dir, "game.zip", &sample_files());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&path).is_ok() {
        return;
    }
    let out = hatchzip(
        &["watch", dir.to_str().unwrap(), "--once", "--settle", "0"],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    once(dir, "0", &[]);
    let log = receipts(dir);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["result"], "failed");
    assert!(
        log[0]["reason"]
            .as_str()
            .unwrap()
            .contains("checking game.zip")
    );
}

#[test]
fn interrupted_job_does_not_adopt_another_journal() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let path = zip_of(dir, "game.zip", &sample_files());
    let args = [
        "watch",
        dir.to_str().unwrap(),
        "--once",
        "--settle",
        "0",
        "--keep-free",
        "0",
    ];
    let crash = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "after-journal")]);
    assert!(!crash.status.success());
    let journal = dir.join("game.zip.hatchzip");
    let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    doc["watch_id"] = "another".into();
    let changed = serde_json::to_vec(&doc).unwrap();
    fs::write(&journal, &changed).unwrap();
    assert_eq!(hatchzip(&args, &[]).status.code(), Some(1));
    assert_eq!(fs::read(&journal).unwrap(), changed);
    assert_eq!(receipts(dir)[0]["result"], "failed");
    fs::remove_file(journal).unwrap();
    fs::remove_file(path).unwrap();
    assert_ok(&hatchzip(&args, &[]));
    assert_eq!(
        fs::read_to_string(dir.join(".hatchzip-watch.json")).unwrap(),
        "{}"
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_cannot_block_loading_state() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join(".hatchzip-watch.json");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    once(tmp.path(), "0", &[]);
    assert!(!path.exists());
}

#[test]
fn log_rotation_keeps_the_previous_receipts() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::File::create(dir.join(".hatchzip-watch.jsonl"))
        .unwrap()
        .set_len(8 << 20)
        .unwrap();
    zip_of(dir, "game.zip", &sample_files());
    once(dir, "0", &[]);
    assert_eq!(receipts(dir).len(), 1);
    assert_eq!(
        dir.join(".hatchzip-watch.jsonl.1")
            .metadata()
            .unwrap()
            .len(),
        8 << 20
    );
}

#[test]
fn interrupted_cleanup_reports_missing_journal_once() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let path = zip_of(dir, "game.zip", &files);
    let args = [
        "watch",
        dir.to_str().unwrap(),
        "--once",
        "--settle",
        "0",
        "--keep-free",
        "0",
    ];
    let crash = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "removed-journal")]);
    assert!(!crash.status.success());
    let [journal, tail] = side_files(&path);
    assert!(!journal.exists() && tail.exists());
    assert_eq!(hatchzip(&args, &[]).status.code(), Some(1));
    assert_ok(&hatchzip(&args, &[]));
    let log = receipts(dir);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["result"], "failed");
    let reason = log[0]["reason"].as_str().unwrap();
    assert!(reason.contains("journal is missing") && reason.contains("Check the output"));
    assert!(tail.exists());
    assert_tree(&dir.join("game"), &files);
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(".hatchzip-watch.json")).unwrap()).unwrap();
    assert!(state["game.zip"]["status"]["failed"].is_string());
}

#[test]
fn replacement_after_crash_is_not_claimed_by_the_old_job() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let path = zip_of(dir, "game.zip", &files);
    let args = [
        "watch",
        dir.to_str().unwrap(),
        "--once",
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
        ],
    );
    assert!(!crash.status.success());
    let [journal, tail] = side_files(&path);
    let before = fs::read(&journal).unwrap();
    let saved = dir.join("original");
    fs::create_dir(&saved).unwrap();
    fs::rename(&path, saved.join("game.zip")).unwrap();
    zip_of(dir, "game.zip", &files);
    assert_eq!(hatchzip(&args, &[]).status.code(), Some(1));
    assert_ok(&hatchzip(&args, &[]));
    assert_eq!(fs::read(&journal).unwrap(), before);
    let log = receipts(dir);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["result"], "failed");
    assert!(log[0]["reason"].as_str().unwrap().contains("rename"));
    for p in [journal, tail, folders_file(&path)] {
        if p.exists() {
            fs::rename(&p, saved.join(p.file_name().unwrap())).unwrap();
        }
    }
    fs::rename(dir.join("game"), saved.join("game")).unwrap();
    assert_ok(&hatchzip(&args, &[]));
    assert_tree(&dir.join("game"), &files);
    assert_eq!(receipts(dir)[1]["result"], "done");
}

#[test]
fn a_title_with_part_in_it_is_not_a_download_marker() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    for name in ["Movie.Part.1.zip", "Story.Part.Two.zip", "old.tmp.zip"] {
        zip_of(dir, name, &files);
    }
    once(dir, "0", &[]);
    for folder in ["Movie.Part.1", "Story.Part.Two", "old.tmp"] {
        assert_tree(&dir.join(folder), &files);
    }
}

#[test]
fn split_archives_with_part_or_tmp_in_their_title_extract() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    split_up(&zip_of(dir, "Movie.Part.1.zip", &files), 3);
    split_up(&zip_of(dir, "old.tmp.zip", &files), 3);
    let whole = zip_of(dir, "whole.zip", &files);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    write_split_zip(
        dir,
        "Story.Part.Two",
        &split_zip_segments(&bytes, &Split::default()),
        false,
    );
    once(dir, "0", &[]);
    for folder in ["Movie.Part.1", "old.tmp", "Story.Part.Two"] {
        assert_tree(&dir.join(folder), &files);
    }
}

#[test]
fn download_markers_still_block_titles_with_part_or_tmp() {
    let files = sample_files();

    // Single archive with "Part" in its title.
    {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        zip_of(dir, "Movie.Part.1.zip", &files);
        for marker_name in [
            "Movie.Part.1.zip.aria2",
            "Movie.Part.1.zip.st",
            "Movie.Part.1.zip.part",
            "Movie.Part.1.zip.part.1",
            "Movie.Part.1.zip.crdownload",
            "Movie.Part.1.zip.!qB",
            "Movie.Part.1.zip.tmp",
            "Movie.Part.1.crdownload",
            "Movie.Part.1.tmp",
        ] {
            let marker = dir.join(marker_name);
            fs::write(&marker, []).unwrap();
            once(dir, "0", &[]);
            fs::remove_file(&marker).unwrap();
            assert!(
                receipts(dir).is_empty() && !dir.join("Movie.Part.1").exists(),
                "{marker_name} did not block Movie.Part.1.zip"
            );
        }
        once(dir, "0", &[]);
        assert_tree(&dir.join("Movie.Part.1"), &files);
    }

    // Single archive with "tmp" in its title.
    {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        zip_of(dir, "old.tmp.zip", &files);
        for marker_name in ["old.tmp.zip.aria2", "old.tmp.zip.part", "old.tmp.zip.tmp"] {
            let marker = dir.join(marker_name);
            fs::write(&marker, []).unwrap();
            once(dir, "0", &[]);
            fs::remove_file(&marker).unwrap();
            assert!(
                receipts(dir).is_empty() && !dir.join("old.tmp").exists(),
                "{marker_name} did not block old.tmp.zip"
            );
        }
        once(dir, "0", &[]);
        assert_tree(&dir.join("old.tmp"), &files);
    }

    // Numbered and native split archives with "Part" in their title.
    {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        split_up(&zip_of(dir, "Movie.Part.2.zip", &files), 3);
        for marker_name in [
            "Movie.Part.2.zip.002.aria2",
            "Movie.Part.2.zip.002.part",
            "Movie.Part.2.zip.002.part.1",
        ] {
            let marker = dir.join(marker_name);
            fs::write(&marker, []).unwrap();
            once(dir, "0", &[]);
            fs::remove_file(&marker).unwrap();
            assert!(
                receipts(dir).is_empty() && !dir.join("Movie.Part.2").exists(),
                "{marker_name} did not block Movie.Part.2.zip.001"
            );
        }
        once(dir, "0", &[]);
        assert_tree(&dir.join("Movie.Part.2"), &files);
    }

    {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let whole = zip_of(dir, "whole.zip", &files);
        let bytes = fs::read(&whole).unwrap();
        fs::remove_file(&whole).unwrap();
        write_split_zip(
            dir,
            "Story.Part.Two",
            &split_zip_segments(&bytes, &Split::default()),
            false,
        );
        for marker_name in ["Story.Part.Two.z01.aria2", "Story.Part.Two.z01.part"] {
            let marker = dir.join(marker_name);
            fs::write(&marker, []).unwrap();
            once(dir, "0", &[]);
            fs::remove_file(&marker).unwrap();
            assert!(
                receipts(dir).is_empty() && !dir.join("Story.Part.Two").exists(),
                "{marker_name} did not block Story.Part.Two.z01"
            );
        }
        once(dir, "0", &[]);
        assert_tree(&dir.join("Story.Part.Two"), &files);
    }
}
