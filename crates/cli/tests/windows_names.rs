//! Opt-in Windows-compatible path normalization (`--normalize-windows-names`):
//! strips trailing spaces and dots from file and folder names (such as Google
//! Takeout exports), refuses collisions before modifying the archive, and keeps
//! in-place extraction, crash recovery, and restore working end to end.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

fn write_zip(path: &Path, dirs: &[&str], entries: &[(&str, &[u8])]) {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for dir in dirs {
        zip.add_directory(*dir, SimpleFileOptions::default())
            .unwrap();
    }
    for (i, (name, data)) in entries.iter().enumerate() {
        let method = if i % 2 == 0 {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        zip.start_file(
            *name,
            SimpleFileOptions::default().compression_method(method),
        )
        .unwrap();
        zip.write_all(data).unwrap();
    }
    fs::write(path, zip.finish().unwrap().into_inner()).unwrap();
}

fn takeout_entries() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        (
            "Takeout/Google Fotos/videos grandes /C0319.MP4",
            noise(120_000, 11),
        ),
        (
            "Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json",
            br#"{"title":"C0319.MP4","photoTakenTime":{"timestamp":"1700000000"}}"#.to_vec(),
        ),
        (
            "Takeout/Google Fotos/Album 2024 . /IMG_0001.JPG",
            noise(65_000, 12),
        ),
        (
            "Takeout/Google Fotos/Album 2024 . /IMG_0001.JPG.supplemental-metadata.json",
            br#"{"title":"IMG_0001.JPG"}"#.to_vec(),
        ),
        (
            "Takeout/Google Fotos/notes. ",
            b"album notes preserved verbatim".to_vec(),
        ),
    ]
}

fn takeout_expected() -> Files {
    let mut want = Files::new();
    for (name, data) in takeout_entries() {
        let normalized = name
            .split('/')
            .map(|part| part.trim_end_matches(['.', ' ']))
            .collect::<Vec<_>>()
            .join("/");
        want.insert(normalized, data);
    }
    want
}

fn assert_extracted_files(out: &Path, expected: &Files) {
    let mut actual = Files::new();
    for (rel, node) in manifest(out) {
        if let Node::File { .. } = node {
            actual.insert(rel.clone(), fs::read(out.join(&rel)).unwrap());
        }
    }
    assert_eq!(actual, *expected);
}

fn make_takeout_zip(dir: &Path, filename: &str) -> PathBuf {
    let entries = takeout_entries();
    let refs: Vec<(&str, &[u8])> = entries.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    let archive = dir.join(filename);
    write_zip(
        &archive,
        &[
            "Takeout/Google Fotos/videos grandes /",
            "Takeout/Google Fotos/Album 2024 . /",
        ],
        &refs,
    );
    archive
}

#[test]
fn google_takeout_trailing_spaces_extract_in_place_preserving_sidecars() {
    let tmp = TempDir::new().unwrap();
    let archive = make_takeout_zip(tmp.path(), "takeout.zip");
    let out = tmp.path().join("out");
    let a = archive.to_str().unwrap();
    let o = out.to_str().unwrap();

    // check, list, and test all accept --normalize-windows-names without modifying the archive.
    let before = fs::read(&archive).unwrap();
    let check = hatchzip(
        &[
            "check",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--normalize-windows-names",
        ],
        &[],
    );
    assert_ok(&check);
    assert!(
        String::from_utf8_lossy(&check.stdout).contains("normalized"),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );

    let listed = hatchzip(&["list", a, "--normalize-windows-names"], &[]);
    assert_ok(&listed);
    let list_stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        list_stdout
            .contains("Takeout/Google Fotos/videos grandes/C0319.MP4.supplemental-metadata.json"),
        "{list_stdout}"
    );
    assert!(
        !list_stdout.contains("videos grandes /"),
        "normalized listing should not keep trailing spaces:\n{list_stdout}"
    );

    assert_ok(&hatchzip(&["test", a, "--normalize-windows-names"], &[]));
    assert_eq!(fs::read(&archive).unwrap(), before);

    // In-place extraction removes the archive and preserves every file + JSON sidecar.
    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &[],
    );
    assert_ok(&run);
    assert_extracted_files(&out, &takeout_expected());
    assert_consumed(&archive);
}

