//! Names near the 255-byte limit most file systems put on one name. An entry
//! is first written under its name plus `.hatchzip-part` (14 bytes), and the
//! archive's progress files are its name plus a suffix, the longest being
//! `.hatchzip-folders.tmp` (21 bytes) while the folder list is saved and
//! `.hatchzip-tail.tmp` (18 bytes) while the tail is. Whatever is refused
//! must be refused before the archive is cut.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;

fn files() -> Files {
    let mut files = Files::new();
    for i in 0..6 {
        files.insert(format!("game/f{i}.bin"), noise(150_000, i));
    }
    files
}

/// `len` bytes ending in `.zip`.
fn zip_name(len: usize) -> String {
    format!("{}.zip", "a".repeat(len - ".zip".len()))
}

/// A ZIP with no folder entry, so no folder list is saved for it.
fn zip_without_folders(dir: &Path, name: &str, files: &Files) -> PathBuf {
    use std::io::Write;
    use zip::write::{SimpleFileOptions, ZipWriter};
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (n, data) in files {
        w.start_file(n, SimpleFileOptions::default()).unwrap();
        w.write_all(data).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, w.finish().unwrap().into_inner()).unwrap();
    path
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Extracts and expects it all to land.
fn works(archive: &Path, files: &Files) {
    let out = archive.parent().unwrap().join("out");
    assert_ok(&extract(archive, &out, &[]));
    for (name, data) in files {
        assert!(fs::read(out.join(name)).unwrap() == *data, "{name} differs");
    }
    assert_consumed(archive);
}

/// Extracts and expects a refusal that left the archive whole, with no
/// journal and nothing in the output.
fn refused_untouched(archive: &Path) -> String {
    let before = snapshot(archive);
    let out = archive.parent().unwrap().join("out");
    let run = extract(archive, &out, &[]);
    assert!(!run.status.success(), "should be refused");
    assert!(!aborted(&run), "crashed instead: {}", stderr(&run));
    assert_unchanged(&before);
    let [journal, _] = side_files(archive);
    assert!(!journal.exists(), "a journal was written");
    let written = fs::read_dir(&out).map_or(0, |d| d.count());
    assert_eq!(written, 0, "something was extracted");
    stderr(&run)
}

#[test]
fn entry_name_of_241_bytes_is_extracted() {
    let tmp = TempDir::new().unwrap();
    let mut files = files();
    files.insert(format!("game/{}", "e".repeat(241)), b"long".to_vec());
    let archive = zip_of(tmp.path(), "x.zip", &files);
    works(&archive, &files);
}

#[test]
fn entry_name_of_242_bytes_is_refused_up_front() {
    let tmp = TempDir::new().unwrap();
    let mut files = files();
    files.insert(format!("game/{}", "e".repeat(242)), b"long".to_vec());
    let archive = zip_of(tmp.path(), "x.zip", &files);
    let err = refused_untouched(&archive);
    assert!(err.contains("longer than"), "{err}");
    assert_no_side_files(&archive);
}

/// 255 minus `.hatchzip-folders.tmp`: the longest name an archive with a
/// folder entry can have.
#[test]
fn archive_name_of_234_bytes_with_folders_is_extracted() {
    let tmp = TempDir::new().unwrap();
    let files = files();
    let archive = zip_of(tmp.path(), &zip_name(234), &files);
    works(&archive, &files);
}

/// 255 minus `.hatchzip-tail.tmp`: the longest name when there is no folder
/// list to save.
#[test]
fn archive_name_of_237_bytes_without_folders_is_extracted() {
    let tmp = TempDir::new().unwrap();
    let files = files();
    let archive = zip_without_folders(tmp.path(), &zip_name(237), &files);
    works(&archive, &files);
}

#[test]
fn archive_names_past_the_limit_are_refused_before_the_archive_is_cut() {
    for len in [235, 237, 238, 240, 242, 246] {
        let tmp = TempDir::new().unwrap();
        let archive = zip_of(tmp.path(), &zip_name(len), &files());
        let err = refused_untouched(&archive);
        let by = format!("by at least {} characters", len - 234);
        assert!(
            err.contains("name is too long") && err.contains(&by),
            "{err}"
        );
        // A second try fails the same way, still before any cut.
        refused_untouched(&archive);
        assert_no_side_files(&archive);
    }
    for len in [238, 240] {
        let tmp = TempDir::new().unwrap();
        let archive = zip_without_folders(tmp.path(), &zip_name(len), &files());
        let err = refused_untouched(&archive);
        let by = format!("by at least {} characters", len - 237);
        assert!(err.contains(&by), "{err}");
        assert_no_side_files(&archive);
    }
}

/// At 235 to 237 bytes the saved tail's name fits but the folder list's
/// does not. The refusal comes before either is written.
#[test]
fn refused_archive_name_leaves_no_side_files() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), &zip_name(235), &files());
    refused_untouched(&archive);
    assert_no_side_files(&archive);
}

/// `check` refuses what `extract` would, with the same reason.
#[test]
fn check_refuses_an_archive_name_too_long() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), &zip_name(236), &files());
    let before = snapshot(&archive);
    let run = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert!(!run.status.success(), "check passed");
    let err = stderr(&run);
    assert!(err.contains("by at least 2 characters"), "{err}");
    assert_unchanged(&before);
    assert_no_side_files(&archive);
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), &zip_name(234), &files());
    assert_ok(&hatchzip(&["check", archive.to_str().unwrap()], &[]));
}

#[test]
fn archive_name_of_234_bytes_resumes_after_a_kill() {
    crash_and_resume(
        |dir| zip_of(dir, &zip_name(234), &files()),
        &files(),
        &[1, 3],
    );
}
