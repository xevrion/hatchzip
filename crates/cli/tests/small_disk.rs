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

/// A journal save that fails for want of space after a batch of several
/// entries leaves no temporary file, and the run goes on one entry at a
/// time.
#[test]
fn a_journal_the_disk_cannot_hold_after_a_batch_does_not_stop_the_run() {
    let tmp = scratch();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_JOURNAL_FULL_ABOVE", "1")]);
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_consumed(&archive);
    assert!(
        tmp_left(tmp.path()).is_empty(),
        "{:?}",
        tmp_left(tmp.path())
    );
}

/// When even one entry leaves no room for the journal, the run stops with
/// the archive untouched, says how much to free, and leaves no temporary
/// file. The next run with room finishes.
#[test]
fn no_room_for_the_journal_after_one_entry_stops_cleanly() {
    let tmp = scratch();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_JOURNAL_FULL_ABOVE", "0")]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(said.contains("not enough disk space to continue"), "{said}");
    assert!(said.contains("more is required"), "{said}");
    assert!(
        tmp_left(tmp.path()).is_empty(),
        "{:?}",
        tmp_left(tmp.path())
    );
    assert_eq!(fs::read(&archive).unwrap(), before);
    for _ in 0..2 {
        let again = extract(&archive, &out, &[("HATCHZIP_JOURNAL_FULL_ABOVE", "0")]);
        assert_eq!(again.status.code(), Some(1));
        assert!(tmp_left(tmp.path()).is_empty());
        assert_eq!(fs::read(&archive).unwrap(), before);
    }
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}
