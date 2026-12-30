//! `extract --nested`: after the archives given, the archives among the files
//! they wrote are extracted too, by name and signature, one level deep.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

use common::*;
use tempfile::TempDir;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in files {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn fixture(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/nested")
            .join(name),
    )
    .unwrap()
}

fn extract_nested(archive: &Path, out: &Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "extract",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--nested",
        "--keep-free",
        "0",
        "--yes",
    ];
    args.extend_from_slice(extra);
    hatchzip(&args, &[])
}

#[test]
fn the_archives_inside_are_extracted_one_level() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    // An archive the person already had in the destination, and one the
    // archive itself carries under an extension that is not an archive.
    let existing = zip_bytes(&[("user.txt", b"mine")]);
    fs::write(out.join("existing.zip"), &existing).unwrap();
    let mods = zip_bytes(&[("mod.class", b"x")]);
    let disguised = zip_bytes(&[("payload.txt", b"inside")]);

    let deeper = zip_bytes(&[("deeper.txt", b"three")]);
    let first = zip_bytes(&[("first.txt", b"one"), ("deeper.zip", &deeper)]);
    let mut files = Files::new();
    files.insert("second.txt".into(), b"two".to_vec());
    let second = targz_of(tmp.path(), "second.tar.gz", &files);
    let second = fs::read(second).unwrap();
    let mut mods_files = Files::new();
    mods_files.insert("mods/inner.txt".into(), b"zstd".to_vec());
    let nested_zst = tarzst_of(tmp.path(), "mods.tar.zst", &mods_files);
    let nested_zst = fs::read(nested_zst).unwrap();
    let outer = zip_bytes(&[
        ("first.zip", &first),
        ("second.tar.gz", &second),
        ("third.tar.bz2", &fixture("third.tar.bz2")),
        ("mods.tar.zst", &nested_zst),
        ("fake.tar.xz", &fixture("fake.tar.xz")),
        ("notes.zip", b"not an archive at all"),
        ("patch.dat", &disguised),
        ("mod.jar", &mods),
    ]);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer).unwrap();

    assert_ok(&extract_nested(&archive, &out, &[]));
    assert!(!archive.exists(), "the outer archive is removed");
    assert_eq!(fs::read(out.join("first/first.txt")).unwrap(), b"one");
    assert_eq!(fs::read(out.join("second/second.txt")).unwrap(), b"two");
    assert_eq!(
        fs::read(out.join("third/third.txt")).unwrap(),
        b"three-bz\n"
    );
    assert_eq!(fs::read(out.join("mods/mods/inner.txt")).unwrap(), b"zstd");
    assert!(
        !out.join("first.zip").exists()
            && !out.join("second.tar.gz").exists()
            && !out.join("third.tar.bz2").exists()
            && !out.join("mods.tar.zst").exists(),
        "the nested archives are removed in place"
    );
    assert!(
        out.join("notes.zip").exists() && out.join("fake.tar.xz").exists(),
        "a name alone is not enough"
    );
    assert!(
        out.join("patch.dat").exists() && out.join("mod.jar").exists(),
        "only archive extensions are considered, not every ZIP"
    );
    assert!(
        out.join("existing.zip").exists() && !out.join("existing").exists(),
        "only what this run wrote is a candidate"
    );
    assert_eq!(
        fs::read(out.join("existing.zip")).unwrap(),
        existing,
        "the file that was already there is untouched"
    );
    assert!(
        out.join("first/deeper.zip").exists() && !out.join("first/deeper").exists(),
        "one level only"
    );
}

#[test]
fn without_the_flag_the_archives_stay_where_they_landed() {
    let tmp = TempDir::new().unwrap();
    let inner = zip_bytes(&[("first.txt", b"one")]);
    let outer = zip_bytes(&[("first.zip", &inner)]);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer).unwrap();
    let out = tmp.path().join("out");

    let run = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    );
    assert_ok(&run);
    assert!(out.join("first.zip").exists());
    assert!(!out.join("first").exists());
}

/// With `--skip-existing`, the file at a nested archive's path is the
/// person's, not the one the run wrote, so it is not a candidate.
#[test]
fn a_skipped_file_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let user = zip_bytes(&[("user.txt", b"mine")]);
    fs::write(out.join("first.zip"), &user).unwrap();

    let inner = zip_bytes(&[("first.txt", b"one")]);
    let outer = zip_bytes(&[("first.zip", &inner)]);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer).unwrap();

    let run = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--nested",
            "--skip-existing",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    );
    assert_ok(&run);
    assert!(!out.join("first").exists(), "nothing was extracted");
    assert_eq!(fs::read(out.join("first.zip")).unwrap(), user);
}

