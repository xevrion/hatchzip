//! Opt-in `--rename-trailing`: trailing spaces and dots in entry and folder
//! names become `_`, clashes are refused before the archive is modified, and
//! an interrupted extraction remembers the renamed paths across resume and
//! restore.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

const TAKEOUT_DIR: &str = "Takeout/Google Fotos/videos grandes /";
const TAKEOUT_JSON: &str =
    "Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json";
const TAKEOUT_JSON_RENAMED: &str =
    "Takeout/Google Fotos/videos grandes_/C0319.MP4.supplemental-metadata.json";

fn write_zip_entries(dir: &Path, name: &str, dirs: &[&str], files: &[(&str, &[u8])]) -> PathBuf {
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for d in dirs {
        w.add_directory(*d, stored).unwrap();
    }
    for (i, (entry, data)) in files.iter().enumerate() {
        let opts = if i % 2 == 0 { stored } else { deflated };
        w.start_file(*entry, opts).unwrap();
        w.write_all(data).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, w.finish().unwrap().into_inner()).unwrap();
    path
}

fn write_tar_entries(
    dir: &Path,
    name: &str,
    dirs: &[&str],
    files: &[(&str, &[u8])],
    links: &[(&str, &str)],
    gzipped: bool,
) -> PathBuf {
    let mut b = tar::Builder::new(Vec::new());
    for d in dirs {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        b.append_data(&mut h, d, std::io::empty()).unwrap();
    }
    for (entry, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        b.append_data(&mut h, entry, *data).unwrap();
    }
    for (link_name, target) in links {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Link);
        h.set_mode(0o644);
        h.set_size(0);
        b.append_link(&mut h, link_name, target).unwrap();
    }
    let mut bytes = b.into_inner().unwrap();
    if gzipped {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&bytes).unwrap();
        bytes = gz.finish().unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

fn extract_with_rename(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--rename-trailing",
        ],
        env,
    )
}

fn collected(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Issue #914: a Google Takeout ZIP with a trailing space in a directory name,
/// plus trailing dots and multiple trailing spaces/dots, extracts cleanly with
/// `--rename-trailing`, and `check`, `list` and `test` all handle it.
#[test]
fn google_takeout_extract_check_list_and_test_with_opt_in() {
    let tmp = TempDir::new().unwrap();
    let json_bytes = br#"{"title":"C0319.MP4"}"#.to_vec();
    let video_bytes = noise(32_768, 914);
    let notes_bytes = b"trailing dot and space\n".to_vec();
    let double_bytes = b"multiple trailing chars\n".to_vec();
    let plain_bytes = b"untouched\n".to_vec();

    let archive = write_zip_entries(
        tmp.path(),
        "takeout.zip",
        &[TAKEOUT_DIR, "Takeout/Google Fotos/empty. /"],
        &[
            (TAKEOUT_JSON, &json_bytes),
            (
                "Takeout/Google Fotos/videos grandes /C0319.MP4",
                &video_bytes,
            ),
            ("Takeout/Google Fotos/notes. /item..", &notes_bytes),
            ("Takeout/Google Fotos/double  /end.", &double_bytes),
            ("Takeout/Google Fotos/plain/normal.txt", &plain_bytes),
        ],
    );
    let a = archive.to_str().unwrap();

    // `check` and `check --json` succeed and report renamed names.
    let chk = hatchzip(&["check", a, "--keep-free", "0", "--rename-trailing"], &[]);
    assert_ok(&chk);
    assert!(stdout(&chk).contains("renamed"), "{}", stdout(&chk));

    let chk_json = hatchzip(
        &[
            "check",
            a,
            "--keep-free",
            "0",
            "--rename-trailing",
            "--json",
        ],
        &[],
    );
    assert_ok(&chk_json);
    let v: serde_json::Value = serde_json::from_slice(&chk_json.stdout).unwrap();
    assert!(v["archives"][0]["error"].is_null(), "{v}");

    // `list` and `list --json` show the renamed paths.
    let listed = hatchzip(&["list", a, "--rename-trailing"], &[]);
    assert_ok(&listed);
    let list_out = stdout(&listed).replace('\\', "/");
    assert!(list_out.contains(TAKEOUT_JSON_RENAMED), "{list_out}");
    assert!(
        list_out.contains("Takeout/Google Fotos/notes__/item__"),
        "{list_out}"
    );

    let listed_json = hatchzip(&["list", a, "--rename-trailing", "--json"], &[]);
    assert_ok(&listed_json);
    let lv: serde_json::Value = serde_json::from_slice(&listed_json.stdout).unwrap();
    let paths: BTreeSet<String> = lv["archives"][0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap().replace('\\', "/"))
        .collect();
    assert!(paths.contains(TAKEOUT_JSON_RENAMED), "{paths:?}");

    // `test` succeeds.
    assert_ok(&hatchzip(&["test", a, "--rename-trailing"], &[]));

    // `extract --rename-trailing` extracts every file byte for byte and removes the archive.
    let out = tmp.path().join("out");
    assert_ok(&extract_with_rename(&archive, &out, &[]));
    assert_consumed(&archive);

    let mut want = BTreeMap::new();
    want.insert(TAKEOUT_JSON_RENAMED.to_string(), json_bytes);
    want.insert(
        "Takeout/Google Fotos/videos grandes_/C0319.MP4".to_string(),
        video_bytes,
    );
    want.insert(
        "Takeout/Google Fotos/notes__/item__".to_string(),
        notes_bytes,
    );
    want.insert(
        "Takeout/Google Fotos/double__/end_".to_string(),
        double_bytes,
    );
    want.insert(
        "Takeout/Google Fotos/plain/normal.txt".to_string(),
        plain_bytes,
    );
    assert_eq!(collected(&out), want);
    assert!(out.join("Takeout/Google Fotos/empty__").is_dir());
}

/// Without `--rename-trailing`, existing behavior is unchanged: Windows
/// refuses the archive before touching it (and points at `--rename-trailing`),
/// while Unix keeps the original trailing space.
#[test]
fn without_opt_in_default_behavior_is_unchanged() {
    let tmp = TempDir::new().unwrap();
    let payload = br#"{"title":"C0319.MP4"}"#.to_vec();
    let archive = write_zip_entries(
        tmp.path(),
        "takeout.zip",
        &[TAKEOUT_DIR],
        &[(TAKEOUT_JSON, &payload)],
    );
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");

    #[cfg(windows)]
    {
        let a = archive.to_str().unwrap();
        let chk = hatchzip(&["check", a, "--keep-free", "0"], &[]);
        assert!(!chk.status.success(), "check should refuse on Windows");
        let err = stderr(&chk);
        assert!(
            err.contains("Windows removes a trailing dot or space from names"),
            "{err}"
        );
        assert!(err.contains("--rename-trailing"), "{err}");

        let run = extract(&archive, &out, &[]);
        assert!(!run.status.success(), "extract should refuse on Windows");
        let err = stderr(&run);
        assert!(
            err.contains("Windows removes a trailing dot or space from names"),
            "{err}"
        );
        assert!(err.contains("--rename-trailing"), "{err}");
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!out.exists());
    }

    #[cfg(unix)]
    {
        let _ = before;
        assert_ok(&extract(&archive, &out, &[]));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join(TAKEOUT_JSON)).unwrap(), payload);
        assert!(!out.join(TAKEOUT_JSON_RENAMED).exists());
    }
}

