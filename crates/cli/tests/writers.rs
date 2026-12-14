//! `--writers`: the files of 1 MiB or more that one decoder hands over in
//! turn, here those of solid 7z blocks, are written by several threads.
//! Nothing a commit finds may differ from a run with one: killed while
//! files are in flight, around every commit, and with a damaged entry among
//! them, a resumed run gives the same files as the archive was made from.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

/// The status of a run that went past damaged entries.
const SKIPPED: i32 = 6;

/// A folder in the build folder: going past damage needs the second decoding
/// to read past the system's cache, which HatchZip does not count on where
/// the system's temporary folder is an overlay or FUSE mount.
fn scratch() -> TempDir {
    TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// Everything a run printed, with `/` between the parts of a path on every
/// system, as the archives name their entries.
fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .replace('\\', "/")
}

fn run(archive: &Path, out: &Path, more: &[&str], env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    args.extend(more);
    hatchzip(&args, env)
}

/// Large files that don't compress, so a flipped byte of a block is a
/// flipped byte of one file, with small ones between them.
fn block_files(block: &str, large: usize, seed: u64) -> Files {
    let mut files = Files::new();
    for i in 0..large {
        let len = 1_100_000 + i * 300_000;
        files.insert(
            format!("game/{block}/large{i}.bin"),
            noise(len, seed + i as u64),
        );
        files.insert(
            format!("game/{block}/small{i}.txt"),
            format!("small file {i} of {block}\n").repeat(10).into(),
        );
    }
    files
}

/// A 7z of `blocks`, each one solid block, and the `EMPTY_DIR` entry.
fn solid_7z(dir: &Path, blocks: &[&Files]) -> PathBuf {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

    let path = dir.join("game.7z");
    let mut w = ArchiveWriter::create(&path).unwrap();
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    for files in blocks {
        let entries = files.keys().map(|n| ArchiveEntry::new_file(n)).collect();
        let readers = files
            .values()
            .map(|d| SourceReader::new(std::io::Cursor::new(d.clone())))
            .collect();
        w.push_archive_entries(entries, readers).unwrap();
    }
    w.finish().unwrap();
    path
}

/// Two solid blocks of 4 and 5 large files.
fn two_blocks(dir: &Path) -> (PathBuf, Files) {
    let (a, b) = (block_files("a", 5, 10), block_files("b", 4, 20));
    let archive = solid_7z(dir, &[&a, &b]);
    let mut all = a;
    all.extend(b);
    (archive, all)
}

/// Where the packed blocks of a 7z end and its header begins.
fn packed_end(archive: &[u8]) -> usize {
    use sevenz_rust2::{Archive, Password};

    let a = Archive::read(&mut std::io::Cursor::new(archive), &Password::empty()).unwrap();
    32 + a.pack_pos() as usize + a.pack_sizes().iter().sum::<u64>() as usize
}

fn parts_left(out: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, found);
            } else if p.to_string_lossy().ends_with(".hatchzip-part") {
                found.push(p);
            }
        }
    }
    let mut found = Vec::new();
    walk(out, &mut found);
    found
}

