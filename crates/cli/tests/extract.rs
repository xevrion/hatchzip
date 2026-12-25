//! End to end tests for ZIP, the reference format: build real archives, run
//! the real binary, compare what lands on disk with what went in.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

fn build_zip(dir: &Path, files: &Files) -> PathBuf {
    build_zip_with(dir, files, false)
}

/// Each file gets a compression method in turn, so every decoder is covered.
/// `zip64` forces ZIP64 records on every entry, as archives over 4 GB have.
fn build_zip_with(dir: &Path, files: &Files, zip64: bool) -> PathBuf {
    let methods = [
        CompressionMethod::Stored,
        CompressionMethod::Deflated,
        CompressionMethod::Zstd,
        CompressionMethod::Bzip2,
    ];
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory("game/saves/", SimpleFileOptions::default())
        .unwrap();
    for (i, (name, data)) in files.iter().enumerate() {
        let opts = SimpleFileOptions::default()
            .compression_method(methods[i % methods.len()])
            .unix_permissions(0o640)
            .large_file(zip64);
        zip.start_file(name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    let path = dir.join("game.zip");
    fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    path
}

#[test]
fn extracts_every_method_and_deletes_the_archive() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn extracts_zip64_archives_and_resumes_them() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip_with(tmp.path(), &files, true);
    let out = tmp.path().join("out");
    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "5"),
    ];

    assert!(!extract(&archive, &out, &crash).status.success());
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// The folders made for the output are flushed in the folders above them
/// before anything is cut: a failed flush stops the run with the archive
/// whole. Only folders the run makes are flushed.
#[test]
fn new_output_folders_are_flushed_before_the_archive_is_cut() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    let before = snapshot(&archive);
    let out = tmp.path().join("new/deeper/out");
    let fail = [("HATCHZIP_FAIL_OUTPUT_FOLDER_FLUSH", "1")];

    let failed = extract(&archive, &out, &fail);
    assert!(!failed.status.success(), "a failed flush must stop the run");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("simulated output folder flush failure"),
        "{stderr}"
    );
    assert_unchanged(&before);
    assert!(!out.exists());

    let retried = extract(&archive, &out, &fail);
    assert!(
        !retried.status.success(),
        "a retried failed flush must stop the run"
    );
    let retried_stderr = String::from_utf8_lossy(&retried.stderr);
    assert!(
        retried_stderr.contains("simulated output folder flush failure"),
        "{retried_stderr}"
    );
    assert_unchanged(&before);

    let existing = tmp.path().join("existing");
    fs::create_dir(&existing).unwrap();
    let other = build_zip(&existing, &files);
    assert_ok(&extract(&other, &existing, &fail));
    assert_consumed(&other);

    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn many_small_batches_give_the_same_result() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn resumes_after_a_crash_at_any_point() {
    for point in ["after-extract", "after-journal"] {
        for after in [0, 1, 7, 30] {
            let tmp = TempDir::new().unwrap();
            let files = sample_files();
            let archive = build_zip(tmp.path(), &files);
            let original = fs::metadata(&archive).unwrap().len();
            let out = tmp.path().join("out");
            let after = after.to_string();

            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ],
            );
            assert!(
                !crashed.status.success(),
                "{point}#{after} should have crashed"
            );
            let left = fs::metadata(&archive).unwrap().len();
            assert!(left <= original, "{point}#{after}: archive grew");
            for p in side_files(&archive) {
                assert!(p.exists(), "{point}#{after}: {} is missing", p.display());
            }

            assert_ok(&extract(&archive, &out, &[]));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A kill leaves the files of a batch that was written but not journaled
/// whole; a power cut need not. Where a batch's files become durable
/// together, when the batch is flushed, a cut before that can leave any of
/// them under its real name with its length and none of its data, or with
/// nothing in it. Both are put there in place of what the killed run left,
/// and the next run and `restore` must go by the journal alone.
#[test]
fn files_a_power_cut_emptied_before_their_commit_are_extracted_again() {
    fn files_below(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => files_below(&path, found),
                false => found.push(path),
            }
        }
    }

    for (keeps_length, then) in [(true, "extract"), (false, "extract"), (true, "restore")] {
        let tmp = TempDir::new().unwrap();
        let files = sample_files();
        let archive = build_zip(tmp.path(), &files);
        let whole = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");

        // The first batch holds every entry, so nothing is journaled yet.
        let crashed = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "after-extract")]);
        assert!(!crashed.status.success(), "{then}: should have crashed");
        let mut written = Vec::new();
        files_below(&out, &mut written);
        assert_eq!(written.len(), files.len(), "{then}: the batch is not whole");
        for path in &written {
            let len = fs::metadata(path).unwrap().len();
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            if keeps_length {
                file.set_len(len).unwrap();
            }
        }

        if then == "restore" {
            assert_ok(&hatchzip(&["restore", archive.to_str().unwrap()], &[]));
            assert_no_side_files(&archive);
            assert!(
                fs::read(&archive).unwrap() == whole,
                "the restored archive is not the one that was extracted"
            );
        }
        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