/// `--rename-trailing` applies consistently across ZIP, 7z, tar and `.tar.gz`,
/// including tar hard links to and from renamed paths.
#[test]
fn rename_trailing_works_across_formats() {
    let payload_a = noise(12_000, 1);
    let payload_b = noise(8_000, 2);

    // 7z
    {
        let tmp = TempDir::new().unwrap();
        let mut files = Files::new();
        files.insert(TAKEOUT_JSON.into(), payload_a.clone());
        files.insert("dir./file ".into(), payload_b.clone());
        let archive = sevenz_of(tmp.path(), "takeout.7z", &files, false);
        let out = tmp.path().join("out");
        assert_ok(&extract_with_rename(&archive, &out, &[]));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join(TAKEOUT_JSON_RENAMED)).unwrap(), payload_a);
        assert_eq!(fs::read(out.join("dir_/file_")).unwrap(), payload_b);
    }

    // tar and .tar.gz with hard links
    for (name, gzipped) in [("takeout.tar", false), ("takeout.tar.gz", true)] {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_entries(
            tmp.path(),
            name,
            &[TAKEOUT_DIR],
            &[(TAKEOUT_JSON, &payload_a), ("dir./file ", &payload_b)],
            &[("dir./link ", TAKEOUT_JSON), ("plain-link", "dir./file ")],
            gzipped,
        );
        let out = tmp.path().join("out");
        assert_ok(&extract_with_rename(&archive, &out, &[]));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join(TAKEOUT_JSON_RENAMED)).unwrap(), payload_a);
        assert_eq!(fs::read(out.join("dir_/file_")).unwrap(), payload_b);
        assert_eq!(fs::read(out.join("dir_/link_")).unwrap(), payload_a);
        assert_eq!(fs::read(out.join("plain-link")).unwrap(), payload_b);
    }
}