#[test]
fn zip_crash_resume_and_restore_preserve_normalized_and_archive_names() {
    let tmp = TempDir::new().unwrap();
    let archive = make_takeout_zip(tmp.path(), "resume.zip");
    let out = tmp.path().join("out");
    let a = archive.to_str().unwrap();
    let o = out.to_str().unwrap();
    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "2"),
    ];

    let stopped = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &crash,
    );
    assert!(aborted(&stopped), "expected crash point abort");

    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
    let renamed = journal["renamed"]
        .as_array()
        .expect("journal records normalized renames");
    assert!(
        renamed.iter().any(|p| {
            p[0].as_str().map(|s| s.replace('\\', "/")).as_deref()
                == Some("Takeout/Google Fotos/videos grandes ")
                && p[1] == "videos grandes"
        }),
        "{journal}"
    );

    // Resuming works even without passing --normalize-windows-names again.
    assert_ok(&extract(&archive, &out, &[]));
    assert_extracted_files(&out, &takeout_expected());
    assert_consumed(&archive);

    // Now test crash followed by restore: archive keeps original entry names,
    // extracted files keep normalized names, and re-extracting finishes cleanly.
    let restore_archive = make_takeout_zip(tmp.path(), "restore.zip");
    let restore_out = tmp.path().join("restore-out");
    let ra = restore_archive.to_str().unwrap();
    let ro = restore_out.to_str().unwrap();

    let stopped = hatchzip(
        &[
            "extract",
            ra,
            "-o",
            ro,
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &crash,
    );
    assert!(aborted(&stopped));
    assert_ok(&hatchzip(&["restore", ra], &[]));

    // The restored ZIP still carries original archive entry names (not rewritten).
    let zip = zip::ZipArchive::new(fs::File::open(&restore_archive).unwrap()).unwrap();
    let remaining_names: BTreeSet<String> =
        zip.file_names().map(|n| n.unwrap().to_string()).collect();
    assert!(
        remaining_names
            .iter()
            .any(|n| n.contains("videos grandes /")),
        "restored archive should preserve original names: {remaining_names:?}"
    );

    // Re-extracting the restored archive into a second folder + already-extracted files
    // yields the complete normalized dataset.
    let rest_out = tmp.path().join("restore-rest");
    assert_ok(&hatchzip(
        &[
            "extract",
            ra,
            "-o",
            rest_out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &[],
    ));
    assert_consumed(&restore_archive);

    let mut combined = Files::new();
    for root in [&restore_out, &rest_out] {
        for (rel, node) in manifest(root) {
            if let Node::File { .. } = node {
                combined.insert(rel.clone(), fs::read(root.join(&rel)).unwrap());
            }
        }
    }
    assert_eq!(combined, takeout_expected());
}

#[test]
fn tar_and_targz_normalize_in_place_including_hard_links_and_stream_resume() {
    let tmp = TempDir::new().unwrap();
    let entries = takeout_entries();

    let mut tar = tar::Builder::new(Vec::new());
    for (name, data) in &entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, *name, data.as_slice())
            .unwrap();
    }
    // Hard link inside a trailing-space folder pointing at a normalized file.
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    link.set_mode(0o644);
    tar.append_link(
        &mut link,
        "Takeout/Google Fotos/videos grandes /copy.json ",
        "Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json",
    )
    .unwrap();
    let tar_bytes = tar.into_inner().unwrap();

    // Plain tar in-place extraction.
    let tar_path = tmp.path().join("takeout.tar");
    fs::write(&tar_path, &tar_bytes).unwrap();
    let tar_out = tmp.path().join("tar-out");
    assert_ok(&hatchzip(
        &[
            "extract",
            tar_path.to_str().unwrap(),
            "-o",
            tar_out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &[],
    ));
    let mut expected = takeout_expected();
    expected.insert(
        "Takeout/Google Fotos/videos grandes/copy.json".into(),
        expected["Takeout/Google Fotos/videos grandes/C0319.MP4.supplemental-metadata.json"]
            .clone(),
    );
    assert_extracted_files(&tar_out, &expected);
    assert_consumed(&tar_path);

    // Compressed tar.gz killed mid-stream inside a trailing-space folder, then resumed.
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).unwrap();
    let gz_path = tmp.path().join("takeout.tar.gz");
    fs::write(&gz_path, gz.finish().unwrap()).unwrap();
    let gz_out = tmp.path().join("gz-out");
    let step = [
        ("HATCHZIP_STREAM_STEP", "4096"),
        ("HATCHZIP_CRASH_AT", "stream-after-journal"),
        ("HATCHZIP_CRASH_AFTER", "3"),
    ];
    let stopped = hatchzip(
        &[
            "extract",
            gz_path.to_str().unwrap(),
            "-o",
            gz_out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &step,
    );
    assert!(aborted(&stopped));
    assert_ok(&hatchzip(
        &[
            "extract",
            gz_path.to_str().unwrap(),
            "-o",
            gz_out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ],
        &[("HATCHZIP_STREAM_STEP", "4096")],
    ));
    assert_extracted_files(&gz_out, &expected);
    assert_consumed(&gz_path);
}