#[test]
fn an_output_file_that_disappears_mid_run_is_extracted_again() {
    // The second name also covers spaces, non-ASCII and a folder, in the
    // debug-only knob's value.
    for removed in ["game/data/big.pak", "game/naïve résumé/日本語.txt"] {
        let tmp = TempDir::new().unwrap();
        let files = sample_files();
        let archive = build_zip(tmp.path(), &files);
        let out = tmp.path().join("out");
        // The debug-only knob removes the file after its batch is on disk
        // and before the run checks it, as antivirus software might.
        let env = [
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_REMOVE_AFTER_EXTRACT", removed),
        ];

        let run = extract(&archive, &out, &env);
        let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
        assert!(
            !run.status.success(),
            "{removed}: the run should have stopped"
        );
        assert!(stderr.contains(removed), "{removed}: {stderr}");
        assert!(stderr.contains("disappeared"), "{removed}: {stderr}");
        assert!(
            archive.exists(),
            "{removed}: the archive must not be consumed"
        );
        for p in side_files(&archive) {
            assert!(p.exists(), "{removed}: {} is missing", p.display());
        }

        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Where the entry `name` ends in the archive: a cut below this would have
/// taken some of it.
fn entry_end(archive: &Path, name: &str) -> u64 {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let entry = zip.by_name(name).unwrap();
    entry.data_start().unwrap() + entry.compressed_size()
}

/// A file that is removed, cut short or replaced by another of the same
/// length after its batch reached the disk stops the run before the journal
/// claims it, with its entry still whole in the archive, and the next run
/// extracts it again.
#[test]
fn a_file_changed_before_its_bytes_are_cut_stops_the_run_and_is_extracted_again() {
    let cases = [
        ("HATCHZIP_REMOVE_AFTER_EXTRACT", "disappeared"),
        (
            "HATCHZIP_TRUNCATE_AFTER_EXTRACT",
            "changed while it was extracted",
        ),
        ("HATCHZIP_REPLACE_AFTER_EXTRACT", "does not read back"),
    ];
    // Stored, deflated and bzip2 entries, the last one in a folder whose
    // name has spaces and goes beyond ASCII.
    let names = [
        "game/data/big.pak",
        "game/many/file07.txt",
        "game/naïve résumé/日本語.txt",
    ];
    for (knob, says) in cases {
        for name in names {
            // One entry a batch, so the entries after this one are cut off
            // before its turn comes, and all in one batch, so nothing is.
            for one_by_one in [true, false] {
                let what = format!("{knob}={name}, one by one: {one_by_one}");
                let tmp = TempDir::new().unwrap();
                let files = sample_files();
                let archive = build_zip(tmp.path(), &files);
                let original = fs::read(&archive).unwrap();
                let end = entry_end(&archive, name);
                let out = tmp.path().join("out");
                let mut env = vec![(knob, name)];
                if one_by_one {
                    env.push(("HATCHZIP_BATCH_ENTRIES", "1"));
                }

                let run = extract(&archive, &out, &env);
                let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
                assert!(!run.status.success(), "{what}: the run should have stopped");
                assert!(stderr.contains(name), "{what}: {stderr}");
                assert!(stderr.contains(says), "{what}: {stderr}");
                for p in side_files(&archive) {
                    assert!(p.exists(), "{what}: {} is missing", p.display());
                }
                let left = fs::read(&archive).unwrap();
                assert!(
                    left.len() as u64 >= end,
                    "{what}: the archive was cut to {}, into an entry that ends at {end}",
                    left.len()
                );
                assert!(
                    left == original[..left.len()],
                    "{what}: what is left of the archive changed"
                );
                let journal: serde_json::Value =
                    serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
                let committed = journal["committed_len"].as_u64().unwrap();
                assert!(
                    committed >= end,
                    "{what}: the journal claims the archive down to {committed}"
                );
                if !one_by_one {
                    assert_eq!(left.len(), original.len(), "{what}: the archive was cut");
                }

                if knob == "HATCHZIP_REPLACE_AFTER_EXTRACT" {
                    let replaced = fs::read(out.join(name)).unwrap();
                    let refused = extract(&archive, &out, &[]);
                    assert!(!refused.status.success(), "{what}: should refuse on resume");
                    let err = String::from_utf8_lossy(&refused.stderr).replace('\\', "/");
                    assert!(err.contains(name), "{what}: {err}");
                    assert!(err.contains("does not match"), "{what}: {err}");
                    assert_eq!(
                        fs::read(out.join(name)).unwrap(),
                        replaced,
                        "{what}: replaced file should be untouched"
                    );
                    fs::remove_file(out.join(name)).unwrap();
                }
                assert_ok(&extract(&archive, &out, &[]));
                assert_tree(&out, &files);
                assert_consumed(&archive);
            }
        }
    }
}

/// The message for a file that is gone names two ways on: allow the file and
/// run again, which the test above takes, or `restore`. This one takes the
/// second, with entries already cut off behind the file: the archive is a
/// normal one again and still holds the entry, and `--keep-archive` then
/// extracts what is left without cutting anything.
#[test]
fn the_way_back_a_failed_read_back_names_works() {
    let name = "game/data/big.pak";
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    let original = fs::metadata(&archive).unwrap().len();
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());

    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_REMOVE_AFTER_EXTRACT", name),
    ];
    let run = extract(&archive, &out, &env);
    let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    assert!(!run.status.success(), "the run should have stopped");
    assert!(stderr.contains("nothing more was cut"), "{stderr}");
    assert!(
        stderr.contains("If you trust this archive, allow the file or exclude the output folder"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`hatchzip restore` makes what is left a normal archive again"),
        "{stderr}"
    );
    assert!(
        fs::metadata(&archive).unwrap().len() < original,
        "nothing was cut before the file's turn, so this shows less than it should"
    );

    assert_ok(&hatchzip(&["restore", a], &[]));
    assert_no_side_files(&archive);
    let before = snapshot(&archive);
    let mut zip = zip::ZipArchive::new(fs::File::open(&archive).unwrap()).unwrap();
    let mut held = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name(name).unwrap(), &mut held).unwrap();
    assert!(held == files[name], "the restored archive lost {name}");
    drop(zip);

    let kept = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    );
    assert_ok(&kept);
    assert_tree(&out, &files);
    assert_unchanged(&before);
}