/// Every kind of clash introduced by `--rename-trailing` is refused before
/// the archive is modified: file vs file, trailing space vs trailing dot,
/// distinct directories holding different files, file vs directory, nested
/// renamed ancestors, case-insensitive clashes and pre-existing disk paths.
#[test]
fn clashes_are_refused_before_archive_is_touched() {
    type Entries<'a> = &'a [(&'a str, &'a [u8])];
    let cases: &[(&str, Entries<'_>)] = &[
        // File vs existing file with underscore.
        ("file_vs_underscore", &[("foo ", b"1"), ("foo_", b"2")]),
        // Trailing space vs trailing dot.
        ("space_vs_dot", &[("foo ", b"1"), ("foo.", b"2")]),
        // Two distinct directories with DIFFERENT files must clash, never merge.
        (
            "dirs_different_files",
            &[
                ("Takeout/videos grandes /a.txt", b"1"),
                ("Takeout/videos grandes_/b.txt", b"2"),
            ],
        ),
        // Two distinct directories: trailing space vs trailing dot.
        (
            "dirs_space_vs_dot",
            &[("dir /a.txt", b"1"), ("dir./b.txt", b"2")],
        ),
        // File vs directory after normalization.
        ("file_vs_dir", &[("foo ", b"1"), ("foo_/bar.txt", b"2")]),
        ("dir_vs_file", &[("foo /bar.txt", b"1"), ("foo_", b"2")]),
        // Nested renamed ancestor clash.
        (
            "nested_ancestor",
            &[("a /b /x.txt", b"1"), ("a /b_/y.txt", b"2")],
        ),
    ];

    for (label, entries) in cases {
        for is_tar in [false, true] {
            let tmp = TempDir::new().unwrap();
            let archive = if is_tar {
                write_tar_entries(
                    tmp.path(),
                    &format!("{label}.tar"),
                    &[],
                    entries,
                    &[],
                    false,
                )
            } else {
                write_zip_entries(tmp.path(), &format!("{label}.zip"), &[], entries)
            };
            let before = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");

            let a = archive.to_str().unwrap();
            let chk = hatchzip(&["check", a, "--keep-free", "0", "--rename-trailing"], &[]);
            assert!(
                !chk.status.success(),
                "{label} (tar={is_tar}): check should refuse"
            );

            let run = extract_with_rename(&archive, &out, &[]);
            assert!(
                !run.status.success(),
                "{label} (tar={is_tar}): extract should refuse"
            );
            let err = stderr(&run);
            assert!(
                err.contains("extraction refused"),
                "{label} (tar={is_tar}): unexpected error: {err}"
            );
            assert_eq!(
                fs::read(&archive).unwrap(),
                before,
                "{label} (tar={is_tar}): archive was modified"
            );
            assert!(
                !out.exists(),
                "{label} (tar={is_tar}): output dir was created"
            );
        }
    }

    // Case-insensitive clashes on a case-insensitive destination
    // (HATCHZIP_IGNORE_CASE=1 makes this run identically on Linux ext4 too).
    for (label, entries) in [
        (
            "case_files",
            &[("Foo ", &b"1"[..]), ("foo_", &b"2"[..])][..],
        ),
        (
            "case_dirs",
            &[("Foo /a.txt", &b"1"[..]), ("foo_/b.txt", &b"2"[..])][..],
        ),
        (
            "case_nested_dirs",
            &[("DIR/sub /a.txt", &b"1"[..]), ("dir/sub_/b.txt", &b"2"[..])][..],
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(tmp.path(), &format!("{label}.zip"), &[], entries);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let run = extract_with_rename(&archive, &out, &[("HATCHZIP_IGNORE_CASE", "1")]);
        assert!(
            !run.status.success(),
            "{label}: should refuse on ignore-case"
        );
        let err = stderr(&run);
        assert!(
            err.contains("differ only in case"),
            "{label}: unexpected error: {err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!out.exists());
    }

    // Pre-existing file or folder in the destination colliding with a renamed path.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            "disk-clash.zip",
            &[],
            &[(TAKEOUT_JSON, b"payload")],
        );
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join("Takeout/Google Fotos")).unwrap();
        // A pre-existing file where the renamed folder must be created.
        fs::write(
            out.join("Takeout/Google Fotos/videos grandes_"),
            b"existing",
        )
        .unwrap();

        let run = extract_with_rename(&archive, &out, &[]);
        assert!(
            !run.status.success(),
            "disk file-vs-dir clash should refuse"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert_eq!(
            fs::read(out.join("Takeout/Google Fotos/videos grandes_")).unwrap(),
            b"existing"
        );
    }

    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(tmp.path(), "disk-file.zip", &[], &[("foo ", b"new")]);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("foo_"), b"old").unwrap();

        let run = extract_with_rename(&archive, &out, &[]);
        assert!(!run.status.success(), "existing renamed file should refuse");
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert_eq!(fs::read(out.join("foo_")).unwrap(), b"old");
    }

    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(tmp.path(), "disk-dir.zip", &[], &[("foo ", b"new")]);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join("foo_")).unwrap();

        let run = extract_with_rename(&archive, &out, &[]);
        assert!(
            !run.status.success(),
            "existing folder at renamed file path should refuse"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(out.join("foo_").is_dir());
    }
}

/// An interrupted `--rename-trailing` extraction records the renamed paths in
/// its journal and resumes cleanly both without and with `--rename-trailing`.
#[test]
fn crash_and_resume_remembers_renamed_paths() {
    let a = noise(40_000, 11);
    let b = noise(50_000, 22);
    let c = noise(30_000, 33);
    let d = noise(20_000, 44);

    let want: BTreeMap<String, Vec<u8>> = [
        (TAKEOUT_JSON_RENAMED.to_string(), a.clone()),
        (
            "Takeout/Google Fotos/videos grandes_/b.bin".to_string(),
            b.clone(),
        ),
        (
            "Takeout/notes./sub_/c.bin".replace("notes.", "notes_"),
            c.clone(),
        ),
        ("plain/d.bin".to_string(), d.clone()),
    ]
    .into_iter()
    .collect();

    for is_tar in [false, true] {
        for point in ["after-extract", "after-journal"] {
            for pass_flag_on_resume in [false, true] {
                let tmp = TempDir::new().unwrap();
                let entries: &[(&str, &[u8])] = &[
                    (TAKEOUT_JSON, &a),
                    ("Takeout/Google Fotos/videos grandes /b.bin", &b),
                    ("Takeout/notes./sub /c.bin", &c),
                    ("plain/d.bin", &d),
                ];
                let archive = if is_tar {
                    write_tar_entries(
                        tmp.path(),
                        "takeout.tar",
                        &[TAKEOUT_DIR],
                        entries,
                        &[],
                        false,
                    )
                } else {
                    write_zip_entries(tmp.path(), "takeout.zip", &[TAKEOUT_DIR], entries)
                };
                let out = tmp.path().join("out");

                let crashed = extract_with_rename(
                    &archive,
                    &out,
                    &[
                        ("HATCHZIP_BATCH_ENTRIES", "1"),
                        ("HATCHZIP_CRASH_AT", point),
                        ("HATCHZIP_CRASH_AFTER", "1"),
                    ],
                );
                assert!(
                    aborted(&crashed),
                    "tar={is_tar} {point} resume_flag={pass_flag_on_resume}: expected crash, got {}",
                    stderr(&crashed)
                );

                // The journal must record the renamed paths at version 20.
                let [journal_path, _] = side_files(&archive);
                let journal: serde_json::Value =
                    serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
                assert_eq!(journal["version"], 20, "journal version: {journal}");
                let pairs = journal["renamed"]
                    .as_array()
                    .expect("journal records renamed paths");
                assert!(
                    pairs.iter().any(|p| p[1] == "videos grandes_"),
                    "journal missing renamed folder: {journal}"
                );

                // Resume either without or with `--rename-trailing`.
                let resumed = if pass_flag_on_resume {
                    extract_with_rename(&archive, &out, &[])
                } else {
                    extract(&archive, &out, &[])
                };
                assert_ok(&resumed);
                assert_consumed(&archive);
                assert_eq!(
                    collected(&out),
                    want,
                    "tar={is_tar} {point} resume_flag={pass_flag_on_resume}"
                );
            }
        }
    }

    // Compressed tar streamed across a crash inside a renamed path.
    {
        let tmp = TempDir::new().unwrap();
        let big = noise(200_000, 99);
        let archive = write_tar_entries(
            tmp.path(),
            "takeout.tar.gz",
            &[TAKEOUT_DIR],
            &[(TAKEOUT_JSON, &big), ("dir./tail.bin", &c)],
            &[],
            true,
        );
        let out = tmp.path().join("out");
        let step = [("HATCHZIP_STREAM_STEP", "4096")];
        let crashed = extract_with_rename(
            &archive,
            &out,
            &[
                ("HATCHZIP_STREAM_STEP", "4096"),
                ("HATCHZIP_CRASH_AT", "stream-after-journal"),
                ("HATCHZIP_CRASH_AFTER", "2"),
            ],
        );
        assert!(aborted(&crashed), "{}", stderr(&crashed));
        assert!(
            out.join(format!("{TAKEOUT_JSON_RENAMED}.hatchzip-part"))
                .exists(),
            "expected part file under renamed path"
        );
        // Resume without repeating `--rename-trailing`.
        assert_ok(&extract(&archive, &out, &step));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join(TAKEOUT_JSON_RENAMED)).unwrap(), big);
        assert_eq!(fs::read(out.join("dir_/tail.bin")).unwrap(), c);
    }
}