#[test]
fn several_writers_extract_solid_blocks_byte_for_byte() {
    // Two blocks with large files get writers only from 3 on; one block
    // alone gets them from 2.
    for writers in ["4", "off"] {
        let tmp = scratch();
        let (archive, files) = two_blocks(tmp.path());
        let out = tmp.path().join("out");
        assert_ok(&run(&archive, &out, &["--writers", writers], &[]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
    let tmp = scratch();
    let files = block_files("a", 5, 40);
    let archive = solid_7z(tmp.path(), &[&files]);
    let out = tmp.path().join("out");
    // The crash point is met only where a writer finishes a file.
    let crashed = run(
        &archive,
        &out,
        &["--writers", "2"],
        &[("HATCHZIP_CRASH_AT", "writers-in-flight")],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    assert_ok(&run(&archive, &out, &["--writers", "2"], &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A part file that appears at an entry's name during the run, after the
/// check before it, stops it as it does on the decoder's thread, and is left
/// as it was, also when the decoder has more of the file to hand over than
/// its writer would take in before failing.
#[test]
fn a_part_file_that_appears_is_left_alone() {
    let tmp = scratch();
    let mut files = Files::new();
    for i in 0..3 {
        files.insert(format!("game/a/big{i}.bin"), noise(6_000_000, 50 + i));
    }
    let archive = solid_7z(tmp.path(), &[&files]);
    let out = tmp.path().join("out");
    let stopped = run(
        &archive,
        &out,
        &["--writers", "4"],
        &[("HATCHZIP_PART_APPEARS", "big1.bin")],
    );
    let said = text(&stopped);
    assert_eq!(stopped.status.code(), Some(1), "{said}");
    assert!(said.contains("already exists"), "{said}");
    let theirs = out.join("game/a/big1.bin.hatchzip-part");
    assert_eq!(fs::read(&theirs).unwrap(), b"not this run's");
    fs::remove_file(&theirs).unwrap();
    assert_ok(&run(&archive, &out, &["--writers", "4"], &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// The batch waits for every writer before its commit: a file whose writer
/// is held back before naming it is there under its name, whole, when the
/// commit begins, and a resume from after the commit gives the same files.
#[test]
fn the_commit_waits_for_a_slow_writer() {
    let files = block_files("a", 5, 60);
    let slow = [("HATCHZIP_WRITER_SLOW", "large4.bin")];
    let tmp = scratch();
    let archive = solid_7z(tmp.path(), &[&files]);
    let out = tmp.path().join("out");
    let mut env = slow.to_vec();
    env.extend([("HATCHZIP_CRASH_AT", "before-flush")]);
    let crashed = run(&archive, &out, &["--writers", "4"], &env);
    assert!(aborted(&crashed), "{}", text(&crashed));
    let named = out.join("game/a/large4.bin");
    let len = fs::metadata(&named).map(|m| m.len()).ok();
    assert_eq!(len, Some(files["game/a/large4.bin"].len() as u64));
    assert!(parts_left(&out).is_empty());

    let tmp = scratch();
    let archive = solid_7z(tmp.path(), &[&files]);
    let out = tmp.path().join("out");
    let mut env = slow.to_vec();
    env.extend([("HATCHZIP_CRASH_AT", "after-journal")]);
    let crashed = run(&archive, &out, &["--writers", "4"], &env);
    assert!(aborted(&crashed), "{}", text(&crashed));
    assert_ok(&run(&archive, &out, &["--writers", "4"], &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Writers that panic fail their files and take the next ones, so a run
/// whose every writer panicked stops with an error instead of waiting for a
/// free writer forever, with nothing cut and nothing left half written.
#[test]
fn writers_that_panic_stop_the_run() {
    let files = block_files("a", 5, 90);
    let tmp = scratch();
    let archive = solid_7z(tmp.path(), &[&files]);
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let failed = run(
        &archive,
        &out,
        &["--writers", "2"],
        &[("HATCHZIP_WRITER_PANIC", "large")],
    );
    let said = text(&failed);
    assert_eq!(failed.status.code(), Some(1), "{said}");
    assert!(said.contains("stopped unexpectedly"), "{said}");
    let now = fs::read(&archive).unwrap();
    assert!(before.starts_with(&now) && now.len() >= packed_end(&before));
    assert_ok(&run(&archive, &out, &["--writers", "2"], &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// `auto`, the default, gives a run writers where the system says so; a
/// debug knob stands in for Android's shared storage here.
#[test]
fn auto_uses_the_writers_the_system_gives() {
    let files = block_files("a", 4, 80);
    let tmp = scratch();
    let archive = solid_7z(tmp.path(), &[&files]);
    let out = tmp.path().join("out");
    let crashed = run(
        &archive,
        &out,
        &[],
        &[
            ("HATCHZIP_WRITERS_AUTO", "4"),
            ("HATCHZIP_CRASH_AT", "writers-in-flight"),
        ],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    // Without it, auto is off here, and the run never meets the point.
    let resumed = run(
        &archive,
        &out,
        &[],
        &[("HATCHZIP_CRASH_AT", "writers-in-flight")],
    );
    assert_ok(&resumed);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A tar read from a pipe is written as it arrives, one file at a time.
#[test]
fn writers_are_refused_for_a_pipe() {
    let tmp = scratch();
    let out = tmp.path().join("out");
    let o = out.to_str().unwrap();
    let refused = hatchzip_input(&["extract", "-", "-o", o, "--writers", "4"], &[], "");
    let said = text(&refused);
    assert_eq!(refused.status.code(), Some(2), "{said}");
    assert!(said.contains("--writers"), "{said}");
    assert!(!out.exists());
}

#[test]
fn the_flag_takes_auto_off_or_a_count() {
    let tmp = scratch();
    let (archive, _) = two_blocks(tmp.path());
    let out = tmp.path().join("out");
    for wrong in ["1x", "17", "0.5"] {
        let refused = run(&archive, &out, &["--writers", wrong], &[]);
        assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    }
    assert!(archive.exists() && !out.exists());
}

/// Killed while writers hold files, the batch never got to its commit, so
/// the archive is as it was before it and the resumed run starts the batch
/// over. A resume with one writer or several gives the same files.
#[test]
fn a_crash_with_files_in_flight_resumes_to_the_same_result() {
    // The second block, in the archive, is extracted first: its 4 large
    // files finish first, then the first block's 5.
    for (after, resume) in [
        (0, "4"),
        (1, "off"),
        (3, "4"),
        (4, "off"),
        (6, "4"),
        (8, "off"),
    ] {
        {
            let tmp = scratch();
            let (archive, files) = two_blocks(tmp.path());
            let before = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let crashed = run(
                &archive,
                &out,
                &["--writers", "4"],
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "writers-in-flight"),
                    ("HATCHZIP_CRASH_AFTER", &after.to_string()),
                ],
            );
            let said = text(&crashed);
            assert!(!crashed.status.success(), "#{after} did not crash: {said}");
            assert!(aborted(&crashed), "#{after}: {said}");
            for p in side_files(&archive) {
                assert!(p.exists(), "#{after}: {} is missing", p.display());
            }
            // What is left is an untouched prefix. Only the unit of folders
            // and empty files, which starts at the header, may be committed
            // before the first block, so while it is in flight both blocks'
            // packed data is still there.
            let now = fs::read(&archive).unwrap();
            assert!(before.starts_with(&now), "#{after}");
            let blocks_end = packed_end(&before);
            if after < 4 {
                assert!(now.len() >= blocks_end, "#{after}");
            } else {
                assert!(now.len() < blocks_end, "#{after}");
            }
            assert_ok(&run(&archive, &out, &["--writers", resume], &[]));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// The engine's own crash points, with every batch written by writers.
#[test]
fn a_crash_around_each_commit_resumes_to_the_same_result() {
    for point in ["before-flush", "after-extract", "after-journal"] {
        for after in [0, 1] {
            let tmp = scratch();
            let (archive, files) = two_blocks(tmp.path());
            let out = tmp.path().join("out");
            let crashed = run(
                &archive,
                &out,
                &["--writers", "4"],
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after.to_string()),
                ],
            );
            assert!(aborted(&crashed), "{point}#{after}: {}", text(&crashed));
            // Whatever the crash left, the writers had finished it.
            assert!(parts_left(&out).is_empty(), "{point}#{after}");
            assert_ok(&run(&archive, &out, &["--writers", "4"], &[]));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A writer that fails stops the batch once every other writer is done with
/// its file: the error says the disk is full, nothing of the batch is cut,
/// no part file is left, and the next run extracts it again.
#[test]
fn a_writer_that_fails_stops_the_batch_with_nothing_cut() {
    let tmp = scratch();
    let (archive, files) = two_blocks(tmp.path());
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let failed = run(
        &archive,
        &out,
        &["--writers", "4"],
        &[("HATCHZIP_WRITER_FULL", "large2.bin")],
    );
    let said = text(&failed);
    // As when the disk fills while the decoder's thread writes: progress
    // saved, status 1.
    assert_eq!(failed.status.code(), Some(1), "{said}");
    assert!(said.contains("not enough disk space to continue"), "{said}");
    assert!(said.contains("large2.bin"), "{said}");
    assert!(parts_left(&out).is_empty(), "{said}");
    let now = fs::read(&archive).unwrap();
    assert!(before.starts_with(&now) && now.len() >= packed_end(&before));
    for p in side_files(&archive) {
        assert!(p.exists(), "{} is missing", p.display());
    }
    assert_ok(&run(&archive, &out, &["--writers", "4"], &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A writer cut off partway into a file, as a full disk would, in a batch
/// of both blocks: the batch is taken back, no part file is left, nothing
/// of the block taken back stays, and the run goes on one block at a time
/// until the same file fails there too (#424).
#[test]
fn a_writer_cut_off_mid_file_takes_its_batch_back() {
    let tmp = scratch();
    let (archive, files) = two_blocks(tmp.path());
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let failed = run(
        &archive,
        &out,
        &["--writers", "4"],
        &[
            ("HATCHZIP_WRITER_FULL", "large2.bin"),
            ("HATCHZIP_WRITER_FULL_AFTER", "1"),
        ],
    );
    let said = text(&failed);
    assert_eq!(failed.status.code(), Some(1), "{said}");
    assert!(said.contains("not enough disk space to continue"), "{said}");
    assert!(parts_left(&out).is_empty(), "{said}");
    // Block b is extracted first, alone after the batch was taken back,
    // and stops at its own large2.bin. Nothing of block a is left.
    assert!(
        !out.join("game/a").exists() || fs::read_dir(out.join("game/a")).unwrap().next().is_none(),
        "{said}"
    );
    let now = fs::read(&archive).unwrap();
    assert!(before.starts_with(&now) && now.len() >= packed_end(&before));
    assert_ok(&run(&archive, &out, &["--writers", "4"], &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// One solid block of 6 large files with a byte flipped in its middle. The
/// file it lands in decodes to its end and fails its checksum there, while
/// other writers are still writing the files around it.
fn damaged_block(dir: &Path) -> (PathBuf, Files) {
    let files = block_files("a", 6, 30);
    let archive = solid_7z(dir, &[&files]);
    let mut bytes = fs::read(&archive).unwrap();
    // The packed block starts after the 32-byte signature header and runs
    // to the header at the end; its middle is well inside both.
    let middle = 32 + (bytes.len() - 32) / 2;
    bytes[middle] ^= 0x55;
    fs::write(&archive, bytes).unwrap();
    (archive, files)
}

/// The run went past exactly one damaged entry, saved whole with the one
/// flipped byte, and every other file is there byte for byte.
fn assert_one_damaged(run: &Output, out: &Path, files: &Files, archive: &Path) {
    let said = text(run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    let mut damaged = Vec::new();
    for (name, data) in files {
        let saved = PathBuf::from(format!("{}.damaged", out.join(name).display()));
        if saved.exists() {
            assert!(!out.join(name).exists(), "{name} and its .damaged");
            let got = fs::read(&saved).unwrap();
            assert_eq!(got.len(), data.len(), "{name}");
            let differ = got.iter().zip(data).filter(|(a, b)| a != b).count();
            assert_eq!(differ, 1, "{name}: one byte was flipped");
            damaged.push(name.clone());
        } else {
            let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(got == *data, "{name} differs from the archive");
        }
    }
    assert_eq!(damaged.len(), 1, "{damaged:?}\n{said}");
    assert!(said.contains(&damaged[0]), "{said}");
    assert!(parts_left(out).is_empty());
    assert_consumed(archive);
}

#[test]
fn a_damaged_entry_among_writers_is_saved_and_the_rest_come_out() {
    // Without the flag the run stops at it, after every writer is done:
    // no part file is left, nothing is cut and nothing is saved.
    let tmp = scratch();
    let (archive, files) = damaged_block(tmp.path());
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let stopped = run(&archive, &out, &["--writers", "4"], &[]);
    let said = text(&stopped);
    assert_eq!(stopped.status.code(), Some(1), "{said}");
    assert!(said.contains("--skip-damaged"), "{said}");
    assert!(parts_left(&out).is_empty(), "{said}");
    assert!(fs::read(&archive).unwrap() == before);
    for name in files.keys() {
        let saved = format!("{}.damaged", out.join(name).display());
        assert!(!Path::new(&saved).exists(), "{saved}");
    }
    let went_past = run(&archive, &out, &["--writers", "4", "--skip-damaged"], &[]);
    assert_one_damaged(&went_past, &out, &files, &archive);

    // Killed as one of the other 5 files is finished, with the damaged one
    // in flight or behind it, a resumed run gives the same.
    for after in [0, 1, 2, 3, 4] {
        let tmp = scratch();
        let (archive, files) = damaged_block(tmp.path());
        let out = tmp.path().join("out");
        let crashed = run(
            &archive,
            &out,
            &["--writers", "4", "--skip-damaged"],
            &[
                ("HATCHZIP_CRASH_AT", "writers-in-flight"),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ],
        );
        assert!(aborted(&crashed), "#{after}: {}", text(&crashed));
        let resumed = run(&archive, &out, &["--writers", "4", "--skip-damaged"], &[]);
        assert_one_damaged(&resumed, &out, &files, &archive);
    }
}