/// `HATCHZIP_NO_READ_BACK=1` is the troubleshooting switch that leaves the
/// read back out: files are then only checked for being there with their
/// length, so a file replaced by another of the same length passes and the
/// archive is cut behind it, while one that is gone still stops the run.
#[test]
fn the_troubleshooting_switch_leaves_only_the_check_for_presence_and_length() {
    let off = ("HATCHZIP_NO_READ_BACK", "1");
    let name = "game/data/big.pak";
    for one_by_one in [true, false] {
        let what = format!("one by one: {one_by_one}");
        let batch = one_by_one.then_some(("HATCHZIP_BATCH_ENTRIES", "1"));
        let tmp = TempDir::new().unwrap();
        let files = sample_files();
        let archive = build_zip(tmp.path(), &files);
        let out = tmp.path().join("out");
        let mut env = vec![off, ("HATCHZIP_REPLACE_AFTER_EXTRACT", name)];
        env.extend(batch);

        assert_ok(&extract(&archive, &out, &env));
        assert_consumed(&archive);
        let got = fs::read(out.join(name)).unwrap();
        let mut expected = files[name].clone();
        assert!(got != expected, "{what}: the file was not replaced");
        let last = expected.last_mut().unwrap();
        *last = !*last;
        assert!(got == expected, "{what}: more than its last byte differs");

        let tmp = TempDir::new().unwrap();
        let archive = build_zip(tmp.path(), &files);
        let end = entry_end(&archive, name);
        let out = tmp.path().join("out");
        let mut env = vec![off, ("HATCHZIP_REMOVE_AFTER_EXTRACT", name)];
        env.extend(batch);
        let run = extract(&archive, &out, &env);
        let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
        assert!(!run.status.success(), "{what}: the run should have stopped");
        assert!(stderr.contains(name), "{what}: {stderr}");
        assert!(stderr.contains("disappeared"), "{what}: {stderr}");
        let left = fs::metadata(&archive).unwrap().len();
        assert!(left >= end, "{what}: the archive was cut to {left}");

        assert_ok(&extract(&archive, &out, &[off]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

#[test]
fn resuming_twice_in_a_row_is_harmless() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    let out = tmp.path().join("out");
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
    ];

    assert!(!extract(&archive, &out, &env).status.success());
    assert!(!extract(&archive, &out, &env).status.success());
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
}

#[test]
fn check_and_test_change_nothing() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let before = fs::read(&archive).unwrap();
    let a = archive.to_str().unwrap();

    assert_ok(&hatchzip(&["check", a, "--keep-free", "0"], &[]));
    assert_ok(&hatchzip(&["test", a], &[]));
    assert_eq!(fs::read(&archive).unwrap(), before);
    for p in side_files(&archive) {
        assert!(!p.exists());
    }
}

#[test]
fn refuses_to_start_without_enough_space() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let before = fs::read(&archive).unwrap();
    let (a, o) = (archive.to_str().unwrap(), tmp.path().join("out"));

    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o.to_str().unwrap(),
            "--keep-free",
            "900TB",
            "-y",
        ],
        &[],
    );
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stdout).contains("Insufficient disk space"));
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(!o.exists());
}