/// Restoring an interrupted `--rename-trailing` extraction rebuilds the archive
/// with its original entry names and leaves the already-extracted renamed files
/// intact.
#[test]
fn restore_after_crash_preserves_original_archive_names() {
    let a = noise(16_000, 101);
    let b = noise(16_000, 102);
    let c = noise(16_000, 103);

    for is_tar in [false, true] {
        let tmp = TempDir::new().unwrap();
        let entries: &[(&str, &[u8])] = &[
            (TAKEOUT_JSON, &a),
            ("Takeout/Google Fotos/videos grandes /b.bin", &b),
            ("plain/c.bin", &c),
        ];
        let archive = if is_tar {
            write_tar_entries(tmp.path(), "takeout.tar", &[], entries, &[], false)
        } else {
            write_zip_entries(tmp.path(), "takeout.zip", &[], entries)
        };
        let out = tmp.path().join("out");

        let crashed = extract_with_rename(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        assert!(aborted(&crashed), "{}", stderr(&crashed));
        let partial = collected(&out);
        assert!(!partial.is_empty());

        let restored = hatchzip(
            &[
                "restore",
                archive.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
            ],
            &[],
        );
        assert_ok(&restored);
        assert_eq!(collected(&out), partial);

        // Extracting the restored archive into a second folder with
        // `--rename-trailing` recovers the rest of the entries.
        let out2 = tmp.path().join("out2");
        assert_ok(&extract_with_rename(&archive, &out2, &[]));
        assert_consumed(&archive);

        let mut combined = partial;
        combined.extend(collected(&out2));
        let want: BTreeMap<String, Vec<u8>> = [
            (TAKEOUT_JSON_RENAMED.to_string(), a.clone()),
            (
                "Takeout/Google Fotos/videos grandes_/b.bin".to_string(),
                b.clone(),
            ),
            ("plain/c.bin".to_string(), c.clone()),
        ]
        .into_iter()
        .collect();
        assert_eq!(combined, want, "tar={is_tar}");
    }
}

/// On Unix, an extraction that started without `--rename-trailing` refuses
/// `--rename-trailing` on resume when remaining entries still hold trailing
/// spaces or dots, leaving the archive and journal intact.
#[cfg(unix)]
#[test]
fn resuming_without_initial_rename_refuses_rename_trailing() {
    let tmp = TempDir::new().unwrap();
    let archive = write_zip_entries(
        tmp.path(),
        "takeout.zip",
        &[],
        &[
            (TAKEOUT_JSON, b"first"),
            ("Takeout/Google Fotos/videos grandes /second.bin", b"second"),
            ("plain/last.bin", b"last"),
        ],
    );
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
    assert!(aborted(&crashed));
    let [journal_path, _] = side_files(&archive);
    let before_archive = fs::read(&archive).unwrap();
    let before_journal = fs::read(&journal_path).unwrap();

    let refused = extract_with_rename(&archive, &out, &[]);
    assert!(!refused.status.success());
    let err = stderr(&refused);
    assert!(
        err.contains("began without renaming trailing spaces or dots"),
        "{err}"
    );
    assert_eq!(fs::read(&archive).unwrap(), before_archive);
    assert_eq!(fs::read(&journal_path).unwrap(), before_journal);

    // Resuming without `--rename-trailing` finishes cleanly.
    assert_ok(&extract(&archive, &out, &[]));
    assert_consumed(&archive);
    assert_eq!(fs::read(out.join(TAKEOUT_JSON)).unwrap(), b"first");
}

/// Under Android rules (`HATCHZIP_ANDROID_RULES=1`), a run started without
/// `--rename-trailing` may already record automatic renames (such as `:` to
/// full-width `：`) while leaving trailing-space entries untouched. Resuming
/// that run with `--rename-trailing` must still be refused without modifying
/// the archive or journal.
#[cfg(unix)]
#[test]
fn resuming_android_run_without_initial_rename_refuses_rename_trailing() {
    let tmp = TempDir::new().unwrap();
    let archive = write_zip_entries(
        tmp.path(),
        "android-mixed.zip",
        &[],
        &[
            ("dir /x.txt", b"first"),
            ("dir /y.txt", b"second"),
            ("notes: draft.txt", b"last"),
        ],
    );
    let out = tmp.path().join("out");

    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_ANDROID_RULES", "1"),
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(aborted(&crashed), "{}", stderr(&crashed));

    let [journal_path, _] = side_files(&archive);
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert!(
        journal["renamed"]
            .as_array()
            .is_some_and(|pairs| !pairs.is_empty()),
        "expected Android automatic rename in journal: {journal}"
    );
    let before_archive = fs::read(&archive).unwrap();
    let before_journal = fs::read(&journal_path).unwrap();

    let refused = extract_with_rename(&archive, &out, &[("HATCHZIP_ANDROID_RULES", "1")]);
    assert!(!refused.status.success());
    let err = stderr(&refused);
    assert!(
        err.contains("began without renaming trailing spaces or dots"),
        "{err}"
    );
    assert_eq!(fs::read(&archive).unwrap(), before_archive);
    assert_eq!(fs::read(&journal_path).unwrap(), before_journal);

    // Resuming without `--rename-trailing` completes cleanly.
    assert_ok(&extract(&archive, &out, &[("HATCHZIP_ANDROID_RULES", "1")]));
    assert_consumed(&archive);
    assert_eq!(fs::read(out.join("dir /x.txt")).unwrap(), b"first");
    assert_eq!(fs::read(out.join("dir /y.txt")).unwrap(), b"second");
    assert_eq!(
        fs::read(out.join("notes\u{ff1a} draft.txt")).unwrap(),
        b"last"
    );
}

#[test]
fn refuses_rename_trailing_with_stdin_and_salvage() {
    let tmp = TempDir::new().unwrap();
    let archive = write_zip_entries(tmp.path(), "a.zip", &[], &[("a.txt", b"hi")]);

    let salvage = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "--salvage",
            "--rename-trailing",
        ],
        &[],
    );
    assert_eq!(salvage.status.code(), Some(2), "{}", stderr(&salvage));

    let stdin = hatchzip_input(&["extract", "-", "--rename-trailing"], &[], "");
    assert_eq!(stdin.status.code(), Some(2), "{}", stderr(&stdin));
}