/// With `--keep-both`, the archive's copy of a nested archive is renamed
/// beside the person's file at its path. That copy is one this run wrote,
/// so it is extracted under its new name; the person's file is not, and the
/// summary names the name the copy really got.
#[test]
fn keep_both_nested_extracts_the_archives_copy() {
    for taken in [false, true] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let user = zip_bytes(&[("user.txt", b"mine")]);
        fs::write(out.join("inner.zip"), &user).unwrap();
        let older = zip_bytes(&[("older.txt", b"older")]);
        if taken {
            fs::write(out.join("inner (2).zip"), &older).unwrap();
        }
        let copy = if taken { "inner (3)" } else { "inner (2)" };

        let inner = zip_bytes(&[("a.txt", b"from the archive")]);
        let outer = zip_bytes(&[("inner.zip", &inner), ("x.txt", b"x")]);
        let archive = tmp.path().join("outer.zip");
        fs::write(&archive, outer).unwrap();

        let run = extract_nested(&archive, &out, &["--keep-both"]);
        assert_ok(&run);
        let said = String::from_utf8_lossy(&run.stdout);
        assert!(
            !said.contains("No archives among the extracted files"),
            "{said}"
        );
        let note = format!(
            "The archive's copy of {} was saved as {}.",
            out.join("inner.zip").display(),
            out.join(format!("{copy}.zip")).display()
        );
        assert!(said.contains(&note), "{taken}: {said}");
        assert_eq!(
            fs::read(out.join(copy).join("a.txt")).unwrap(),
            b"from the archive"
        );
        assert!(!out.join(format!("{copy}.zip")).exists(), "{taken}");
        // The person's archives stay as they were, and are not extracted.
        assert_eq!(fs::read(out.join("inner.zip")).unwrap(), user);
        assert!(!out.join("inner").exists());
        if taken {
            assert_eq!(fs::read(out.join("inner (2).zip")).unwrap(), older);
            assert!(!out.join("inner (2)").exists());
        }
        assert_eq!(fs::read(out.join("x.txt")).unwrap(), b"x");
    }
}

/// `--keep-both` and `--skip-existing` hold for the nested archives too: a
/// file of the person's where a nested archive extracts stays as it was, and
/// the run goes on instead of stopping at it.
#[test]
fn keep_both_and_skip_existing_apply_to_nested_archives() {
    for flag in ["--keep-both", "--skip-existing"] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join("inner")).unwrap();
        fs::write(out.join("inner/x.txt"), b"mine").unwrap();

        let inner = zip_bytes(&[("x.txt", b"from the archive"), ("y.txt", b"y")]);
        let outer = zip_bytes(&[("inner.zip", &inner)]);
        let archive = tmp.path().join("outer.zip");
        fs::write(&archive, outer).unwrap();

        let run = extract_nested(&archive, &out, &[flag]);
        assert_ok(&run);
        assert_eq!(
            fs::read(out.join("inner/x.txt")).unwrap(),
            b"mine",
            "{flag}"
        );
        assert_eq!(fs::read(out.join("inner/y.txt")).unwrap(), b"y", "{flag}");
        assert!(!out.join("inner.zip").exists(), "{flag}");
        let beside = out.join("inner/x (2).txt");
        if flag == "--keep-both" {
            assert_eq!(fs::read(&beside).unwrap(), b"from the archive");
        } else {
            assert!(!beside.exists());
        }
    }
}

/// A `.zip` this run wrote next to the person's own `.z01` names a split set
/// whose first part is theirs. Extracting it in place would remove their
/// file, so it is not offered.
#[test]
fn a_set_whose_first_part_was_already_there_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let theirs = b"the first part of someone else's set".to_vec();
    fs::write(out.join("set.z01"), &theirs).unwrap();

    let inner = zip_bytes(&[("inside.txt", b"one")]);
    let outer = zip_bytes(&[("set.zip", &inner)]);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer).unwrap();

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("No archives among the extracted files."),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    assert_eq!(fs::read(out.join("set.z01")).unwrap(), theirs);
    assert_eq!(fs::read(out.join("set.zip")).unwrap(), inner);
}