#[test]
fn extracts_next_to_unrelated_files_and_leaves_them_alone() {
    let tmp = TempDir::new().unwrap();
    let mut files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("game/data")).unwrap();
    fs::write(out.join("mine.txt"), "keep me").unwrap();
    fs::write(out.join("game/data/notes.txt"), "mine too").unwrap();

    // A crashed run deletes uncommitted output on resume; that must never
    // reach files that were there before.
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-extract"),
        ("HATCHZIP_CRASH_AFTER", "10"),
    ];
    assert!(!extract(&archive, &out, &env).status.success());
    assert_ok(&extract(&archive, &out, &[]));

    files.insert("mine.txt".into(), b"keep me".to_vec());
    files.insert("game/data/notes.txt".into(), b"mine too".to_vec());
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn refuses_to_overwrite_an_existing_file() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("game/data")).unwrap();
    fs::write(out.join("game/data/small.pak"), "already here").unwrap();

    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("Use --replace to replace existing files")
    );
    assert_eq!(
        fs::read_to_string(out.join("game/data/small.pak")).unwrap(),
        "already here"
    );
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(!side_files(&archive)[0].exists());
}

#[test]
fn refuses_when_a_file_sits_where_a_folder_must_go() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("game")).unwrap();
    fs::write(out.join("game/many"), "a file, not a folder").unwrap();

    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("requires a folder"));
    assert!(archive.exists());
}

/// A file where the destination goes used to fail after the tail and the
/// journal were written, and the message promised a resume that would fail
/// the same way every time.
#[test]
fn refuses_a_file_at_the_destination_before_writing_anything() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let out = tmp.path().join("taken");
    fs::write(&out, "a file, not a folder").unwrap();
    let before = fs::read(&archive).unwrap();

    let run = extract(&archive, &out, &[]);
    assert_eq!(run.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("is a file, not a folder"), "{stderr}");
    assert!(!stderr.contains("Progress is saved"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_no_side_files(&archive);
    assert_eq!(fs::read_to_string(&out).unwrap(), "a file, not a folder");
}

#[test]
fn refuses_a_file_above_the_destination() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let above = tmp.path().join("taken");
    fs::write(&above, "a file, not a folder").unwrap();
    let out = above.join("out");
    let before = fs::read(&archive).unwrap();

    let run = extract(&archive, &out, &[]);
    assert_eq!(run.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("cannot be created") && stderr.contains("is a file, not a folder"),
        "{stderr}"
    );
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_no_side_files(&archive);
}

/// A dangling link at the path looks absent to `exists`, so it used to reach
/// the same failure after the journal was written. Windows needs Developer
/// Mode to create one; the test steps aside where the machine cannot.
#[test]
fn refuses_a_dangling_link_at_the_destination() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let out = tmp.path().join("dangling");
    if !dangling_link(&tmp.path().join("missing"), &out) {
        return;
    }
    let before = fs::read(&archive).unwrap();

    let run = extract(&archive, &out, &[]);
    assert_eq!(run.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("is not a folder"), "{stderr}");
    assert!(!stderr.contains("Progress is saved"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_no_side_files(&archive);
}

#[test]
fn refuses_paths_that_escape_the_output_folder() {
    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("../escaped.txt", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"nope").unwrap();
    let archive = tmp.path().join("evil.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let before = fs::read(&archive).unwrap();

    let run = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(!run.status.success());
    assert!(!tmp.path().join("escaped.txt").exists());
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// `dir/..` names the output folder itself. Extracted last, it failed only
/// after the rest of the archive had been consumed.
#[test]
fn refuses_a_name_that_resolves_to_the_output_folder() {
    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("dir/..", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"nope").unwrap();
    zip.start_file("keep.txt", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"keep").unwrap();
    let archive = tmp.path().join("evil.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let before = fs::read(&archive).unwrap();

    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("'dir/..'"));
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(!side_files(&archive)[0].exists());
}

#[test]
fn refuses_encrypted_archives_before_touching_them() {
    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, "pw");
    zip.start_file("secret.txt", opts).unwrap();
    zip.write_all(b"hidden").unwrap();
    let archive = tmp.path().join("locked.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let before = fs::read(&archive).unwrap();

    let run = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("password"));
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// Flips a byte inside the stored data of `name`.
fn corrupt(archive: &Path, files: &Files, name: &str) {
    let mut bytes = fs::read(archive).unwrap();
    let needle = &files[name][1000..1032];
    let at = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("stored data")
        + 5;
    bytes[at] ^= 0xFF;
    fs::write(archive, bytes).unwrap();
}

#[test]
fn verify_first_catches_damage_before_anything_is_deleted() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    // Sorted first in the map, so it's Stored and its bytes are findable.
    corrupt(&archive, &files, "game/config/settings.ini");
    let before = fs::read(&archive).unwrap();
    let (a, out) = (archive.to_str().unwrap(), tmp.path().join("out"));

    assert!(!hatchzip(&["test", a], &[]).status.success());
    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--verify-first",
            "-y",
        ],
        &[],
    );
    assert!(!run.status.success());
    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[test]
fn damage_found_midway_stops_without_losing_the_damaged_entry() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files);
    corrupt(&archive, &files, "game/config/settings.ini");
    let out = tmp.path().join("out");

    let run = extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("settings.ini"));
    // Everything after the damaged entry was extracted and freed; the
    // damaged one and everything before it is still in the archive.
    assert!(archive.exists());
    assert!(
        fs::read(&archive)
            .unwrap()
            .windows(9)
            .any(|w| w == b"volume=7\n")
    );
    assert!(!out.join("game/config/settings.ini").exists());
    assert!(!out.join("game/config/settings.ini.hatchzip-part").exists());
}

