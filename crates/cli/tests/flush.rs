//! The flush before a commit or a resume point. On Windows the files a
//! batch finished are flushed together there, after they got their names,
//! so a run can be killed with finished files under their real names that
//! were never flushed, or with half of them flushed. Killed at both moments,
//! a run resumes; a finished file the journal does not claim is never
//! trusted, even when a power cut zeroed it; and a file gone before the
//! flush stops the run with nothing cut from the archive. Elsewhere the
//! same points pass with nothing left to flush, and the same must hold.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;

/// Resume points every 1 MiB, so a `.tar.gz` of the sample files crosses
/// a few.
const STEP: &str = "1048576";

fn zip(dir: &Path, files: &Files) -> PathBuf {
    zip_of(dir, "game.zip", files)
}

fn targz(dir: &Path, files: &Files) -> PathBuf {
    targz_of(dir, "game.tar.gz", files)
}

fn solid_7z(dir: &Path, files: &Files) -> PathBuf {
    sevenz_of(dir, "game.7z", files, true)
}

type Build = fn(&Path, &Files) -> PathBuf;

/// Debug knobs a run gets as environment variables.
type Knobs = &'static [(&'static str, &'static str)];

/// Each format, the commit points one of its runs passes, and the debug
/// knobs it runs with: ZIP in one-entry batches and in one batch, a
/// `.tar.gz` with resume points, and a solid 7z, one block per commit.
fn formats() -> Vec<(&'static str, Build, Knobs, Vec<u32>)> {
    vec![
        (
            "zip, one entry a batch",
            zip as Build,
            &[("HATCHZIP_BATCH_ENTRIES", "1")],
            vec![0, 7, 30],
        ),
        ("zip, one batch", zip, &[], vec![0]),
        (
            "tar.gz",
            targz,
            &[("HATCHZIP_STREAM_STEP", STEP)],
            vec![0, 1, 2],
        ),
        (
            "solid 7z",
            solid_7z,
            &[("HATCHZIP_BATCH_ENTRIES", "1")],
            vec![0, 1, 2],
        ),
    ]
}

/// Each format with no cap on its batches, so that before its first flush
/// nothing of it is claimed: ZIP and a solid 7z in one batch, and a
/// `.tar.gz` up to its first resume point.
fn whole() -> [(&'static str, Build, Knobs); 3] {
    [
        ("zip", zip, &[]),
        ("tar.gz", targz, &[("HATCHZIP_STREAM_STEP", STEP)]),
        ("solid 7z", solid_7z, &[]),
    ]
}

fn with<'a>(env: &[(&'a str, &'a str)], more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut all = env.to_vec();
    all.extend_from_slice(more);
    all
}

/// Writes zeros over every file under `dir`, keeping its length, as a power
/// cut can leave a file whose name reached the disk and whose data did not.
fn zero_every_file(dir: &Path) -> usize {
    let mut zeroed = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                fs::write(&p, vec![0u8; meta.len() as usize]).unwrap();
                zeroed += 1;
            }
        }
    }
    zeroed
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                found.push(p);
            }
        }
    }
    found
}

#[test]
fn resumes_after_a_kill_before_or_during_the_flush() {
    let files = sample_files();
    for point in ["before-flush", "mid-flush"] {
        for (format, build, env, afters) in formats() {
            for after in afters {
                let tmp = TempDir::new().unwrap();
                let archive = build(tmp.path(), &files);
                let out = tmp.path().join("out");
                let after_s = after.to_string();
                let what = format!("{format}, {point}#{after}");

                let crashed = extract(
                    &archive,
                    &out,
                    &with(
                        env,
                        &[
                            ("HATCHZIP_CRASH_AT", point),
                            ("HATCHZIP_CRASH_AFTER", &after_s),
                        ],
                    ),
                );
                assert!(!crashed.status.success(), "{what} should have crashed");
                for p in side_files(&archive) {
                    assert!(p.exists(), "{what}: {} is missing", p.display());
                }

                assert_ok(&extract(&archive, &out, env));
                assert_tree(&out, &files);
                assert_consumed(&archive);
            }
        }
    }
}