/// An archive inside that lands next to progress files of its name would be
/// resumed from what they say, so it is not offered, and they stay as they
/// were. An archive can't bring them itself; these were in the folder.
#[test]
fn an_archive_inside_with_progress_files_next_to_it_is_not_extracted() {
    for side in [
        "inner.zip.hatchzip",
        "inner.zip.hatchzip-tail",
        "inner.zip.hatchzip-folders",
    ] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join(side), b"{}").unwrap();

        let inner = zip_bytes(&[("inside.txt", b"one")]);
        let outer = zip_bytes(&[("inner.zip", &inner)]);
        let archive = tmp.path().join("outer.zip");
        fs::write(&archive, outer).unwrap();

        let run = extract_nested(&archive, &out, &[]);
        assert_ok(&run);
        assert!(
            String::from_utf8_lossy(&run.stdout).contains("No archives among the extracted files."),
            "{side}: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        assert_eq!(fs::read(out.join("inner.zip")).unwrap(), inner, "{side}");
        assert!(!out.join("inner").exists(), "{side}");
        assert_eq!(fs::read(out.join(side)).unwrap(), b"{}", "{side}");
    }
}

fn split_files() -> Files {
    let mut files = Files::new();
    files.insert("data/big.bin".into(), noise(60_000, 5));
    files.insert("readme.txt".into(), b"split inside".to_vec());
    files
}

/// `files` as the native split ZIP `set.z01`, `set.z02`, ..., `set.zip`,
/// named and in order, with enough segments that one in the middle can go
/// missing and the set still has a `.z01` and a `.zip`.
fn split_set(files: &Files) -> Vec<(String, Vec<u8>)> {
    let tmp = TempDir::new().unwrap();
    let whole = fs::read(zip_of(tmp.path(), "whole.zip", files)).unwrap();
    let s = Split {
        size: 10_000,
        ..Split::default()
    };
    let segments = split_zip_segments(&whole, &s);
    let n = segments.len();
    assert!(n >= 4, "only {n} segments");
    segments
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| {
            let name = split_zip_name(Path::new(""), "set", i, n, false);
            (name.to_str().unwrap().to_string(), bytes)
        })
        .collect()
}

fn outer_of(parts: &[&(String, Vec<u8>)]) -> Vec<u8> {
    let entries: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    zip_bytes(&entries)
}

/// Every one of `parts` is in `out`, as it was written.
fn assert_parts(out: &Path, parts: &[&(String, Vec<u8>)]) {
    for (name, bytes) in parts {
        assert_eq!(&fs::read(out.join(name)).unwrap(), bytes, "{name}");
    }
}

fn stdout_of(run: &std::process::Output) -> String {
    String::from_utf8_lossy(&run.stdout).into_owned()
}

/// A native split ZIP the run wrote whole is one archive, found by its
/// `.z01`, whose split marker is no ZIP signature, and extracted as a set
/// in place: every segment is gone afterwards.
#[test]
fn a_split_zip_inside_is_extracted_once_as_a_set() {
    let tmp = TempDir::new().unwrap();
    let files = split_files();
    let parts = split_set(&files);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&parts.iter().collect::<Vec<_>>())).unwrap();
    let out = tmp.path().join("out");

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    let stdout = stdout_of(&run);
    assert!(
        stdout.contains("Nested archive:") && stdout.contains("The nested archive was extracted."),
        "the set is offered once: {stdout}"
    );
    assert_tree(&out.join("set"), &files);
    for (name, _) in &parts {
        assert!(!out.join(name).exists(), "{name} is left");
    }
}

/// The rest of a set next to the person's own `.z01` is not the run's set:
/// extracting it in place would remove their file.
#[test]
fn a_split_zip_whose_first_segment_was_already_there_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let parts = split_set(&split_files());
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join(&parts[0].0), &parts[0].1).unwrap();
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&parts[1..].iter().collect::<Vec<_>>())).unwrap();

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        stdout_of(&run).contains("No archives among the extracted files."),
        "{}",
        stdout_of(&run)
    );
    assert_parts(&out, &parts.iter().collect::<Vec<_>>());
}

/// With `--skip-existing`, a segment the person had stays in place of the
/// run's copy. It would be removed with the set, so the set is not offered.
#[test]
fn a_split_zip_with_a_skipped_segment_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let parts = split_set(&split_files());
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join(&parts[1].0), &parts[1].1).unwrap();
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&parts.iter().collect::<Vec<_>>())).unwrap();

    let run = extract_nested(&archive, &out, &["--skip-existing"]);
    assert_ok(&run);
    assert!(
        stdout_of(&run).contains("No archives among the extracted files."),
        "{}",
        stdout_of(&run)
    );
    assert_parts(&out, &parts.iter().collect::<Vec<_>>());
    assert!(!out.join("set").exists(), "nothing was extracted");
}