#[test]
fn handles_a_self_extractor_stub_in_front() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let plain = build_zip(tmp.path(), &files);
    let mut bytes = b"MZ pretend this is a self-extracting exe stub".repeat(30);
    bytes.extend(fs::read(&plain).unwrap());
    let archive = tmp.path().join("setup.exe");
    fs::write(&archive, bytes).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "3")]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn joined_zips_refuse_in_place_and_extract_with_keep_archive() {
    let tmp = TempDir::new().unwrap();
    let first = Files::from([("first.txt".to_string(), b"one".to_vec())]);
    // Too large for the first ZIP's end record to be near the end.
    let last = Files::from([("last.bin".to_string(), noise(200_000, 3))]);
    let mut joined = fs::read(build_zip(tmp.path(), &first)).unwrap();
    joined.extend(fs::read(build_zip(tmp.path(), &last)).unwrap());
    let archive = tmp.path().join("joined.zip");
    fs::write(&archive, joined).unwrap();
    let before = snapshot(&archive);
    let out = tmp.path().join("out");

    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success(), "in-place extract should fail");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("holds another ZIP joined"), "{stderr}");
    assert!(stderr.contains("--keep-archive"), "{stderr}");
    assert_unchanged(&before);

    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let kept = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    );
    assert_ok(&kept);
    assert_eq!(fs::read(out.join("last.bin")).unwrap(), last["last.bin"]);
    assert!(!out.join("first.txt").exists());
    assert_unchanged(&before);
}

#[test]
fn a_resumed_run_stays_in_its_output_folder() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files());
    let out = tmp.path().join("out");
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
    ];
    assert!(!extract(&archive, &out, &env).status.success());

    let elsewhere = extract(&archive, &tmp.path().join("other"), &[]);
    assert!(!elsewhere.status.success());
    assert!(String::from_utf8_lossy(&elsewhere.stderr).contains("already partially extracted"));
}

#[cfg(unix)]
#[test]
fn restores_symlinks_and_permissions_but_not_setuid() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(
        "bin/tool",
        SimpleFileOptions::default().unix_permissions(0o4755),
    )
    .unwrap();
    zip.write_all(b"#!/bin/sh\necho hi\n").unwrap();
    zip.add_symlink("bin/alias", "tool", SimpleFileOptions::default())
        .unwrap();
    let archive = tmp.path().join("tools.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    let mode = fs::metadata(out.join("bin/tool"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o755);
    assert_eq!(
        fs::read_link(out.join("bin/alias")).unwrap(),
        Path::new("tool")
    );
}

/// A link with an empty target can't be made; finding that out at the
/// end, once the archive is gone, would lose it.
#[test]
fn a_link_with_an_empty_target_stops_before_anything_is_cut() {
    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("data.bin", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(&noise(50_000, 1)).unwrap();
    zip.add_symlink("nowhere", "", SimpleFileOptions::default())
        .unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    let archive = tmp.path().join("links.zip");
    fs::write(&archive, &bytes).unwrap();
    let out = tmp.path().join("out");

    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success(), "extracted");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("empty target"), "{stderr}");
    assert!(fs::read(&archive).unwrap() == bytes, "the archive was cut");
}

/// Names that are fine on Linux and macOS but that Windows can't create.
#[test]
fn windows_only_names_are_refused_up_front_on_windows() {
    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for name in ["game/CON.txt", "game/notes."] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(b"made on linux").unwrap();
    }
    let archive = tmp.path().join("odd.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");

    let run = extract(&archive, &out, &[]);
    if cfg!(windows) {
        assert!(!run.status.success());
        assert!(
            String::from_utf8_lossy(&run.stderr).contains("cannot be created at this location")
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!side_files(&archive)[0].exists());
    } else {
        assert_ok(&run);
        assert_eq!(
            fs::read(out.join("game/CON.txt")).unwrap(),
            b"made on linux"
        );
    }
}