/// Hard-link targets are checked against the archive's original names before
/// renames are applied: a link targeting a renamed name that the archive never
/// held must be refused, while a link targeting the original name succeeds and
/// resolves to the renamed file.
#[test]
fn hard_links_match_original_names_before_renaming() {
    let payload = b"original file bytes\n";

    // Refused: archive has `file.`, hard link targets non-existent `file_`.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_entries(
            tmp.path(),
            "dangling-renamed.tar",
            &[],
            &[("file.", payload)],
            &[("link", "file_")],
            false,
        );
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let run = extract_with_rename(&archive, &out, &[]);
        assert!(
            !run.status.success(),
            "hard link to non-existent renamed name must be refused: {}",
            stdout(&run)
        );
        let err = stderr(&run);
        assert!(
            err.contains("not a file or symbolic link in the archive"),
            "{err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!out.exists());
    }

    // Accepted: archive has `file.`, hard link targets original `file.`.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_entries(
            tmp.path(),
            "valid-original.tar",
            &[],
            &[("file.", payload)],
            &[("link", "file.")],
            false,
        );
        let out = tmp.path().join("out");
        assert_ok(&extract_with_rename(&archive, &out, &[]));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join("file_")).unwrap(), payload);
        assert_eq!(fs::read(out.join("link")).unwrap(), payload);
    }

    // Inside a renamed directory: targeting original `dir./file.` succeeds,
    // while targeting `dir_/file_`, `dir./file_` or `dir_/file.` is refused.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_entries(
            tmp.path(),
            "valid-dir.tar",
            &[],
            &[("dir./file.", payload)],
            &[("link", "dir./file.")],
            false,
        );
        let out = tmp.path().join("out");
        assert_ok(&extract_with_rename(&archive, &out, &[]));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join("dir_/file_")).unwrap(), payload);
        assert_eq!(fs::read(out.join("link")).unwrap(), payload);
    }

    for (label, bad_target) in [
        ("renamed-both", "dir_/file_"),
        ("renamed-file", "dir./file_"),
        ("renamed-dir", "dir_/file."),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_entries(
            tmp.path(),
            &format!("bad-{label}.tar"),
            &[],
            &[("dir./file.", payload)],
            &[("link", bad_target)],
            false,
        );
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let run = extract_with_rename(&archive, &out, &[]);
        assert!(
            !run.status.success(),
            "{label}: hard link targeting {bad_target:?} must be refused"
        );
        let err = stderr(&run);
        assert!(
            err.contains("not a file or symbolic link in the archive"),
            "{label}: {err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!out.exists());
    }
}