/// `.z01`, `.z03`, ... and `.zip` without the `.z02` are a set with a hole,
/// so it is not offered.
#[test]
fn a_split_zip_missing_a_middle_segment_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let parts = split_set(&split_files());
    let left: Vec<_> = parts
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 1)
        .map(|(_, p)| p)
        .collect();
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&left)).unwrap();
    let out = tmp.path().join("out");

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        stdout_of(&run).contains("No archives among the extracted files."),
        "{}",
        stdout_of(&run)
    );
    assert_parts(&out, &left);
    assert!(!out.join(&parts[1].0).exists());
    assert!(!out.join("set").exists(), "nothing was extracted");
}

/// A `.z01` and a `.zip` look like a whole set by name, but the index says
/// there are more segments. Opening it finds that, so it is not offered,
/// and no progress file or folder is left behind.
#[test]
fn a_split_zip_missing_segments_its_index_names_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let parts = split_set(&split_files());
    let ends = [&parts[0], &parts[parts.len() - 1]];
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&ends)).unwrap();
    let out = tmp.path().join("out");

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        stdout_of(&run).contains("No archives among the extracted files."),
        "{}",
        stdout_of(&run)
    );
    assert_parts(&out, &ends);
    for left in [
        "set.z01.hatchzip",
        "set.z01.hatchzip-tail",
        "set.z01.hatchzip-folders",
        "set.zip.hatchzip",
        "set",
    ] {
        assert!(!out.join(left).exists(), "{left} is left");
    }
}

/// The person's own `.z02` between the run's `.z01` and `.zip` makes the
/// set partly theirs, so it is not offered.
#[test]
fn a_split_zip_with_the_persons_middle_segment_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let parts = split_set(&split_files());
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join(&parts[1].0), &parts[1].1).unwrap();
    let theirs: Vec<_> = parts
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 1)
        .map(|(_, p)| p)
        .collect();
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&theirs)).unwrap();

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        stdout_of(&run).contains("No archives among the extracted files."),
        "{}",
        stdout_of(&run)
    );
    assert_parts(&out, &parts.iter().collect::<Vec<_>>());
    assert!(!out.join("set").exists(), "nothing was extracted");
}

/// A split set or a single archive with progress files next to it would
/// resume from what they say, so neither is offered, and nothing changes. An
/// archive can't carry such files itself (it is refused), so they are already
/// in the destination here.
#[test]
fn an_archive_with_progress_files_next_to_it_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let parts = split_set(&split_files());
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let journal = (String::from("set.z01.hatchzip"), b"{}".to_vec());
    let plain_journal = (String::from("foo.zip.hatchzip"), b"{}".to_vec());
    for (name, bytes) in [&journal, &plain_journal] {
        fs::write(out.join(name), bytes).unwrap();
    }
    let plain = (String::from("foo.zip"), zip_bytes(&[("foo.txt", b"foo")]));
    let mut all: Vec<_> = parts.iter().collect();
    all.push(&plain);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&all)).unwrap();

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        stdout_of(&run).contains("No archives among the extracted files."),
        "{}",
        stdout_of(&run)
    );
    assert_parts(&out, &all);
    assert_parts(&out, &[&journal, &plain_journal]);
    assert!(!out.join("set").exists() && !out.join("foo").exists());
}