/// Game folders nest deep. Windows' old 260 character limit must not stop an
/// extraction partway, including the part files and the crash cleanup.
#[test]
fn paths_longer_than_260_characters_extract_and_resume() {
    let tmp = TempDir::new().unwrap();
    let deep = (0..12)
        .map(|i| format!("folder-number-{i:02}-with-a-long-name"))
        .collect::<Vec<_>>()
        .join("/");
    let mut files = Files::new();
    for i in 0..6 {
        files.insert(format!("{deep}/asset-{i}.bin"), noise(50_000, i));
    }
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (name, data) in &files {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    let archive = tmp.path().join("deep.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let out = tmp.path().join("out");
    let longest = out.join(files.keys().next().unwrap());
    assert!(
        longest.as_os_str().len() > 300,
        "the test path must be long"
    );

    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-extract"),
        ("HATCHZIP_CRASH_AFTER", "2"),
    ];
    assert!(!extract(&archive, &out, &crash).status.success());
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Info-ZIP zip stores the UTC modification time in an extended timestamp
/// field next to the zone-less DOS time; that one is restored.
#[test]
fn restores_the_extended_timestamp_mtime() {
    let tmp = TempDir::new().unwrap();
    let utc: u32 = 981_173_106; // 2001-02-03 04:05:06 UTC
    let mut opts = zip::write::FullFileOptions::default().last_modified_time(
        zip::DateTime::from_date_and_time(2001, 2, 3, 9, 35, 6).unwrap(), // local time at UTC+05:30
    );
    let mut ut = vec![1u8];
    ut.extend_from_slice(&utc.to_le_bytes());
    opts.add_extra_field(0x5455, ut, false).unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("a.txt", opts).unwrap();
    w.write_all(b"a").unwrap();
    let archive = tmp.path().join("t.zip");
    fs::write(&archive, w.finish().unwrap().into_inner()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    let mtime = fs::metadata(out.join("a.txt")).unwrap().modified().unwrap();
    assert_eq!(
        mtime,
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(utc.into())
    );
}

/// The extended timestamp is signed: a file from before 1970, as Info-ZIP
/// zip and bsdtar store it, must not come out 136 years later. A writer that
/// goes on past January 2038 in the same bits is told by the DOS time.
#[test]
fn reads_the_extended_timestamp_as_signed_unless_the_dos_time_is_past_2038() {
    let tmp = TempDir::new().unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    let entries = [
        ("1969.txt", -5_000_000i64, 1980),
        ("2040.txt", 2_208_988_800, 2040),
    ];
    for (name, secs, dos_year) in entries {
        let mut opts = zip::write::FullFileOptions::default().last_modified_time(
            zip::DateTime::from_date_and_time(dos_year, 1, 1, 0, 0, 0).unwrap(),
        );
        let mut ut = vec![1u8];
        ut.extend_from_slice(&secs.to_le_bytes()[..4]);
        opts.add_extra_field(0x5455, ut, false).unwrap();
        w.start_file(name, opts).unwrap();
        w.write_all(b"a").unwrap();
    }
    let archive = tmp.path().join("t.zip");
    fs::write(&archive, w.finish().unwrap().into_inner()).unwrap();

    let secs_of = |file: PathBuf| {
        let time = fs::metadata(file).unwrap().modified().unwrap();
        match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs().cast_signed(),
            Err(e) => -e.duration().as_secs().cast_signed(),
        }
    };
    let salvaged = tmp.path().join("salvaged");
    let (from, to) = (archive.to_str().unwrap(), salvaged.to_str().unwrap());
    assert_ok(&hatchzip(
        &["extract", from, "--salvage", "-o", to, "--keep-free", "0"],
        &[],
    ));
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    for (name, secs, _) in entries {
        assert_eq!(secs_of(salvaged.join(name)), secs, "{name}, salvaged");
        assert_eq!(secs_of(out.join(name)), secs, "{name}");
    }
}

/// 7-Zip and Windows tools store the UTC modification time in an NTFS field
/// next to the zone-less DOS time; that one is restored.
#[test]
fn restores_the_ntfs_mtime() {
    let tmp = TempDir::new().unwrap();
    let utc: u64 = 981_173_106; // 2001-02-03 04:05:06 UTC
    let ticks = (utc + 11_644_473_600) * 10_000_000 + 2_500_000;
    let mut opts = zip::write::FullFileOptions::default().last_modified_time(
        zip::DateTime::from_date_and_time(2001, 2, 3, 9, 35, 6).unwrap(), // local time at UTC+05:30
    );
    let mut ntfs = vec![0u8; 4]; // reserved
    ntfs.extend_from_slice(&1u16.to_le_bytes()); // tag: file times
    ntfs.extend_from_slice(&24u16.to_le_bytes());
    for time in [ticks, 0, 0] {
        ntfs.extend_from_slice(&time.to_le_bytes());
    }
    opts.add_extra_field(0x000a, ntfs, false).unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("a.txt", opts).unwrap();
    w.write_all(b"a").unwrap();
    let archive = tmp.path().join("t.zip");
    fs::write(&archive, w.finish().unwrap().into_inner()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    let mtime = fs::metadata(out.join("a.txt")).unwrap().modified().unwrap();
    assert_eq!(
        mtime,
        std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(utc)
            + std::time::Duration::from_millis(250)
    );
}

/// With only the DOS time, as Python's zipfile writes, an entry is read in
/// the local zone with the offset in effect at its date, so summer and winter
/// differ. A POSIX zone, so this needs no time zone database.
#[cfg(unix)]
#[test]
fn reads_the_dos_time_in_the_local_zone() {
    let tmp = TempDir::new().unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, month) in [("summer.txt", 6), ("winter.txt", 1)] {
        let noon = zip::DateTime::from_date_and_time(2020, month, 15, 12, 0, 0).unwrap();
        let opts = SimpleFileOptions::default().last_modified_time(noon);
        w.start_file(name, opts).unwrap();
        w.write_all(b"a").unwrap();
    }
    let archive = tmp.path().join("t.zip");
    fs::write(&archive, w.finish().unwrap().into_inner()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(
        &archive,
        &out,
        &[("TZ", "CET-1CEST,M3.5.0,M10.5.0/3")],
    ));
    for (name, utc) in [
        ("summer.txt", 1_592_215_200), // 2020-06-15 10:00:00 UTC
        ("winter.txt", 1_579_086_000), // 2020-01-15 11:00:00 UTC
    ] {
        let mtime = fs::metadata(out.join(name)).unwrap().modified().unwrap();
        assert_eq!(
            mtime,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(utc),
            "{name}"
        );
    }
}

#[test]
fn joined_tar_refuses_in_place_and_extracts_first_part_with_keep_archive() {
    let build_tar = |entries: &[(&str, &[u8])]| {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(data.len() as u64);
            tar.append_data(&mut h, name, *data).unwrap();
        }
        tar.into_inner().unwrap()
    };
    let mut combined = build_tar(&[("a.txt", b"one"), ("b.txt", b"two")]);
    combined.extend_from_slice(&build_tar(&[("c.txt", b"three")]));

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("joined.tar");
    fs::write(&archive, &combined).unwrap();
    let before = snapshot(&archive);
    let out = tmp.path().join("out");

    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success(), "in-place extract should fail");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("holds another tar after its end marker"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Run the command again with --keep-archive"),
        "{stderr}"
    );
    assert_unchanged(&before);

    let kept = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--keep-archive",
        ],
        &[],
    );
    assert_ok(&kept);
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"one");
    assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"two");
    assert!(!out.join("c.txt").exists());
    assert_unchanged(&before);
}