/// A ZIP with a very deep path (tens of thousands of components) must be
/// handled in linear memory and refused cleanly for length before touching
/// the archive, and a clash placed after a large entry must still be caught.
#[test]
fn deep_zip_paths_and_clash_after_large_entry_are_refused_cleanly() {
    // 20,000 nested components (~40 KB path), plus a deep path with trailing
    // dots on every component (~45 KB path).
    for (label, deep_name) in [
        ("plain_deep", format!("{}a", "a/".repeat(19_999))),
        ("dots_deep", format!("{}a.", "a./".repeat(15_000))),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            &format!("{label}.zip"),
            &[],
            &[(&deep_name, b"x")],
        );
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let run = extract_with_rename(&archive, &out, &[]);
        assert!(!run.status.success(), "{label}: expected length refusal");
        let err = stderr(&run);
        assert!(
            err.contains("longer than this system allows"),
            "{label}: unexpected error: {err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!out.exists());
    }

    // Clash placed after a large entry is still refused before touching the archive.
    {
        let tmp = TempDir::new().unwrap();
        let big = noise(256 * 1024, 77);
        let archive = write_zip_entries(
            tmp.path(),
            "clash-after-big.zip",
            &[],
            &[("big.bin", &big), ("a..", b"1"), ("a_.", b"2")],
        );
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let run = extract_with_rename(&archive, &out, &[]);
        assert!(!run.status.success(), "clash after large entry must refuse");
        assert!(stderr(&run).contains("extraction refused"));
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!out.exists());
    }
}

fn write_tar_with_symlinks(
    dir: &Path,
    name: &str,
    files: &[(&str, &[u8])],
    symlinks: &[(&str, &str)],
) -> PathBuf {
    let mut b = tar::Builder::new(Vec::new());
    for (entry, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        b.append_data(&mut h, entry, *data).unwrap();
    }
    for (link_name, target) in symlinks {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        b.append_link(&mut h, link_name, target).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, b.into_inner().unwrap()).unwrap();
    path
}

/// When a symbolic link's verbatim target refers to a path that was renamed,
/// extraction emits an end-of-run note listing that link (while ignoring
/// sibling links inside a renamed directory that still resolve cleanly,
/// respecting `--quiet`, and keeping `--progress-json` stdout clean).
#[test]
fn symlinks_pointing_to_renamed_paths_emit_end_of_run_note() {
    let files: &[(&str, &[u8])] = &[("d /f", b"hello"), ("plain.txt", b"world")];
    // `s ` -> `d /f` breaks because `d ` becomes `d_`.
    // `d /sibling` -> `f` still resolves inside `d_` and must NOT be listed.
    let symlinks: &[(&str, &str)] = &[("s ", "d /f"), ("d /sibling", "f")];

    // Normal output prints the note listing `s_ -> d /f`, not `sibling`.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_with_symlinks(tmp.path(), "links.tar", files, symlinks);
        let out = tmp.path().join("out");
        let run = extract_with_rename(&archive, &out, &[]);
        assert_ok(&run);
        assert_consumed(&archive);
        let out_text = stdout(&run);
        assert!(
            out_text.contains("1 symbolic link still points to a path that was renamed"),
            "{out_text}"
        );
        assert!(out_text.contains("s_ -> d /f"), "{out_text}");
        assert!(!out_text.contains("sibling"), "{out_text}");
        #[cfg(unix)]
        {
            assert_eq!(fs::read_link(out.join("s_")).unwrap(), Path::new("d /f"));
            assert_eq!(fs::read(out.join("d_/sibling")).unwrap(), b"hello");
        }
    }

    // `--quiet` suppresses the note.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_with_symlinks(tmp.path(), "links-q.tar", files, symlinks);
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
                "--quiet",
                "--rename-trailing",
            ],
            &[],
        );
        assert_ok(&run);
        assert!(stdout(&run).trim().is_empty(), "{}", stdout(&run));
    }

    // `--progress-json` keeps stdout pure JSONL and sends the note to stderr.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_with_symlinks(tmp.path(), "links-json.tar", files, symlinks);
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
                "--progress-json",
                "--rename-trailing",
            ],
            &[],
        );
        assert_ok(&run);
        let out_text = stdout(&run);
        for line in out_text.lines() {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap_or_else(|e| panic!("invalid JSON line {line:?}: {e}"));
        }
        assert!(stderr(&run).contains("s_ -> d /f"), "{}", stderr(&run));
    }
}

/// Resuming with `--rename-trailing` a run that began without it is always
/// refused, even when remaining entries need no rename; conversely, a run
/// started with `--rename-trailing` on an archive with no trailing spaces/dots
/// resumes cleanly with `--rename-trailing`, and omitting `--rename-trailing`
/// on resume inherits the journal mode with a note.
#[test]
fn resume_rename_trailing_tracks_initial_flag_even_without_remaining_renames() {
    // Started without `--rename-trailing`, remaining entries have NO trailing
    // spaces or dots (either plain archive or trailing entry already extracted).
    {
        let tmp = TempDir::new().unwrap();
        // Entries are extracted from the end first, so `plain/a.txt` remains
        // after batch 1 commits `plain/b.txt` (or `dir /b.txt` on Unix).
        let second = if cfg!(unix) {
            "dir /b.txt"
        } else {
            "plain/b.txt"
        };
        let archive = write_zip_entries(
            tmp.path(),
            "no-remaining-trailing.zip",
            &[],
            &[("plain/a.txt", b"first"), (second, b"second")],
        );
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
        assert!(aborted(&crashed), "{}", stderr(&crashed));
        let [journal_path, _] = side_files(&archive);
        let before_archive = fs::read(&archive).unwrap();
        let before_journal = fs::read(&journal_path).unwrap();

        let refused = extract_with_rename(&archive, &out, &[]);
        assert!(
            !refused.status.success(),
            "resuming with --rename-trailing must be refused even when remaining entries need no rename"
        );
        assert!(
            stderr(&refused).contains("began without renaming trailing spaces or dots"),
            "{}",
            stderr(&refused)
        );
        assert_eq!(fs::read(&archive).unwrap(), before_archive);
        assert_eq!(fs::read(&journal_path).unwrap(), before_journal);

        // Resuming without `--rename-trailing` succeeds.
        assert_ok(&extract(&archive, &out, &[]));
        assert_consumed(&archive);
    }

    // Started WITH `--rename-trailing` on a plain archive (no renames needed):
    // repeating `--rename-trailing` on resume succeeds, and journal stays at v3.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            "plain-with-flag.zip",
            &[],
            &[("plain/a.txt", b"first"), ("plain/b.txt", b"second")],
        );
        let out = tmp.path().join("out");

        let crashed = extract_with_rename(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        assert!(aborted(&crashed), "{}", stderr(&crashed));
        let [journal_path, _] = side_files(&archive);
        let journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal["version"], 3, "{journal}");
        assert_eq!(journal["rename_trailing"], true, "{journal}");

        assert_ok(&extract_with_rename(&archive, &out, &[]));
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join("plain/a.txt")).unwrap(), b"first");
        assert_eq!(fs::read(out.join("plain/b.txt")).unwrap(), b"second");
    }

    // Started WITH `--rename-trailing`, resumed WITHOUT it: inherits journal
    // mode and prints a clear note.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            "omit-on-resume.zip",
            &[],
            &[(TAKEOUT_JSON, b"first"), ("plain/b.txt", b"second")],
        );
        let out = tmp.path().join("out");

        let crashed = extract_with_rename(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        assert!(aborted(&crashed), "{}", stderr(&crashed));

        let resumed = extract(&archive, &out, &[]);
        assert_ok(&resumed);
        assert!(
            stdout(&resumed).contains("started with --rename-trailing"),
            "{}",
            stdout(&resumed)
        );
        assert_consumed(&archive);
        assert_eq!(fs::read(out.join(TAKEOUT_JSON_RENAMED)).unwrap(), b"first");
    }
}