#[test]
fn collisions_and_empty_names_abort_before_modifying_archive() {
    type Entry<'a> = (&'a str, &'a [u8]);
    let cases: &[(&str, &[Entry<'_>])] = &[
        (
            "distinct-folders-merge",
            &[
                ("Takeout/videos grandes /a.mp4", b"one"),
                ("Takeout/videos grandes/b.mp4", b"two"),
            ],
        ),
        (
            "two-trailing-folders-merge",
            &[("dir /a.txt", b"one"), ("dir./b.txt", b"two")],
        ),
        (
            "case-insensitive-folders-merge",
            &[
                ("Takeout/videos grandes /a.mp4", b"one"),
                ("Takeout/VIDEOS GRANDES/b.mp4", b"two"),
            ],
        ),
        ("files-collide", &[("notes.", b"one"), ("notes", b"two")]),
        (
            "file-collides-with-folder",
            &[("album.", b"one"), ("album/photo.jpg", b"two")],
        ),
        ("empty-folder-name", &[("   /a.txt", b"one")]),
        ("empty-dots-name", &[(".../a.txt", b"one")]),
        (
            "hides-working-suffix",
            &[("report.txt.hatchzip-part ", b"one")],
        ),
    ];

    for (label, entries) in cases {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join(format!("{label}.zip"));
        write_zip(&archive, &[], entries);
        let before = fs::read(&archive).unwrap();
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
                "--normalize-windows-names",
            ],
            &[],
        );
        assert!(
            !run.status.success(),
            "{label} should have been refused\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "{label}: archive was modified"
        );
        assert!(
            !side_files(&archive)[0].exists(),
            "{label}: journal was created"
        );
        assert!(!out.exists(), "{label}: output folder was created");
    }

    // Existing file in destination at normalized path must not be overwritten without --replace.
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("existing.zip");
    write_zip(&archive, &[], &[("album /photo.jpg", b"from archive")]);
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("album")).unwrap();
    fs::write(out.join("album/photo.jpg"), b"user file").unwrap();

    let run = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &[],
    );
    assert!(!run.status.success());
    assert_eq!(fs::read(out.join("album/photo.jpg")).unwrap(), b"user file");
    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn resuming_a_non_normalized_run_with_normalize_flag_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = make_takeout_zip(tmp.path(), "plain.zip");
    let out = tmp.path().join("out");
    let a = archive.to_str().unwrap();
    let o = out.to_str().unwrap();
    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];

    // Start without --normalize-windows-names on Unix.
    assert!(aborted(&extract(&archive, &out, &crash)));

    // Resuming with --normalize-windows-names must refuse rather than split paths.
    let refused = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--normalize-windows-names",
        ],
        &[],
    );
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("began without --normalize-windows-names"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // Resuming without the flag finishes cleanly with verbatim Unix names.
    assert_ok(&extract(&archive, &out, &[]));
    assert!(
        out.join("Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json")
            .exists()
    );
    assert_consumed(&archive);
}

#[test]
fn default_behavior_without_flag_is_unchanged() {
    let tmp = TempDir::new().unwrap();
    let archive = make_takeout_zip(tmp.path(), "default.zip");
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");

    let run = extract(&archive, &out, &[]);
    if cfg!(windows) {
        assert!(!run.status.success());
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            stderr.contains("cannot be created at this location"),
            "{stderr}"
        );
        assert!(stderr.contains("--normalize-windows-names"), "{stderr}");
        assert_eq!(fs::read(&archive).unwrap(), before);
    } else {
        assert_ok(&run);
        assert!(
            out.join("Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json")
                .exists()
        );
        assert_consumed(&archive);
    }
}

#[test]
fn stdin_and_salvage_refuse_normalize_windows_names() {
    let tmp = TempDir::new().unwrap();
    let archive = make_takeout_zip(tmp.path(), "conflict.zip");
    let out = tmp.path().join("out");

    let salvage = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--salvage",
            "--normalize-windows-names",
        ],
        &[],
    );
    assert!(!salvage.status.success());
    assert_eq!(salvage.status.code(), Some(2));

    let pipe = hatchzip(
        &[
            "extract",
            "-",
            "-o",
            out.to_str().unwrap(),
            "--normalize-windows-names",
        ],
        &[],
    );
    assert!(!pipe.status.success());
    assert_eq!(pipe.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&pipe.stderr).contains("--normalize-windows-names"),
        "{}",
        String::from_utf8_lossy(&pipe.stderr)
    );
}