#[test]
fn shared_file_from_another_extraction_survives_resume() {
    let zip_of = |dir: &Path, name: &str, entries: &[(&str, &[u8])]| {
        let path = dir.join(name);
        let mut w = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for &(entry, bytes) in entries {
            w.start_file(entry, opts).unwrap();
            w.write_all(bytes).unwrap();
        }
        w.finish().unwrap();
        path
    };

    let tmp = TempDir::new().unwrap();
    let a = zip_of(
        tmp.path(),
        "a.zip",
        &[("shared.txt", b"from-a"), ("zzz.txt", b"last")],
    );
    let b = zip_of(tmp.path(), "b.zip", &[("shared.txt", b"from-b")]);
    let out = tmp.path().join("out");

    let crashed = extract(
        &a,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed.status.success(), "expected simulated crash");
    assert!(
        !out.join("shared.txt").exists(),
        "shared.txt should still be uncommitted"
    );
    assert_ok(&extract(&b, &out, &[]));
    assert_eq!(fs::read(out.join("shared.txt")).unwrap(), b"from-b");

    let refused = extract(&a, &out, &[]);
    assert!(!refused.status.success(), "must refuse to delete B's file");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("shared.txt"), "{stderr}");
    assert_eq!(fs::read(out.join("shared.txt")).unwrap(), b"from-b");

    fs::rename(out.join("shared.txt"), tmp.path().join("kept-b.txt")).unwrap();
    assert_ok(&extract(&a, &out, &[]));
    assert_eq!(fs::read(out.join("shared.txt")).unwrap(), b"from-a");
    assert_eq!(fs::read(tmp.path().join("kept-b.txt")).unwrap(), b"from-b");

    // A crashed run's own extracted file matches its entry and resumes cleanly.
    let tmp2 = TempDir::new().unwrap();
    let a2 = zip_of(
        tmp2.path(),
        "a.zip",
        &[("shared.txt", b"from-a"), ("zzz.txt", b"last")],
    );
    let out2 = tmp2.path().join("out");
    let crashed2 = extract(
        &a2,
        &out2,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed2.status.success(), "expected simulated crash");
    assert_ok(&extract(&a2, &out2, &[]));
    assert_eq!(fs::read(out2.join("zzz.txt")).unwrap(), b"last");
    assert_eq!(fs::read(out2.join("shared.txt")).unwrap(), b"from-a");

    // A power-cut-shaped file (short or zero-filled prefix) resumes without refusal.
    let tmp3 = TempDir::new().unwrap();
    let a3 = zip_of(
        tmp3.path(),
        "a.zip",
        &[("shared.txt", b"from-a-full"), ("zzz.txt", b"last")],
    );
    let out3 = tmp3.path().join("out");
    let crashed3 = extract(
        &a3,
        &out3,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed3.status.success(), "expected simulated crash");
    fs::write(out3.join("shared.txt"), b"from\0\0").unwrap();
    assert_ok(&extract(&a3, &out3, &[]));
    assert_eq!(fs::read(out3.join("shared.txt")).unwrap(), b"from-a-full");

    // Multiple changed uncommitted files are listed together in one refusal.
    let tmp4 = TempDir::new().unwrap();
    let a4 = zip_of(
        tmp4.path(),
        "a.zip",
        &[
            ("first.txt", b"from-a-1"),
            ("second.txt", b"from-a-2"),
            ("zzz.txt", b"last"),
        ],
    );
    let out4 = tmp4.path().join("out");
    let crashed4 = extract(
        &a4,
        &out4,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed4.status.success(), "expected simulated crash");
    fs::create_dir_all(&out4).unwrap();
    fs::write(out4.join("first.txt"), b"user-1").unwrap();
    fs::write(out4.join("second.txt"), b"user-2").unwrap();
    let refused4 = extract(&a4, &out4, &[]);
    assert!(!refused4.status.success(), "must refuse both changed files");
    let stderr4 = String::from_utf8_lossy(&refused4.stderr);
    assert!(stderr4.contains("first.txt"), "{stderr4}");
    assert!(stderr4.contains("second.txt"), "{stderr4}");
    assert_eq!(fs::read(out4.join("first.txt")).unwrap(), b"user-1");
    assert_eq!(fs::read(out4.join("second.txt")).unwrap(), b"user-2");
}