/// CLI help for `--rename-trailing` notes that `--only` and `--exclude` match
/// the renamed names.
#[test]
fn help_text_documents_only_and_exclude_match_renamed_names() {
    let out = hatchzip(&["extract", "--help"], &[]);
    assert_ok(&out);
    let text = stdout(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        text.contains("--only and --exclude match the renamed names"),
        "{text}"
    );
}

/// After an interrupted restore (`journal.restoring` set and the new index
/// already appended past `committed_len`), running `extract --rename-trailing`
/// on an extraction that began without it must refuse BEFORE `restore::recover`
/// runs, leaving both the archive bytes/length and the journal bytes unchanged.
#[test]
fn interrupted_restore_refuses_rename_trailing_without_modifying_archive_or_journal() {
    let tmp = TempDir::new().unwrap();
    let archive = write_zip_entries(
        tmp.path(),
        "interrupted-restore.zip",
        &[],
        &[
            ("plain/a.txt", b"first"),
            ("plain/b.txt", b"second"),
            ("plain/c.txt", b"third"),
        ],
    );
    let out = tmp.path().join("out");

    // Start an extraction without `--rename-trailing` and crash after one commit.
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(aborted(&crashed), "{}", stderr(&crashed));

    // Start a restore and crash after the new index has been written past
    // `committed_len` and `journal.restoring` has been saved.
    let cut_restore = hatchzip(
        &[
            "restore",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ],
        &[("HATCHZIP_CRASH_AT", "restore-written")],
    );
    assert!(aborted(&cut_restore), "{}", stderr(&cut_restore));

    let [journal_path, _] = side_files(&archive);
    let before_archive = fs::read(&archive).unwrap();
    let before_journal = fs::read(&journal_path).unwrap();
    let journal: serde_json::Value = serde_json::from_slice(&before_journal).unwrap();
    assert!(
        !journal["restoring"].is_null(),
        "expected restoring state in journal: {journal}"
    );
    let committed_len = journal["committed_len"].as_u64().unwrap();
    assert!(
        before_archive.len() as u64 > committed_len,
        "expected restore-written to leave archive ({}) longer than committed_len ({committed_len})",
        before_archive.len()
    );

    // Passing `--rename-trailing` must refuse without running restore::recover().
    let refused = extract_with_rename(&archive, &out, &[]);
    assert!(
        !refused.status.success(),
        "extract --rename-trailing must be refused"
    );
    let err = stderr(&refused);
    assert!(
        err.contains("began without renaming trailing spaces or dots")
            && err.contains("Nothing was modified"),
        "{err}"
    );
    assert_eq!(
        fs::read(&archive).unwrap(),
        before_archive,
        "archive was modified despite refusal"
    );
    assert_eq!(
        fs::read(&journal_path).unwrap(),
        before_journal,
        "journal was modified despite refusal"
    );

    // Read-only `check --rename-trailing` refuses cleanly and modifies nothing.
    let chk = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--rename-trailing",
        ],
        &[],
    );
    assert!(!chk.status.success());
    assert_eq!(fs::read(&archive).unwrap(), before_archive);
    assert_eq!(fs::read(&journal_path).unwrap(), before_journal);

    // Resuming without `--rename-trailing` recovers the interrupted restore
    // and completes the extraction cleanly.
    assert_ok(&extract(&archive, &out, &[]));
    assert_consumed(&archive);
    assert_eq!(fs::read(out.join("plain/a.txt")).unwrap(), b"first");
    assert_eq!(fs::read(out.join("plain/b.txt")).unwrap(), b"second");
    assert_eq!(fs::read(out.join("plain/c.txt")).unwrap(), b"third");
}