/// A RAR set inside counts once, by its first volume, even when a later
/// volume comes first in the archive.
#[cfg(feature = "rar")]
#[test]
fn a_rar_set_inside_is_extracted_once_from_its_first_volume() {
    let tmp = TempDir::new().unwrap();
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5");
    let mut volumes: Vec<(String, Vec<u8>)> = fs::read_dir(&from)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            (name, fs::read(e.path()).unwrap())
        })
        .collect();
    volumes.sort();
    assert!(volumes.len() >= 3 && volumes[1].0 == "set.part2.rar");
    // `set.part2.rar` first, then `set.part1.rar` and the rest.
    volumes.swap(0, 1);
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&volumes.iter().collect::<Vec<_>>())).unwrap();
    let out = tmp.path().join("out");

    let run = extract_nested(&archive, &out, &[]);
    assert_ok(&run);
    let stdout = stdout_of(&run);
    assert!(
        stdout.contains("Nested archive:") && stdout.contains("set.part1.rar"),
        "the set is offered once, by its first volume: {stdout}"
    );
    assert_eq!(
        fs::read(out.join("set/game/d.pak")).unwrap(),
        noise(6_000, 9)
    );
    assert_eq!(
        fs::read(out.join("set/game/a.pak")).unwrap(),
        noise(30_000, 1)
    );
    for (name, _) in &volumes {
        assert!(!out.join(name).exists(), "{name} is left");
    }
}
/// A link inside the output can point anywhere; the scan must not follow it.
#[cfg(unix)]
#[test]
fn a_link_is_not_followed_or_extracted() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside.zip");
    fs::write(&outside, zip_bytes(&[("x.txt", b"x")])).unwrap();

    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    tar.append_link(&mut header, "link.zip", "../outside.zip")
        .unwrap();
    let archive = tmp.path().join("outer.tar");
    fs::write(&archive, tar.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract_nested(&archive, &out, &[]));
    let link = out.join("link.zip");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link survives"
    );
    assert!(outside.exists(), "what it points at is untouched");
    assert!(!out.join("link").exists(), "nothing was extracted");
}

/// The scan must not follow a Windows link either. An archive cannot carry
/// one, so the link is left in the output between two runs, the way a user
/// would. Windows makes links only with Developer Mode on or as admin; the
/// test steps aside where the machine cannot.
#[cfg(windows)]
#[test]
fn a_windows_link_is_not_followed_or_extracted() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside.zip");
    fs::write(&outside, zip_bytes(&[("x.txt", b"x")])).unwrap();

    let first = zip_bytes(&[("holder.zip", &zip_bytes(&[("y.txt", b"y")]))]);
    let archive = tmp.path().join("outer1.zip");
    fs::write(&archive, first).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract_nested(&archive, &out, &[]));

    if std::os::windows::fs::symlink_file(&outside, out.join("link.zip")).is_err() {
        return;
    }

    let second = zip_bytes(&[("holder2.zip", &zip_bytes(&[("z.txt", b"z")]))]);
    let archive = tmp.path().join("outer2.zip");
    fs::write(&archive, second).unwrap();
    assert_ok(&extract_nested(&archive, &out, &[]));

    let link = out.join("link.zip");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link survives"
    );
    assert!(outside.exists(), "what it points at is untouched");
    assert!(!out.join("link").exists(), "nothing was extracted");
}

fn split_parts(bytes: &[u8], name: &str, count: usize) -> Vec<(String, Vec<u8>)> {
    bytes
        .chunks(bytes.len().div_ceil(count))
        .enumerate()
        .map(|(i, c)| (format!("{name}.{:03}", i + 1), c.to_vec()))
        .collect()
}

#[test]
fn a_numbered_split_archive_inside_is_extracted_once_as_a_set() {
    let tmp = TempDir::new().unwrap();
    let files = split_files();
    let mut zip = split_parts(
        &fs::read(zip_of(tmp.path(), "a.zip", &files)).unwrap(),
        "a.zip",
        3,
    );
    let sevenz = split_parts(
        &fs::read(sevenz_of(tmp.path(), "b.7z", &files, true)).unwrap(),
        "b.7z",
        3,
    );
    let jar = split_parts(&zip_bytes(&[("mod.class", b"x")]), "mod.jar", 2);
    zip.swap(0, 1);

    let all: Vec<_> = zip.iter().chain(&sevenz).chain(&jar).collect();
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer_of(&all)).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract_nested(&archive, &out, &[]));
    assert_tree(&out.join("a"), &files);
    assert_tree(&out.join("b"), &files);
    for (name, _) in zip.iter().chain(&sevenz) {
        assert!(!out.join(name).exists(), "{name} is left");
    }
    assert_parts(&out, &jar.iter().collect::<Vec<_>>());
    assert!(!out.join("mod").exists());
}