#[test]
fn resume_refuses_an_uncommitted_file_in_a_damaged_unit_and_keeps_it() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("damaged.zip");
    {
        let mut w = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let payload = vec![b'A'; 4096];
        w.start_file("first.txt", opts).unwrap();
        w.write_all(&payload).unwrap();
        w.start_file("zzz.txt", opts).unwrap();
        w.write_all(b"last").unwrap();
        w.finish().unwrap();
    }
    let out = tmp.path().join("out");

    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed.status.success(), "expected simulated crash");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("first.txt"), b"keep-me").unwrap();

    // Flip a byte in first.txt's local entry payload so decoding it fails.
    let mut bytes = fs::read(&archive).unwrap();
    let name_pos = bytes
        .windows(b"first.txt".len())
        .position(|w| w == b"first.txt")
        .unwrap();
    let data_pos = name_pos + b"first.txt".len() + 2;
    bytes[data_pos] ^= 0xff;
    fs::write(&archive, &bytes).unwrap();

    let refused = extract(&archive, &out, &[]);
    assert!(
        !refused.status.success(),
        "must refuse to delete an unchecked file in a damaged unit"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("first.txt"), "{stderr}");
    assert!(stderr.contains("could not be compared"), "{stderr}");
    assert_eq!(fs::read(out.join("first.txt")).unwrap(), b"keep-me");
}

#[cfg(unix)]
#[test]
fn resume_compares_owner_unreadable_uncommitted_files() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("modes.zip");
    {
        let mut w = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        w.start_file("d/a", stored).unwrap();
        w.write_all(b"alpha").unwrap();
        w.start_file("d/b", stored.unix_permissions(0o200)).unwrap();
        w.write_all(b"write-only").unwrap();
        w.start_file("d/c", stored).unwrap();
        w.write_all(b"gamma").unwrap();
        w.finish().unwrap();
    }
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "100"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed.status.success(), "expected simulated crash");

    let locked = out.join("d/b");
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&locked), 0o200);

    // If the unreadable file was changed, resume refuses it and keeps its mode.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&locked, b"changed!!!").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o200)).unwrap();
    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success(), "must refuse changed 0200 file");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("d/b"), "{stderr}");
    assert!(stderr.contains("does not match"), "{stderr}");
    assert_eq!(mode(&locked), 0o200);

    // Restoring the original bytes lets resume compare and finish cleanly.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&locked, b"write-only").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o200)).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(mode(&locked), 0o200);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(out.join("d/a")).unwrap(), b"alpha");
    assert_eq!(fs::read(&locked).unwrap(), b"write-only");
    assert_eq!(fs::read(out.join("d/c")).unwrap(), b"gamma");
    assert_consumed(&archive);
}