/// With `--only` or `--exclude`, the extraction plan counts only the renames
/// affecting the selected entries (and their ancestor directories / hard-link
/// targets), both on a fresh extraction and on resume, and unselected trailing
/// or overlong entries do not inflate the count or block the run.
#[test]
fn only_and_exclude_scope_rename_count_and_handle_unselected_entries() {
    // 1. Selecting only clean entries reports 0 renamed names (omits the
    //    `renamed` plan line) on both fresh extract and resume.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            "only-clean.zip",
            &[TAKEOUT_DIR],
            &[
                (TAKEOUT_JSON, b"json"),
                ("Takeout/Google Fotos/notes. /item..", b"notes"),
                ("plain/one.txt", b"one"),
                ("plain/two.txt", b"two"),
            ],
        );
        let a = archive.to_str().unwrap();
        let out = tmp.path().join("out");
        let o = out.to_str().unwrap();

        let crashed = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
                "--only",
                "plain",
            ],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        assert!(aborted(&crashed), "{}", stderr(&crashed));
        assert!(
            !stdout(&crashed).contains("  renamed"),
            "clean --only should not report renamed names:\n{}",
            stdout(&crashed)
        );

        let resumed = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
            ],
            &[],
        );
        assert_ok(&resumed);
        assert!(
            !stdout(&resumed).contains("  renamed"),
            "resumed clean --only should not report renamed names:\n{}",
            stdout(&resumed)
        );
        assert!(archive.exists(), "--only keeps the archive");
        assert_eq!(fs::read(out.join("plain/one.txt")).unwrap(), b"one");
        assert_eq!(fs::read(out.join("plain/two.txt")).unwrap(), b"two");
        assert!(!out.join("Takeout").exists());
    }

    // 2. Selecting one file inside one renamed folder reports only that 1
    //    ancestor rename (not unrelated renamed folders/files).
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            "only-one-renamed.zip",
            &[],
            &[
                (TAKEOUT_JSON, b"json"),
                ("Takeout/Google Fotos/notes. /item..", b"notes"),
                ("plain/one.txt", b"one"),
            ],
        );
        let a = archive.to_str().unwrap();
        let out = tmp.path().join("out");
        let o = out.to_str().unwrap();

        let run = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
                "--only",
                TAKEOUT_JSON_RENAMED,
            ],
            &[],
        );
        assert_ok(&run);
        let text = stdout(&run);
        assert!(
            text.contains("  renamed                      1 name\n")
                || text.contains("  renamed                      1 name\r\n"),
            "expected exactly 1 renamed name:\n{text}"
        );
        assert_eq!(fs::read(out.join(TAKEOUT_JSON_RENAMED)).unwrap(), b"json");
        assert!(!out.join("Takeout/Google Fotos/notes__").exists());
    }

    // 3. Excluding renamed entries removes them from the rename count.
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_zip_entries(
            tmp.path(),
            "exclude-renamed.zip",
            &[],
            &[
                (TAKEOUT_JSON, b"json"),
                ("Takeout/Google Fotos/notes. /item..", b"notes"),
                ("plain/one.txt", b"one"),
            ],
        );
        let a = archive.to_str().unwrap();
        let out = tmp.path().join("out");
        let o = out.to_str().unwrap();

        let run = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
                "--exclude",
                "Takeout/Google Fotos/notes__/**",
            ],
            &[],
        );
        assert_ok(&run);
        let text = stdout(&run);
        assert!(
            text.contains("  renamed                      1 name\n")
                || text.contains("  renamed                      1 name\r\n"),
            "expected exactly 1 renamed name after --exclude:\n{text}"
        );
        assert_eq!(fs::read(out.join(TAKEOUT_JSON_RENAMED)).unwrap(), b"json");
        assert_eq!(fs::read(out.join("plain/one.txt")).unwrap(), b"one");
        assert!(!out.join("Takeout/Google Fotos/notes__").exists());
    }

    // 4. Selecting a hard link brings its renamed target along and counts
    //    the target's renames (and not unrelated renames).
    {
        let tmp = TempDir::new().unwrap();
        let archive = write_tar_entries(
            tmp.path(),
            "only-hardlink.tar",
            &[],
            &[("dir./target.", b"payload"), ("other./unused.", b"skip")],
            &[("plain/link", "dir./target.")],
            false,
        );
        let a = archive.to_str().unwrap();
        let out = tmp.path().join("out");
        let o = out.to_str().unwrap();

        let run = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
                "--only",
                "plain/link",
            ],
            &[],
        );
        assert_ok(&run);
        let text = stdout(&run);
        assert!(
            text.contains("  renamed                      2 names\n")
                || text.contains("  renamed                      2 names\r\n"),
            "expected 2 renamed names (dir_ and dir_/target_):\n{text}"
        );
        assert_eq!(fs::read(out.join("plain/link")).unwrap(), b"payload");
        assert_eq!(fs::read(out.join("dir_/target_")).unwrap(), b"payload");
        assert!(!out.join("other_").exists());
    }

    // 5. An unselected overlong entry with trailing dots (> MAX_PATH_LEN) does
    //    not block or inflate the rename count on either fresh extract or resume.
    {
        let tmp = TempDir::new().unwrap();
        let overlong = format!("{}a.", "a./".repeat(15_000));
        let archive = write_zip_entries(
            tmp.path(),
            "only-with-overlong.zip",
            &[],
            &[
                (&overlong, b"overlong"),
                ("plain/one.txt", b"one"),
                ("plain/two.txt", b"two"),
            ],
        );
        let a = archive.to_str().unwrap();
        let out = tmp.path().join("out");
        let o = out.to_str().unwrap();

        let crashed = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
                "--only",
                "plain",
            ],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        assert!(aborted(&crashed), "{}", stderr(&crashed));
        assert!(
            !stdout(&crashed).contains("  renamed"),
            "overlong unselected entry should not inflate rename count:\n{}",
            stdout(&crashed)
        );

        let resumed = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--rename-trailing",
            ],
            &[],
        );
        assert_ok(&resumed);
        assert_eq!(fs::read(out.join("plain/one.txt")).unwrap(), b"one");
        assert_eq!(fs::read(out.join("plain/two.txt")).unwrap(), b"two");
    }
}
