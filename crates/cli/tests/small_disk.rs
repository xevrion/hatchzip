//! A disk that gives writes less room than it reports free (#424). APFS
//! holds back part of the space `statfs` reports: on a 50 MB disk image
//! about 1.5 MB, so a batch sized against the reported figure filled the
//! disk, and the journal could not be saved after a batch that fit. The
//! space check plans one entry at a time; a run that meets a full disk in a
//! batch of several goes on one entry at a time instead of stopping. The
//! full disk is simulated with debug knobs.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use tempfile::TempDir;

fn scratch() -> TempDir {
    tempfile::Builder::new()
        .prefix("small-disk")
        .tempdir()
        .unwrap()
}

fn files() -> Files {
    let mut files = Files::new();
    for i in 0..8u64 {
        files.insert(format!("photos/{i}.jpg"), noise(200_000, i + 1));
    }
    files
}

fn tmp_left(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect()
}

fn said(run: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    )
}

/// A batch of several entries that fills the disk is not the end of the
/// run: what it wrote is removed and the entries go one at a time, as the
/// space check planned them.
#[test]
fn a_batch_the_disk_cannot_hold_goes_one_entry_at_a_time() {
    let tmp = scratch();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_FULL_ABOVE", "1")]);
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// On a small disk a run takes no more entries at once than it is sure
/// the disk will hold, so it never fills it: a batch it took back would
/// stop it here.
#[test]
fn a_small_disk_gets_batches_it_can_hold() {
    let tmp = scratch();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let out = tmp.path().join("out");
    // Room for 6 files by the free space reported, but a sixteenth of a
    // disk this small is under 1 MiB, which is held back instead, leaving
    // room for one file and the empty folder entry beside it. Two files at
    // once would fill this disk.
    let run = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_FREE", "1300000"),
            ("HATCHZIP_FULL_ABOVE", "2"),
            ("HATCHZIP_CRASH_AT", "batch-dropped"),
        ],
    );
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A journal save that fails for want of space after a batch of several
/// entries, at the rename or creating the temporary file, does not stop
/// the run.
#[test]
fn a_journal_the_disk_cannot_hold_after_a_batch_does_not_stop_the_run() {
    for at in ["rename", "create"] {
        let tmp = scratch();
        let files = files();
        let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
        let out = tmp.path().join("out");
        let env = [
            ("HATCHZIP_JOURNAL_FULL_ABOVE", "1"),
            ("HATCHZIP_JOURNAL_FULL_AT", at),
        ];
        assert_ok(&extract(&archive, &out, &env));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Right after the failed save, before anything else is written: no
/// temporary file, the journal and the archive as they were, and nothing of
/// the batch on disk. The next run finishes.
#[test]
fn a_failed_journal_save_leaves_no_temporary_file() {
    for at in ["rename", "create"] {
        let tmp = scratch();
        let files = files();
        let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
        let journal = tmp.path().join("photos.zip.hatchzip");
        let out = tmp.path().join("out");
        let before = fs::read(&archive).unwrap();
        let run = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_JOURNAL_FULL_ABOVE", "1"),
                ("HATCHZIP_JOURNAL_FULL_AT", at),
                ("HATCHZIP_CRASH_AT", "journal-not-saved"),
            ],
        );
        assert!(aborted(&run), "{at}: {}", said(&run));
        assert!(
            tmp_left(tmp.path()).is_empty(),
            "{at}: {:?}",
            tmp_left(tmp.path())
        );
        assert_eq!(fs::read(&archive).unwrap(), before, "{at}");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(saved["committed_len"], before.len() as u64, "{at}");
        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// When even one entry leaves no room for the journal, the run stops with
/// the archive untouched, says how much to free, and leaves no temporary
/// file. The next run with room finishes.
#[test]
fn no_room_for_the_journal_after_one_entry_stops_cleanly() {
    for at in ["rename", "create"] {
        let tmp = scratch();
        let files = files();
        let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let env = [
            ("HATCHZIP_JOURNAL_FULL_ABOVE", "0"),
            ("HATCHZIP_JOURNAL_FULL_AT", at),
        ];
        for _ in 0..3 {
            let run = extract(&archive, &out, &env);
            let said = said(&run);
            assert_eq!(run.status.code(), Some(1), "{at}: {said}");
            assert!(said.contains("not enough disk space to continue"), "{said}");
            assert!(said.contains("more is required"), "{said}");
            assert!(
                tmp_left(tmp.path()).is_empty(),
                "{:?}",
                tmp_left(tmp.path())
            );
            assert_eq!(fs::read(&archive).unwrap(), before);
        }
        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Each file of [`files`] with a link to it beside it.
#[cfg(unix)]
fn linked_zip(dir: &Path, files: &Files) -> std::path::PathBuf {
    use std::io::{Cursor, Write};
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in files {
        zip.start_file(name, stored).unwrap();
        zip.write_all(data).unwrap();
        let target = Path::new(name).file_name().unwrap().to_str().unwrap();
        zip.add_symlink(format!("{name}.link"), target, SimpleFileOptions::default())
            .unwrap();
    }
    let archive = dir.join("photos.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    archive
}

/// Links are claimed with the batch they are in. A batch taken back
/// claims none of them, so each is made once, where it belongs.
#[cfg(unix)]
#[test]
fn links_of_a_batch_taken_back_are_made_once() {
    let files = files();
    for knob in ["HATCHZIP_JOURNAL_FULL_ABOVE", "HATCHZIP_FULL_ABOVE"] {
        let tmp = scratch();
        let archive = linked_zip(tmp.path(), &files);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[(knob, "1")]));
        for (name, data) in &files {
            assert_eq!(&fs::read(out.join(name)).unwrap(), data, "{knob}: {name}");
            let target = Path::new(name).file_name().unwrap();
            let link = out.join(format!("{name}.link"));
            assert_eq!(fs::read_link(&link).unwrap(), Path::new(target), "{knob}");
        }
        assert_consumed(&archive);
    }
}