#[test]
fn an_incomplete_or_mixed_numbered_split_is_not_extracted() {
    let tmp = TempDir::new().unwrap();
    let files = split_files();
    let parts = split_parts(
        &fs::read(sevenz_of(tmp.path(), "gap.7z", &files, true)).unwrap(),
        "gap.7z",
        3,
    );
    let kept = [&parts[0], &parts[2]];
    let out = tmp.path().join("out");
    let archive = tmp.path().join("gap.zip");
    fs::write(&archive, outer_of(&kept)).unwrap();
    assert_ok(&extract_nested(&archive, &out, &[]));
    assert_parts(&out, &kept);
    assert!(!out.join("gap").exists());

    let mixed = split_parts(
        &fs::read(zip_of(tmp.path(), "mix.zip", &files)).unwrap(),
        "mix.zip",
        3,
    );
    fs::write(out.join(&mixed[2].0), &mixed[2].1).unwrap();
    let archive2 = tmp.path().join("mix.zip");
    fs::write(&archive2, outer_of(&[&mixed[0], &mixed[1]])).unwrap();
    assert_ok(&extract_nested(&archive2, &out, &[]));
    assert_parts(&out, &mixed.iter().collect::<Vec<_>>());
    assert!(!out.join("mix").exists());
}

/// xz in 1 MiB blocks, so a nested file of several can be freed in place.
fn xz_blocks(data: &[u8]) -> Vec<u8> {
    use lzma_rust2::{XzOptions, XzWriter};
    let mut opts = XzOptions::with_preset(0);
    opts.set_block_size(std::num::NonZeroU64::new(1024 * 1024));
    let mut w = XzWriter::new(Vec::new(), opts).unwrap();
    w.write_all(data).unwrap();
    w.finish().unwrap()
}

/// Only real archives are offered. A bare `.xz`, `.zst`, `.gz` or `.bz2` is
/// usually a log, a man page or a web asset, and extracting it in place
/// removes a file gzip may not write again byte for byte, so it is left as
/// it landed, even one that holds a tar. A `.tar.xz` is offered when its
/// first header is a tar's, and not when it holds no tar.
#[test]
fn only_compressed_tars_are_offered_not_bare_compressed_files() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let image = noise(3_000_000, 17);
    let mut files = Files::new();
    files.insert("backup/notes.txt".into(), b"in a tar".to_vec());
    // Big enough for several blocks, so it is not refused in place.
    files.insert("backup/big.bin".into(), noise(2_500_000, 18));
    let tar = tar_bytes_of(&files);
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&image).unwrap();
    let gz = enc.finish().unwrap();
    let bare = [
        ("disk.img.xz", xz_blocks(&image)),
        ("backup.xz", xz_blocks(&tar)),
        ("dump.sql.gz", gz),
    ];
    let mut entries: Vec<(&str, &[u8])> = bare.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    let game = xz_blocks(&tar);
    let lying = xz_blocks(&image);
    entries.push(("game.tar.xz", &game));
    entries.push(("lying.tar.xz", &lying));
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, zip_bytes(&entries)).unwrap();

    assert_ok(&extract_nested(&archive, &out, &[]));
    for (name, bytes) in &bare {
        assert_eq!(
            &fs::read(out.join(name)).unwrap(),
            bytes,
            "{name} was touched"
        );
    }
    assert!(!out.join("disk.img").exists() && !out.join("dump.sql").exists());
    assert!(!out.join("backup.xz-extracted").exists());
    assert_eq!(
        fs::read(out.join("game/backup/notes.txt")).unwrap(),
        b"in a tar"
    );
    assert!(!out.join("game.tar.xz").exists());
    assert!(
        out.join("lying.tar.xz").exists() && !out.join("lying").exists(),
        "a .tar.xz that holds no tar is not offered"
    );
}

