//! An empty file, or one cut off before its format's start, is refused as
//! damaged (exit 4) by `list`, `check` and `extract` alike, with its name and
//! what to do next. The file stays as it was and no journal is written: an
//! empty failed download must never read as a success and be removed.

mod common;

use std::fs;

use common::*;
use tempfile::TempDir;

fn refused(name: &str, bytes: &[u8], says: &str) {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join(name);
    fs::write(&archive, bytes).unwrap();
    let a = archive.to_str().unwrap();
    for run in [
        hatchzip(&["list", a], &[]),
        hatchzip(&["check", a], &[]),
        extract(&archive, &tmp.path().join("out"), &[]),
    ] {
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(4), "{name}: {stderr}");
        assert!(stderr.contains(says), "{name}: {stderr}");
        assert!(stderr.contains(name), "{name}: {stderr}");
        assert!(!stderr.contains("EOCD"), "{name}: {stderr}");
        assert!(!stderr.contains("complete"), "{name}: {stderr}");
    }
    assert_eq!(fs::read(&archive).unwrap(), bytes, "{name}");
    assert_no_side_files(&archive);
    assert!(!tmp.path().join("out").exists(), "{name}");
}

#[test]
fn an_empty_file_is_refused_whatever_its_name() {
    for name in [
        "z.tar",
        "z.tar.gz",
        "z.tgz",
        "z.tar.bz2",
        "z.tar.xz",
        "z.tar.zst",
        "z.7z",
        "z.rar",
        "z.zip",
        "z.bin",
    ] {
        refused(
            name,
            &[],
            &format!(
                "{name} is empty (0 bytes), so there is nothing to extract; download it again. \
                 Nothing was modified"
            ),
        );
    }
}

#[test]
fn a_file_without_the_signature_its_name_promises_says_so() {
    for (name, what) in [
        ("one.7z", "a 7z"),
        ("one.rar", "a RAR"),
        ("one.tar.gz", "a gzip-compressed tar"),
        ("one.tar.bz2", "a bzip2-compressed tar"),
        ("one.tar.xz", "an xz-compressed tar"),
        ("one.tar.zst", "a zstd-compressed tar"),
    ] {
        refused(
            name,
            b"x",
            &format!(
                "{name} does not start like {what} archive, so it is damaged or not what its \
                 name says; download it again. Nothing was modified"
            ),
        );
    }
}

#[test]
fn a_tar_gz_cut_short_is_damaged_and_named() {
    let tmp = TempDir::new().unwrap();
    let whole = fs::read(targz_of(tmp.path(), "whole.tar.gz", &sample_files())).unwrap();
    for len in [40, whole.len() / 2] {
        refused(
            "cut.tar.gz",
            &whole[..len],
            "checking cut.tar.gz (nothing was changed)",
        );
    }
}

/// What the name check must not take away: a ZIP named `.7z` and a tar
/// named `.tar.gz` still open by what they hold.
#[test]
fn a_misnamed_archive_that_reads_still_lists() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let zip = zip_of(tmp.path(), "real.zip", &files);
    let named_7z = tmp.path().join("real.7z");
    fs::rename(&zip, &named_7z).unwrap();
    let tar = tar_of(tmp.path(), "real.tar", &files);
    let named_tgz = tmp.path().join("real.tar.gz");
    fs::rename(&tar, &named_tgz).unwrap();
    for path in [named_7z, named_tgz] {
        let out = hatchzip(&["list", path.to_str().unwrap()], &[]);
        assert_ok(&out);
        assert_no_side_files(&path);
    }
}