/// Killed before the first flush, every file in the output is one the
/// journal does not claim. Zeroed, as a power cut
/// could leave them, they must neither survive a resume nor be taken for
/// extracted by a restore.
#[test]
fn unflushed_files_zeroed_after_a_kill_are_extracted_again() {
    let files = sample_files();
    for (format, build, env) in whole() {
        for then in ["extract", "restore"] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path(), &files);
            let out = tmp.path().join("out");
            let what = format!("{format}, then {then}");

            let crashed = extract(
                &archive,
                &out,
                &with(
                    env,
                    &[
                        ("HATCHZIP_CRASH_AT", "before-flush"),
                        ("HATCHZIP_CRASH_AFTER", "0"),
                    ],
                ),
            );
            assert!(!crashed.status.success(), "{what}: should have crashed");
            assert!(zero_every_file(&out) > 0, "{what}: nothing was written");

            if then == "extract" {
                assert_ok(&extract(&archive, &out, env));
            } else {
                let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
                assert_ok(&hatchzip(&["restore", a, "-o", o], &[]));
                let left = files_under(&out);
                assert!(left.is_empty(), "{what}: restore left {left:?}");
                assert_no_side_files(&archive);
                assert_ok(&extract(&archive, &out, &[]));
            }
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A file that is gone when its flush comes stops the run before the
/// journal claims it: the archive is neither truncated nor punched, and
/// the same command, run again, extracts it.
#[test]
fn a_file_gone_before_the_flush_stops_the_run_with_nothing_cut() {
    let files = sample_files();
    // A `.tar.gz` writes this file first, so it is finished by the first
    // resume point.
    let removed = "game/config/settings.ini";
    for (format, build, env) in whole() {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");

        let run = extract(
            &archive,
            &out,
            &with(env, &[("HATCHZIP_REMOVE_BEFORE_FLUSH", removed)]),
        );
        let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
        assert!(
            !run.status.success(),
            "{format}: the run should have stopped"
        );
        assert!(
            stderr.contains(&format!("'{removed}' disappeared")),
            "{format}: {stderr}"
        );
        assert!(
            fs::read(&archive).unwrap() == original,
            "{format}: the archive was cut"
        );

        assert_ok(&extract(&archive, &out, env));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// On Linux a batch on FAT or exFAT is flushed with `syncfs` and then an
/// `fsync` of the output folder, which empties the drive's write cache
/// there. Taken on any file system and made to fail, that flush must stop
/// the run before anything is cut. Other systems flush each file instead
/// and have no such step.
#[test]
fn the_drive_cache_flush_after_a_batch_runs_before_the_cut() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = zip(tmp.path(), &files);
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let knobs = [
        ("HATCHZIP_FLUSH_AS_FAT", "1"),
        ("HATCHZIP_FAIL_DRIVE_CACHE_FLUSH", "1"),
    ];
    let run = extract(&archive, &out, &knobs);
    if std::env::consts::OS != "linux" {
        assert_ok(&run);
        assert_tree(&out, &files);
        return;
    }
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("simulated drive cache flush failure"),
        "{stderr}"
    );
    assert!(
        fs::read(&archive).unwrap() == original,
        "the archive was cut"
    );

    assert_ok(&extract(&archive, &out, &[("HATCHZIP_FLUSH_AS_FAT", "1")]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// On Linux one `syncfs` of the output flushes a batch, which does not
/// reach a file system mounted below the output. Each such file system a
/// batch or a resume point wrote into is flushed on its own, before the
/// journal claims anything there. Made to fail, with `game/data` taken for
/// a mount point, that flush must stop the run before anything is cut.
/// Other systems flush each file instead and have no such step.
#[test]
fn a_file_system_mounted_below_the_output_is_flushed_before_the_cut() {
    let files = sample_files();
    for (name, build, knobs) in [
        ("zip", zip as Build, &[][..]),
        ("tar.gz", targz, &[("HATCHZIP_STREAM_STEP", STEP)][..]),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let mut resumed = knobs.to_vec();
        resumed.push(("HATCHZIP_MOUNT_BELOW", "game/data"));
        let mut failing = resumed.clone();
        failing.push(("HATCHZIP_FAIL_OTHER_FS_SYNC", "1"));
        let run = extract(&archive, &out, &failing);
        if std::env::consts::OS != "linux" {
            assert_ok(&run);
            assert_tree(&out, &files);
            continue;
        }
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{name}: {stderr}");
        assert!(
            stderr.contains("simulated flush failure of") && stderr.contains("game/data"),
            "{name}: {stderr}"
        );
        assert!(
            fs::read(&archive).unwrap() == original,
            "{name}: the archive was cut"
        );

        assert_ok(&extract(&archive, &out, &resumed));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Only the file system a batch wrote into is flushed again, and only by
/// the batches that wrote into it: with `game/data` taken for a mount
/// point, one-entry batches flush it once for each of its two files and
/// never for the folders beside it.
#[test]
fn only_the_mounts_a_batch_wrote_into_are_flushed() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = zip(tmp.path(), &files);
    let out = tmp.path().join("out");
    let run = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_MOUNT_BELOW", "game/data"),
        ],
    );
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_consumed(&archive);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let flushed: Vec<&str> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix("flushing the file system at "))
        .collect();
    if std::env::consts::OS != "linux" {
        assert!(flushed.is_empty(), "{stderr}");
        return;
    }
    let data = out.join("game/data");
    assert!(flushed.iter().all(|f| Path::new(f) == data), "{stderr}");
    let data_entries = files.keys().filter(|k| k.starts_with("game/data/")).count();
    // A folder entry for `game/data` in the archive flushes it too.
    assert!(
        (data_entries..=data_entries + 1).contains(&flushed.len()),
        "{} flushes: {stderr}",
        flushed.len()
    );
}

/// A folder is on the innermost mount it is in, and a mount covers only
/// its own folder and what is below it, never a folder whose name merely
/// starts the same. With `a` and `a/data` taken for mount points, one
/// batch flushes each of them once, and `a/database` goes with `a`.
#[test]
fn a_folder_is_flushed_with_the_innermost_mount_it_is_in() {
    let mut files = Files::new();
    files.insert("a/x.txt".into(), b"x".to_vec());
    files.insert("a/data/y.txt".into(), b"y".to_vec());
    files.insert("a/database/z.txt".into(), b"z".to_vec());
    files.insert("b/w.txt".into(), b"w".to_vec());
    let tmp = TempDir::new().unwrap();
    let archive = zip(tmp.path(), &files);
    let out = tmp.path().join("out");
    let mounts = std::env::join_paths(["a", "a/data"]).unwrap();
    let run = extract(
        &archive,
        &out,
        &[("HATCHZIP_MOUNT_BELOW", mounts.to_str().unwrap())],
    );
    assert_ok(&run);
    assert_tree(&out, &files);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let mut flushed: Vec<PathBuf> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix("flushing the file system at "))
        .map(PathBuf::from)
        .collect();
    if std::env::consts::OS != "linux" {
        assert!(flushed.is_empty(), "{stderr}");
        return;
    }
    flushed.sort();
    assert_eq!(flushed, [out.join("a"), out.join("a/data")], "{stderr}");
}

/// With nothing mounted below the output, a batch is still one `syncfs`:
/// the flush of other file systems, made to fail, never runs.
#[test]
fn one_file_system_takes_no_extra_flush() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = zip(tmp.path(), &files);
    let out = tmp.path().join("out");
    assert_ok(&extract(
        &archive,
        &out,
        &[("HATCHZIP_FAIL_OTHER_FS_SYNC", "1")],
    ));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A commit's steps come in this order, batch after batch: every file and
/// folder of the batch handed to the drive, the read back, the journal's new
/// contents flushed in full, its rename and its folder's flush, and only
/// then the cut. On macOS, where the journal is on the output's volume, its
/// full flush drains the drive for the batch too, and the batch's own is
/// left out; elsewhere the batch's comes before the read back.
#[test]
fn a_commit_flushes_reads_back_journals_and_cuts_in_order() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = zip(tmp.path(), &files);
    let out = tmp.path().join("out");
    let log = tmp.path().join("steps.log");
    let run = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "8"),
            ("HATCHZIP_STEP_LOG", log.to_str().unwrap()),
        ],
    );
    assert_ok(&run);
    assert_tree(&out, &files);

    let text = fs::read_to_string(&log).unwrap();
    let steps: Vec<(&str, &Path)> = text
        .lines()
        .map(|l| l.split_once(' ').unwrap())
        .map(|(step, path)| (step, Path::new(path)))
        .collect();
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|n| n == name);
    let mut batches = Vec::new();
    let mut from = 0;
    for (i, (step, _)) in steps.iter().enumerate() {
        if *step == "cut" {
            batches.push(&steps[from..i]);
            from = i + 1;
        }
    }
    assert!(batches.len() > 2, "{text}");
    let journal_drains = std::env::consts::OS == "macos";
    for batch in batches {
        let at = |want: &dyn Fn(&(&str, &Path)) -> bool| batch.iter().rposition(want);
        let reads: Vec<usize> = (0..batch.len())
            .filter(|&i| batch[i].0 == "read-back")
            .collect();
        let first_read = *reads.first().expect("every batch is read back");
        let last_read = *reads.last().unwrap();
        // The journal written before the first batch comes earlier, so
        // these are the last of each.
        let flushed = at(&|s| s.0 == "full-flush" && named(s.1, "game.zip.hatchzip.tmp")).unwrap();
        let renamed = at(&|s| s.0 == "rename" && named(s.1, "game.zip.hatchzip")).unwrap();
        let folder = at(&|s| s.0 == "full-flush" && s.1 == renamed_dir(batch[renamed].1)).unwrap();
        assert!(
            last_read < flushed && flushed < renamed && renamed < folder,
            "{batch:?}"
        );
        assert_eq!(folder, batch.len() - 1, "{batch:?}");
        // Linux stages nothing: the batch's `syncfs` below covers the
        // output folder too.
        if std::env::consts::OS != "linux" {
            let out_staged = at(&|s| s.0 == "fsync" && named(s.1, "out")).unwrap();
            assert!(out_staged < first_read, "{batch:?}");
        }
        let batch_flush = at(&|s| s.0 == "full-flush" && named(s.1, "out"));
        match journal_drains {
            true => assert_eq!(batch_flush, None, "{batch:?}"),
            false => assert!(batch_flush.is_some_and(|i| i < first_read), "{batch:?}"),
        }
        // Linux flushes a batch with one `syncfs` and stages no file.
        if std::env::consts::OS != "linux" {
            for &r in &reads {
                let file = batch[r].1;
                let staged = batch[..first_read]
                    .iter()
                    .any(|s| s.0 == "fsync" && s.1 == file);
                assert!(
                    staged,
                    "{} was read back but not staged: {batch:?}",
                    file.display()
                );
            }
        }
    }
}

fn renamed_dir(journal: &Path) -> &Path {
    journal.parent().unwrap()
}