#[test]
fn a_merge_does_not_extract_identical_nested_archives_already_on_disk() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let out = dir.join("out");
    fs::create_dir(&out).unwrap();
    let inner = zip_bytes(&[("inside.txt", b"mine")]);
    let files: Files = (0..64)
        .map(|i| (format!("part{i}.zip"), inner.clone()))
        .collect();
    for name in files.keys() {
        fs::write(out.join(name), &inner).unwrap();
    }
    // Deflate every inner ZIP so its index cannot be read as the outer index.
    let outer = zip_bytes(
        &files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect::<Vec<_>>(),
    );
    let a = dir.join("a.zip");
    let b = dir.join("b.zip");
    fs::write(&a, &outer).unwrap();
    fs::write(&b, &outer).unwrap();
    assert_ok(&hatchzip(
        &[
            "extract",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--nested",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    ));
    assert_eq!(fs::read_dir(&out).unwrap().count(), files.len());
    for (name, bytes) in files {
        assert_eq!(fs::read(out.join(name)).unwrap(), bytes);
    }
    assert_consumed(&a);
    assert_consumed(&b);
}

fn listed(path: &Path, flags: &[&str]) -> String {
    let mut args = vec!["list", path.to_str().unwrap()];
    args.extend_from_slice(flags);
    let output = hatchzip(&args, &[]);
    assert_ok(&output);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn list_nested_zip_in_zip_in_tar_is_read_only() {
    let tmp = TempDir::new().unwrap();
    let inner = zip_bytes(&[("leaf.txt", b"hello")]);
    let middle = zip_bytes(&[("inner.zip", &inner)]);
    let original = tar_bytes_of(&Files::from([("folder/middle.zip".into(), middle)]));
    let path = tmp.path().join("outer.tar");
    fs::write(&path, &original).unwrap();
    let chain = "outer.tar!/folder/middle.zip!/inner.zip!/leaf.txt";
    assert!(listed(&path, &["--nested"]).contains(chain));
    assert!(!listed(&path, &[]).contains("inner.zip"));
    let one = listed(&path, &["--nested=1"]);
    assert!(one.contains("middle.zip!/inner.zip"));
    assert!(!one.contains("leaf.txt"));
    let doc: serde_json::Value =
        serde_json::from_str(&listed(&path, &["--nested", "--json"])).unwrap();
    assert_eq!(doc["version"], 1);
    let archive = &doc["archives"][0];
    let rows = archive["entries"].as_array().unwrap();
    let leaf = rows
        .iter()
        .find(|e| e["path"].as_str().unwrap().ends_with(chain))
        .unwrap();
    assert_eq!(leaf["depth"], 2);
    assert_eq!(leaf["kind"], "file");
    assert_eq!(leaf["size_bytes"], 5);
    assert!(leaf.get("nested_skip").is_none());
    assert_eq!(
        archive["entry_count"],
        rows.iter().filter(|e| e["depth"] == 0).count()
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn list_nested_limits_depth_and_requires_explicit_package_opt_in() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("bundle.zip");
    let inner = zip_bytes(&[("leaf.txt", b"content")]);
    let files =
        ["a.docx", "b.XLSX", "c.jar", "d.apk", "e.epub"].map(|name| (name, inner.as_slice()));
    fs::write(&path, zip_bytes(&files)).unwrap();
    assert!(!listed(&path, &["--nested"]).contains("leaf.txt"));
    let all = listed(&path, &["--nested-all"]);
    for (name, _) in files {
        assert!(all.contains(&format!("{name}!/leaf.txt")));
    }
    let mut deep = inner;
    for _ in 0..4 {
        deep = zip_bytes(&[("next.zip", &deep)]);
    }
    fs::write(&path, deep).unwrap();
    let default = listed(&path, &["--nested"]);
    assert!(default.contains(&"next.zip!/".repeat(3)));
    assert!(!default.contains("leaf.txt"));
    assert!(listed(&path, &["--nested=8"]).contains("leaf.txt"));
    for flag in ["--nested=0", "--nested=9"] {
        assert_eq!(
            hatchzip(&["list", flag, path.to_str().unwrap()], &[])
                .status
                .code(),
            Some(2)
        );
    }
}

#[test]
fn list_nested_reports_a_bomb_and_continues_with_its_sibling() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("bundle.zip");
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(
        "bomb.tar",
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
    )
    .unwrap();
    zip.write_all(&vec![0; 2 * 1024 * 1024]).unwrap();
    zip.start_file(
        "good.zip",
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )
    .unwrap();
    zip.write_all(&zip_bytes(&[("leaf", b"ok")])).unwrap();
    fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    let doc: serde_json::Value =
        serde_json::from_str(&listed(&path, &["--nested", "--json"])).unwrap();
    let rows = doc["archives"][0]["entries"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|e| e["nested_skip"] == "expansion ratio limit reached")
    );
    assert!(
        rows.iter()
            .any(|e| e["path"].as_str().unwrap().ends_with("good.zip!/leaf"))
    );
}

#[test]
fn list_nested_streams_tar_and_seeks_in_memory_for_seven_zip() {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("bundle.zip");
    let tar = tar_bytes_of(&Files::from([("leaf.txt".into(), b"ok".to_vec())]));
    let mut seven = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    seven
        .push_archive_entry(ArchiveEntry::new_file("inner.tar"), Some(tar.as_slice()))
        .unwrap();
    let bytes = seven.finish().unwrap().into_inner();
    fs::write(&path, zip_bytes(&[("middle.7z", &bytes)])).unwrap();
    let output = listed(&path, &["--nested"]);
    assert!(
        output.contains("bundle.zip!/middle.7z!/inner.tar!/leaf.txt"),
        "{output}"
    );
}

#[test]
fn list_nested_skips_a_seekable_member_over_the_memory_cap() {
    // Make a sparse fixture so exercising the boundary costs only the headers.
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("outer.tar");
    let mut file = fs::File::create(&path).unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_path("large.7z").unwrap();
    header.set_mode(0o644);
    header.set_size(64 * 1024 * 1024 + 1);
    header.set_cksum();
    file.write_all(header.as_bytes()).unwrap();
    file.set_len(64 * 1024 * 1024 + 2048).unwrap();
    drop(file);
    assert!(listed(&path, &["--nested"]).contains("too large to look inside without extracting"));
}

#[test]
fn list_nested_zip_continues_past_the_root_directory() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("outer.zip");
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory("./", SimpleFileOptions::default())
        .unwrap();
    zip.start_file("./file.txt", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"ok").unwrap();
    let inner = zip.finish().unwrap().into_inner();
    fs::write(&path, zip_bytes(&[("inner.zip", &inner)])).unwrap();
    let output = listed(&path, &["--nested"]);
    assert!(output.contains("inner.zip!/file.txt"), "{output}");
    assert!(!output.contains("skipped"), "{output}");
}

#[test]
fn list_nested_zip_uses_central_attributes_for_symlinks() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("outer.zip");
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_symlink("link.zip", "target", SimpleFileOptions::default())
        .unwrap();
    let inner = zip.finish().unwrap().into_inner();
    fs::write(&path, zip_bytes(&[("inner.zip", &inner)])).unwrap();
    let doc: serde_json::Value =
        serde_json::from_str(&listed(&path, &["--nested", "--json"])).unwrap();
    let link = &doc["archives"][0]["entries"][1];
    assert_eq!(link["kind"], "symlink");
    assert!(link.get("nested_skip").is_none());
    assert!(listed(&path, &["--nested"]).contains("link.zip (symlink)"));
}

#[test]
fn list_nested_tar_sizes_hard_links_even_when_the_target_follows() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("outer.zip");
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Link);
    header.set_size(0);
    header.set_mode(0o644);
    tar.append_link(&mut header, "link", "target").unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(5);
    tar.append_data(&mut header, "target", &b"hello"[..])
        .unwrap();
    let inner = tar.into_inner().unwrap();
    fs::write(&path, zip_bytes(&[("inner.tar", &inner)])).unwrap();
    let doc: serde_json::Value =
        serde_json::from_str(&listed(&path, &["--nested", "--json"])).unwrap();
    let link = &doc["archives"][0]["entries"][1];
    assert_eq!(link["kind"], "hard_link");
    assert_eq!(link["size_bytes"], 5);
    assert_eq!(link["hard_link_target"], "target");
}

#[test]
fn list_nested_marks_every_archive_in_a_skipped_solid_stream() {
    let tmp = TempDir::new().unwrap();
    // Stored ZIP payloads compress together with the surrounding tar.
    let inner = zip_of_stored(
        tmp.path(),
        "inner.zip",
        &Files::from([("zeros".into(), vec![0; 1024 * 1024])]),
    );
    let bytes = fs::read(inner).unwrap();
    let path = targz_of(
        tmp.path(),
        "bundle.tar.gz",
        &Files::from([
            ("a.zip".into(), bytes.clone()),
            ("notes.txt".into(), b"ordinary file".to_vec()),
            ("report.docx".into(), bytes.clone()),
            ("z.zip".into(), bytes),
        ]),
    );
    let reason = "expansion ratio limit reached";
    let doc: serde_json::Value =
        serde_json::from_str(&listed(&path, &["--nested", "--json"])).unwrap();
    let rows = doc["archives"][0]["entries"].as_array().unwrap();
    for name in ["a.zip", "z.zip"] {
        let row = rows
            .iter()
            .find(|row| row["path"].as_str().unwrap().ends_with(name))
            .unwrap();
        assert_eq!(row["nested_skip"], reason, "{name}");
    }
    assert!(rows.iter().all(|row| row["depth"] == 0));
    assert_eq!(
        rows.iter()
            .filter(|row| row.get("nested_skip").is_some())
            .count(),
        2
    );
    assert_eq!(listed(&path, &["--nested"]).matches(reason).count(), 2);
    assert_eq!(listed(&path, &["--nested-all"]).matches(reason).count(), 3);
}
