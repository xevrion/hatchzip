//! `hatchzip convert`: an archive into a ZIP, through extraction in place
//! and a pack that removes its sources. Every test compares what the ZIP
//! holds with what the archive held, file by file and byte for byte, kills
//! runs at every step between and inside the two halves, and checks that a
//! refusal changes nothing.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn convert(archive: &Path, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec!["convert", s(archive), "--keep-free", "0", "--yes"];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

fn work(zip: &Path) -> PathBuf {
    suffixed(zip, ".hatchzip-converting")
}

fn journal(zip: &Path) -> PathBuf {
    suffixed(zip, ".hatchzip-convert")
}

fn status(out: &Output) -> Option<i32> {
    out.status.code()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Every file the ZIP holds, by name, decrypted with `password` if given.
/// Folders are listed with `None`.
fn zip_contents(zip: &Path, password: Option<&str>) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut archive = zip::ZipArchive::new(fs::File::open(zip).unwrap()).unwrap();
    let mut all = BTreeMap::new();
    for i in 0..archive.len() {
        let raw = archive.by_index_raw(i).unwrap();
        let name = raw.name().unwrap().into_owned();
        let dir = raw.is_dir();
        drop(raw);
        if dir {
            all.insert(name.trim_end_matches('/').to_string(), None);
            continue;
        }
        let mut data = Vec::new();
        match password {
            Some(p) => archive.by_index_decrypt(i, p.as_bytes()),
            None => archive.by_index(i),
        }
        .unwrap()
        .read_to_end(&mut data)
        .unwrap();
        all.insert(name, Some(data));
    }
    all
}

/// The ZIP holds exactly `files`, and `EMPTY_DIR` as a folder.
fn assert_zip(zip: &Path, files: &Files, password: Option<&str>) {
    let got = zip_contents(zip, password);
    let got_files: BTreeMap<&String, &Vec<u8>> = got
        .iter()
        .filter_map(|(n, d)| d.as_ref().map(|d| (n, d)))
        .collect();
    assert_eq!(
        got_files.keys().copied().collect::<Vec<_>>(),
        files.keys().collect::<Vec<_>>(),
        "names in {}",
        zip.display()
    );
    for (name, data) in files {
        assert!(got_files[name] == data, "{name} differs");
    }
    assert_eq!(
        got.get(EMPTY_DIR),
        Some(&None),
        "{EMPTY_DIR} is not a folder"
    );
}

/// The conversion is complete: the archive, the work folder and the
/// journal are gone, and the ZIP holds `files`.
fn assert_converted(archive: &Path, zip: &Path, files: &Files) {
    assert!(!archive.exists(), "{} is still there", archive.display());
    assert!(!work(zip).exists(), "the work folder is still there");
    assert!(!journal(zip).exists(), "the journal is still there");
    assert!(!suffixed(zip, ".hatchzip-pack").exists());
    assert!(!suffixed(zip, ".hatchzip-packing").exists());
    assert_no_side_files(archive);
    assert_zip(zip, files, None);
}

/// Nothing was touched: the archive is as it was and nothing was written
/// next to it.
fn assert_untouched(before: &[(PathBuf, Vec<u8>)], zip: &Path) {
    assert_unchanged(before);
    assert!(!zip.exists(), "{} was written", zip.display());
    assert!(!work(zip).exists(), "the work folder was made");
    assert!(!journal(zip).exists(), "the journal was written");
    assert_no_side_files(&before[0].0);
}

type Build = fn(&Path, &Files) -> PathBuf;

fn formats() -> Vec<(&'static str, Build)> {
    vec![
        ("zip", |d, f| zip_of(d, "game.zip.src", f)),
        ("7z", |d, f| sevenz_of(d, "game.7z", f, false)),
        ("7z solid blocks", |d, f| sevenz_of(d, "game.7z", f, true)),
        ("tar", |d, f| tar_of(d, "game.tar", f)),
        ("tar.gz", |d, f| targz_of(d, "game.tar.gz", f)),
    ]
}

/// A ZIP source would be named like its result, so it is renamed to one
/// that extract still reads by signature.
fn prepare(tmp: &Path, build: Build, files: &Files) -> (PathBuf, PathBuf) {
    let archive = build(tmp, files);
    let archive = if archive.extension().is_some_and(|e| e == "src") {
        let to = tmp.join("game.old.zip");
        fs::rename(&archive, &to).unwrap();
        to
    } else {
        archive
    };
    let zip = if archive.file_name().unwrap() == "game.old.zip" {
        tmp.join("game.old.zip.zip")
    } else {
        tmp.join("game.zip")
    };
    (archive, zip)
}

fn zip_for(archive: &Path) -> PathBuf {
    let name = archive.file_name().unwrap().to_string_lossy().into_owned();
    if name == "game.old.zip" {
        // `game.old.zip` extracts into `game.old`, so its ZIP is
        // `game.old.zip` again: it needs -o.
        archive.with_file_name("game.old.zip.zip")
    } else {
        archive.with_file_name("game.zip")
    }
}

fn convert_to(archive: &Path, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let zip = zip_for(archive);
    let mut args = vec!["-o", s(&zip)];
    args.extend_from_slice(extra);
    convert(archive, &args, env)
}

#[test]
fn every_format_converts_byte_for_byte() {
    let files = sample_files();
    for (what, build) in formats() {
        let tmp = TempDir::new().unwrap();
        let (archive, zip) = prepare(tmp.path(), build, &files);
        let run = convert_to(&archive, &[], &[]);
        assert_ok(&run);
        assert_converted(&archive, &zip, &files);
        // Info-ZIP agrees, where it is installed.
        if let Ok(t) = std::process::Command::new("unzip")
            .args(["-tq", s(&zip)])
            .output()
        {
            assert!(t.status.success(), "{what}: unzip -t failed: {}", text(&t));
        }
    }
}

#[test]
fn stored_and_levels_hold_the_same_files() {
    let files = sample_files();
    for extra in [&["--store"][..], &["--level", "1"], &["--level", "9"]] {
        let tmp = TempDir::new().unwrap();
        let archive = sevenz_of(tmp.path(), "game.7z", &files, false);
        let zip = tmp.path().join("game.zip");
        assert_ok(&convert(&archive, extra, &[]));
        assert_converted(&archive, &zip, &files);
        if extra[0] == "--store" {
            let mut z = zip::ZipArchive::new(fs::File::open(&zip).unwrap()).unwrap();
            for i in 0..z.len() {
                assert_eq!(
                    z.by_index_raw(i).unwrap().compression(),
                    zip::CompressionMethod::Stored
                );
            }
        }
    }
}

/// Modes and times survive: the tar's files have 0644 and a fixed time,
/// which the ZIP keeps and an extraction of it gives back.
#[cfg(unix)]
#[test]
fn modes_and_times_survive() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let reference = tmp.path().join("reference");
    let copy = tmp.path().join("copy.tar");
    fs::copy(&archive, &copy).unwrap();
    assert_ok(&extract(&copy, &reference, &[]));
    let zip = tmp.path().join("game.zip");
    assert_ok(&convert(&archive, &[], &[]));
    let back = tmp.path().join("back");
    assert_ok(&extract(&zip, &back, &[]));
    let (a, b) = (manifest(&reference), manifest(&back));
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    for (name, node) in &a {
        if let Node::File { .. } = node {
            assert_eq!(node, &b[name], "{name}");
        }
    }
}

#[cfg(feature = "rar")]
#[test]
fn a_rar_set_converts_byte_for_byte() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5");
    let tmp = TempDir::new().unwrap();
    for e in fs::read_dir(&fixtures).unwrap() {
        let p = e.unwrap().path();
        fs::copy(&p, tmp.path().join(p.file_name().unwrap())).unwrap();
    }
    let mut parts: Vec<PathBuf> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    parts.sort();
    let first = parts[0].clone();
    // What a plain extraction of a copy gives is what the ZIP must hold.
    let copies = tmp.path().join("copies");
    fs::create_dir(&copies).unwrap();
    for p in &parts {
        fs::copy(p, copies.join(p.file_name().unwrap())).unwrap();
    }
    let reference = tmp.path().join("reference");
    assert_ok(&extract(
        &copies.join(first.file_name().unwrap()),
        &reference,
        &[],
    ));
    let mut files = Files::new();
    for (name, node) in manifest(&reference) {
        if matches!(node, Node::File { .. }) {
            files.insert(name.clone(), fs::read(reference.join(&name)).unwrap());
        }
    }
    let zip = tmp.path().join("set.zip");
    let run = convert(&first, &["-o", s(&zip)], &[]);
    assert_ok(&run);
    let got = zip_contents(&zip, None);
    for (name, data) in &files {
        assert!(
            got.get(name).and_then(|d| d.as_ref()) == Some(data),
            "{name} differs"
        );
    }
    for p in &parts {
        assert!(!p.exists(), "{} is still there", p.display());
    }
}

/// Every place a run can die: inside the extraction, in the gap between
/// the halves, inside the pack, and around the convert journal. After each
/// kill nothing is lost, and the same command finishes with the same ZIP.
#[test]
fn a_kill_anywhere_resumes_to_the_same_zip() {
    let files = sample_files();
    let points: &[(&str, &[u32])] = &[
        ("convert-after-record", &[0]),
        ("convert-journal-made", &[0]),
        ("convert-folder-made", &[0]),
        ("convert-after-journal", &[0]),
        ("after-extract", &[0, 3]),
        ("after-journal", &[0, 3]),
        ("convert-before-packing", &[0]),
        ("convert-after-packing", &[0]),
        ("pack-after-record", &[0]),
        ("pack-after-start", &[0]),
        ("pack-after-entry", &[0, 5]),
        ("pack-after-journal", &[0]),
        ("pack-after-remove", &[0, 7]),
        ("pack-after-rename", &[0]),
        ("pack-after-rmdir", &[0]),
        ("pack-before-forget", &[0]),
        ("convert-before-forget", &[0]),
    ];
    for (what, build) in formats() {
        for &(point, afters) in points {
            for after in afters {
                let tmp = TempDir::new().unwrap();
                let (archive, zip) = prepare(tmp.path(), build, &files);
                let after = after.to_string();
                let crashed = convert_to(
                    &archive,
                    &[],
                    &[
                        ("HATCHZIP_BATCH_ENTRIES", "1"),
                        ("HATCHZIP_CRASH_AT", point),
                        ("HATCHZIP_CRASH_AFTER", &after),
                    ],
                );
                // Every point is passed at least once; a later pass may not
                // come in a format with fewer steps, and the run then ends.
                if !aborted(&crashed) {
                    assert!(
                        after != "0" && crashed.status.success(),
                        "{what} {point}#{after} did not crash: {}",
                        text(&crashed)
                    );
                    assert_converted(&archive, &zip, &files);
                    continue;
                }
                let resumed = convert_to(&archive, &[], &[]);
                assert!(
                    resumed.status.success(),
                    "{what} {point}#{after}: {}",
                    text(&resumed)
                );
                assert_converted(&archive, &zip, &files);
            }
        }
    }
}

/// Killed again and again until it finishes, with a kill in each half.
#[test]
fn kills_in_both_halves_still_finish() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &files, true);
    let zip = tmp.path().join("game.zip");
    for point in [
        "after-journal",
        "convert-after-packing",
        "pack-after-journal",
    ] {
        let crashed = convert(
            &archive,
            &[],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
            ],
        );
        assert!(aborted(&crashed), "{point}: {}", text(&crashed));
    }
    assert_ok(&convert(&archive, &[], &[]));
    assert_converted(&archive, &zip, &files);
}

/// After the last step, the journal is gone and the ZIP is the result; a
/// leftover record is never followed.
#[test]
fn a_kill_after_the_journal_leaves_the_zip_whole() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = targz_of(tmp.path(), "game.tar.gz", &files);
    let zip = tmp.path().join("game.zip");
    let crashed = convert(
        &archive,
        &[],
        &[("HATCHZIP_CRASH_AT", "convert-after-forget")],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    assert_converted(&archive, &zip, &files);
}

/// Extracting `archive`, what is left of it after a restore, into `folder`
/// next to what the restore put there gives back every file.
fn assert_all_back(archive: &Path, folder: &Path, files: &Files) {
    if archive.exists() {
        assert_ok(&extract(archive, folder, &[]));
    }
    for (name, data) in files {
        let got = fs::read(folder.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(&got == data, "{name} differs");
    }
}

#[test]
fn restore_in_every_phase_loses_nothing() {
    let files = sample_files();
    for (point, after) in [
        ("after-journal", "0"),
        ("convert-before-packing", "0"),
        ("convert-after-packing", "0"),
        ("pack-after-journal", "0"),
        ("pack-after-remove", "4"),
    ] {
        for (what, build) in formats() {
            let tmp = TempDir::new().unwrap();
            let (archive, zip) = prepare(tmp.path(), build, &files);
            let crashed = convert_to(
                &archive,
                &[],
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", after),
                ],
            );
            assert!(aborted(&crashed), "{what} {point}: {}", text(&crashed));
            let restored = convert_to(&archive, &["--restore"], &[]);
            assert!(
                restored.status.success(),
                "{what} {point}: {}",
                text(&restored)
            );
            assert!(!zip.exists(), "{what} {point}: the ZIP is still there");
            assert!(!work(&zip).exists(), "{what} {point}: work folder left");
            assert!(!journal(&zip).exists(), "{what} {point}: journal left");
            // The folder an extraction of the archive would have made.
            let name = archive.file_name().unwrap().to_string_lossy().into_owned();
            let folder = tmp.path().join(match name.as_str() {
                "game.old.zip" => "game.old",
                _ => "game",
            });
            assert_all_back(&archive, &folder, &files);
        }
    }
}

#[test]
fn restore_without_a_conversion_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), false);
    let before = snapshot(&archive);
    let run = convert(&archive, &["--restore"], &[]);
    assert!(!run.status.success());
    assert!(text(&run).contains("no conversion"), "{}", text(&run));
    assert_untouched(&before, &tmp.path().join("game.zip"));
}

#[test]
fn check_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), true);
    let before = snapshot(&archive);
    let run = convert(&archive, &["--check"], &[]);
    assert_ok(&run);
    assert!(text(&run).contains("required"), "{}", text(&run));
    assert_untouched(&before, &tmp.path().join("game.zip"));
}

/// Each case is refused before anything changes, with the reason.
fn refused(archive: &Path, extra: &[&str], env: &[(&str, &str)], says: &str) {
    let before = snapshot(archive);
    let zip = archive.with_file_name("game.zip");
    let run = convert(archive, extra, env);
    assert!(!run.status.success(), "not refused: {}", text(&run));
    assert!(
        text(&run).contains(says),
        "expected {says:?} in:\n{}",
        text(&run)
    );
    assert_unchanged(&before);
    assert!(!work(&zip).exists(), "the work folder was made");
    assert!(!journal(&zip).exists(), "the journal was written");
    assert_no_side_files(archive);
}

#[test]
fn an_existing_zip_or_work_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), false);
    let zip = tmp.path().join("game.zip");
    fs::write(&zip, b"mine").unwrap();
    refused(&archive, &[], &[], "already exists");
    assert_eq!(fs::read(&zip).unwrap(), b"mine");
    fs::remove_file(&zip).unwrap();

    fs::create_dir(work(&zip)).unwrap();
    fs::write(work(&zip).join("mine.txt"), b"mine").unwrap();
    let before = snapshot(&archive);
    let run = convert(&archive, &[], &[]);
    assert!(!run.status.success());
    assert!(text(&run).contains("already exists"), "{}", text(&run));
    assert_unchanged(&before);
    assert_eq!(fs::read(work(&zip).join("mine.txt")).unwrap(), b"mine");
    assert!(!zip.exists());

    fs::remove_dir_all(work(&zip)).unwrap();

    // Nor is a pack of that name under way, or its ZIP being written.
    for suffix in [".hatchzip-pack", ".hatchzip-packing"] {
        fs::write(suffixed(&zip, suffix), b"mine").unwrap();
        refused(&archive, &[], &[], "already exists");
        assert_eq!(fs::read(suffixed(&zip, suffix)).unwrap(), b"mine");
        fs::remove_file(suffixed(&zip, suffix)).unwrap();
    }
}

/// The ZIP of `game.img.xz` used to be named `game.img.xz-extracted.zip`. A
/// conversion stopped under that name, in either half, is not begun again as
/// `game.img.zip`: the run says how to go on, and changes nothing.
#[test]
fn a_conversion_stopped_under_the_earlier_name_is_pointed_to() {
    let data: Vec<u8> = (0..200_000u32).flat_map(u32::to_le_bytes).collect();
    for point in [
        "convert-after-journal",
        "after-journal",
        "convert-after-packing",
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("game.img.xz");
        let mut xz =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
        xz.write_all(&data).unwrap();
        fs::write(&archive, xz.finish().unwrap()).unwrap();
        let earlier = tmp.path().join("game.img.xz-extracted.zip");
        let crashed = convert(
            &archive,
            &["-o", s(&earlier)],
            &[("HATCHZIP_CRASH_AT", point)],
        );
        assert!(aborted(&crashed), "{point}: {}", text(&crashed));
        let before = manifest(tmp.path());

        for extra in [
            &[][..],
            &["-o", s(tmp.path())],
            &["--check"],
            &["--restore"],
        ] {
            let run = convert(&archive, extra, &[]);
            assert!(!run.status.success(), "{point} {extra:?}: {}", text(&run));
            assert!(
                text(&run).contains("game.img.xz-extracted.zip"),
                "{point} {extra:?}: {}",
                text(&run)
            );
            assert_eq!(manifest(tmp.path()), before, "{point} {extra:?}");
        }

        assert_ok(&convert(&archive, &["-o", s(&earlier)], &[]));
        assert!(zip_contents(&earlier, None)["game.img"].as_ref() == Some(&data));
        assert!(!tmp.path().join("game.img.zip").exists(), "{point}");
    }
}

/// Kills a conversion of `archive` at the `after`th pass of `point`.
fn crash_at(archive: &Path, point: &str, after: &str) {
    let crashed = convert(
        archive,
        &[],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", after),
        ],
    );
    assert!(aborted(&crashed), "{point}#{after}: {}", text(&crashed));
}

/// A folder of the user's, which a conversion must never touch.
#[cfg(unix)]
fn documents(dir: &Path) -> PathBuf {
    let docs = dir.join("Documents");
    fs::create_dir(&docs).unwrap();
    fs::write(docs.join("letter.txt"), b"mine").unwrap();
    docs
}

/// A link put at the work folder's name, before the conversion or while
/// it is stopped in either half, is never extracted into or packed from:
/// the pack would empty the folder it points to.
#[cfg(unix)]
#[test]
fn a_link_put_at_the_work_folder_is_never_followed() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = targz_of(tmp.path(), "game.tar.gz", &files);
    let zip = tmp.path().join("game.zip");
    let docs = documents(tmp.path());
    let before = (snapshot(&archive), manifest(&docs));
    std::os::unix::fs::symlink(&docs, work(&zip)).unwrap();
    let run = convert(&archive, &[], &[]);
    assert!(!run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("already exists"), "{}", text(&run));
    assert_unchanged(&before.0);
    assert_eq!(manifest(&docs), before.1);
    assert!(!journal(&zip).exists() && !zip.exists());
    fs::remove_file(work(&zip)).unwrap();

    for (point, after) in [
        ("convert-after-journal", "0"),
        ("after-journal", "0"),
        ("convert-after-packing", "0"),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = targz_of(tmp.path(), "game.tar.gz", &files);
        let zip = tmp.path().join("game.zip");
        let docs = documents(tmp.path());
        let before = manifest(&docs);
        crash_at(&archive, point, after);
        let moved = tmp.path().join("moved");
        fs::rename(work(&zip), &moved).unwrap();
        std::os::unix::fs::symlink(&docs, work(&zip)).unwrap();
        for extra in [&[][..], &["--restore"]] {
            let run = convert(&archive, extra, &[]);
            assert!(!run.status.success(), "{point} {extra:?}: {}", text(&run));
            assert!(
                text(&run).contains("not the work folder"),
                "{point} {extra:?}: {}",
                text(&run)
            );
            assert_eq!(manifest(&docs), before, "{point} {extra:?}");
            assert!(!zip.exists(), "{point} {extra:?}");
            assert!(journal(&zip).exists(), "{point} {extra:?}");
        }
        // With its own folder back, the conversion goes on.
        fs::remove_file(work(&zip)).unwrap();
        fs::rename(&moved, work(&zip)).unwrap();
        assert_ok(&convert(&archive, &[], &[]));
        assert_converted(&archive, &zip, &files);
        assert_eq!(manifest(&docs), before, "{point}");
    }
}

/// Another folder put in the work folder's place, whatever it holds, is
/// not taken for it either.
#[test]
fn a_work_folder_put_back_as_another_folder_is_refused() {
    let files = sample_files();
    for (point, after) in [("after-journal", "0"), ("convert-after-packing", "0")] {
        let tmp = TempDir::new().unwrap();
        let archive = sevenz_of(tmp.path(), "game.7z", &files, false);
        let zip = tmp.path().join("game.zip");
        crash_at(&archive, point, after);
        let moved = tmp.path().join("moved");
        fs::rename(work(&zip), &moved).unwrap();
        fs::create_dir(work(&zip)).unwrap();
        fs::write(work(&zip).join("planted.txt"), b"planted").unwrap();
        let run = convert(&archive, &[], &[]);
        assert!(!run.status.success(), "{point}: {}", text(&run));
        assert!(text(&run).contains("not the work folder"), "{}", text(&run));
        assert_eq!(
            fs::read(work(&zip).join("planted.txt")).unwrap(),
            b"planted"
        );
        assert!(!zip.exists(), "{point}");
        fs::remove_dir_all(work(&zip)).unwrap();
        fs::rename(&moved, work(&zip)).unwrap();
        assert_ok(&convert(&archive, &[], &[]));
        assert_converted(&archive, &zip, &files);
    }
}

/// A file that turns up at the ZIP's name while the conversion is stopped
/// is not the pack's: the run stops before packing, says so, and leaves it
/// and the journal alone.
#[test]
fn a_file_at_the_zips_name_mid_conversion_is_not_taken_for_it() {
    let files = sample_files();
    for (point, after) in [("after-journal", "0"), ("convert-after-packing", "0")] {
        let tmp = TempDir::new().unwrap();
        let archive = sevenz_of(tmp.path(), "game.7z", &files, false);
        let zip = tmp.path().join("game.zip");
        crash_at(&archive, point, after);
        fs::write(&zip, b"someone else's").unwrap();
        let run = convert(&archive, &[], &[]);
        assert!(!run.status.success(), "{point}: {}", text(&run));
        assert!(text(&run).contains("appeared while"), "{}", text(&run));
        assert!(!text(&run).contains("Converted"), "{}", text(&run));
        assert_eq!(fs::read(&zip).unwrap(), b"someone else's", "{point}");
        assert!(journal(&zip).exists(), "{point}: the journal went");
        assert!(work(&zip).is_dir(), "{point}: the work folder went");
        fs::remove_file(&zip).unwrap();
        assert_ok(&convert(&archive, &[], &[]));
        assert_converted(&archive, &zip, &files);
    }
}

/// A folder whose access control list passes on to new files gives one to
/// every extracted file. That is not refused once the archive is gone: an
/// extraction anywhere in that folder gets it again.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn an_acl_the_folder_passes_on_does_not_stop_the_pack() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &files, false);
    let zip = tmp.path().join("game.zip");
    #[cfg(target_os = "macos")]
    let set = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow read,file_inherit,directory_inherit"])
        .arg(tmp.path())
        .status();
    #[cfg(target_os = "linux")]
    let set = std::process::Command::new("setfacl")
        .args(["-d", "-m", "u:root:r"])
        .arg(tmp.path())
        .status();
    if !set.is_ok_and(|s| s.success()) {
        #[cfg(target_os = "macos")]
        panic!("chmod +a failed");
        // No setfacl, or a file system without ACLs.
        #[cfg(target_os = "linux")]
        return;
    }
    assert_ok(&convert(&archive, &[], &[]));
    assert_converted(&archive, &zip, &files);
}

/// A restore killed after it renamed the work folder still says, when run
/// again, where the files are.
#[test]
fn a_restore_killed_after_the_rename_says_where_the_files_are() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = targz_of(tmp.path(), "game.tar.gz", &files);
    let zip = tmp.path().join("game.zip");
    crash_at(&archive, "convert-after-packing", "0");
    let killed = convert(
        &archive,
        &["--restore"],
        &[("HATCHZIP_CRASH_AT", "convert-after-give-back")],
    );
    assert!(aborted(&killed), "{}", text(&killed));
    let run = convert(&archive, &["--restore"], &[]);
    assert_ok(&run);
    let folder = tmp.path().join("game");
    // The message names the folder as convert resolved it, which on
    // Windows may be the long form of a short (8.3) temp path: compared as
    // the folders they name, not as text.
    let out = text(&run);
    let said = out
        .lines()
        .find_map(|l| l.split_once("The files are in ").map(|(_, p)| p))
        .and_then(|p| p.trim_end().strip_suffix('.'))
        .unwrap_or_else(|| panic!("no folder named in:\n{out}"));
    assert_eq!(
        fs::canonicalize(said).unwrap(),
        fs::canonicalize(&folder).unwrap(),
        "{out}"
    );
    assert!(!journal(&zip).exists());
    assert_all_back(&archive, &folder, &files);
}

#[test]
fn a_zip_converted_into_its_own_name_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "game.zip", &sample_files());
    let before = snapshot(&archive);
    let run = convert(&archive, &[], &[]);
    assert!(!run.status.success());
    assert!(text(&run).contains("already exists"), "{}", text(&run));
    assert_unchanged(&before);
}

#[test]
fn a_name_without_zip_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), false);
    let to = tmp.path().join("game.7z.out");
    refused(&archive, &["-o", s(&to)], &[], "name it game.7z.zip");
}

#[test]
fn file_systems_pack_cannot_remove_from_are_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = targz_of(tmp.path(), "game.tar.gz", &sample_files());
    for (kind, says) in [("network", "network"), ("fuse", "FUSE"), ("exfat", "exFAT")] {
        refused(&archive, &[], &[("HATCHZIP_PACK_FS", kind)], says);
    }
}

#[test]
fn hard_links_are_refused() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(6);
    h.set_mode(0o644);
    b.append_data(&mut h, "game/a.txt", &b"hello\n"[..])
        .unwrap();
    let mut l = tar::Header::new_gnu();
    l.set_entry_type(tar::EntryType::Link);
    l.set_size(0);
    b.append_link(&mut l, "game/b.txt", "game/a.txt").unwrap();
    let archive = tmp.path().join("game.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    refused(&archive, &[], &[], "hard link");
}

#[cfg(windows)]
#[test]
fn links_are_refused_on_windows() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(6);
    b.append_data(&mut h, "game/a.txt", &b"hello\n"[..])
        .unwrap();
    let mut l = tar::Header::new_gnu();
    l.set_entry_type(tar::EntryType::Symlink);
    l.set_size(0);
    b.append_link(&mut l, "game/b.txt", "a.txt").unwrap();
    let archive = tmp.path().join("game.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    refused(&archive, &[], &[], "symbolic link");
}

#[test]
fn too_little_space_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), false);
    let before = snapshot(&archive);
    let run = convert(&archive, &[], &[("HATCHZIP_FREE", "1000")]);
    assert_eq!(status(&run), Some(3), "{}", text(&run));
    assert!(
        text(&run).contains("Not enough free space"),
        "{}",
        text(&run)
    );
    assert_untouched(&before, &tmp.path().join("game.zip"));
}

/// The plan asks for the busier half: room for the files beside the
/// archive's space, or for the largest file once they are out. Neither is
/// archive, files and ZIP at once.
#[test]
fn the_plan_needs_less_than_both_copies() {
    let mut files = Files::new();
    for i in 0..8 {
        files.insert(format!("game/f{i}.bin"), noise(500_000, i));
    }
    let tmp = TempDir::new().unwrap();
    let archive = zip_of_stored(tmp.path(), "game.old.zip", &files);
    let check = convert(
        &archive,
        &["--check", "-o", s(&tmp.path().join("game.zip"))],
        &[],
    );
    assert_ok(&check);
    let out = text(&check);
    let line = out.lines().find(|l| l.contains("required")).unwrap();
    // 4 MB of files: a copy of everything would need more than that.
    let needed: f64 = line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap_or(f64::MAX);
    let unit = line.split_whitespace().nth(2).unwrap();
    let bytes = needed
        * match unit {
            "KB" => 1e3,
            "MB" => 1e6,
            _ => 1e9,
        };
    assert!(bytes < 4_000_000.0, "{line}");
    // And with exactly that much free, it goes through.
    let free = (bytes as u64 + 10_000).to_string();
    let run = convert(
        &archive,
        &["-o", s(&tmp.path().join("game.zip"))],
        &[("HATCHZIP_FREE", &free)],
    );
    assert_ok(&run);
    assert_zip(&tmp.path().join("game.zip"), &files, None);
}

#[test]
fn a_journal_without_a_record_is_not_followed() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), false);
    let zip = tmp.path().join("game.zip");
    let planted = serde_json::json!({
        "kind": "hatchzip-convert",
        "version": 1,
        "id": "00000000000000000000000000000000",
        "archive": archive,
        "out": zip,
        "level": 6,
        "encrypt": false,
        "phase": "packing",
        "work_id": { "file": 1, "volume": 1 },
        "planned": { "len": 1, "encrypted": false, "entries": [] },
    });
    fs::write(journal(&zip), planted.to_string()).unwrap();
    fs::create_dir(work(&zip)).unwrap();
    fs::write(work(&zip).join("theirs.txt"), b"keep me").unwrap();
    let before = snapshot(&archive);
    let run = convert(&archive, &[], &[]);
    assert!(!run.status.success());
    assert!(text(&run).contains("no record"), "{}", text(&run));
    assert_unchanged(&before);
    assert_eq!(fs::read(work(&zip).join("theirs.txt")).unwrap(), b"keep me");
    assert!(!zip.exists());
}

static PW_IN: Secret = Secret::new("archive pass ");
static PW_OUT: Secret = Secret::new("zip pass ");
static WRONG: Secret = Secret::new("not it ");
static TYPO: Secret = Secret::new("typo-pass ");

fn aes_zip(dir: &Path, files: &Files) -> PathBuf {
    use zip::write::{SimpleFileOptions, ZipWriter};
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (name, data) in files {
        w.start_file(
            name,
            SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, &PW_IN),
        )
        .unwrap();
        w.write_all(data).unwrap();
    }
    let path = dir.join("locked.zip");
    fs::write(&path, w.finish().unwrap().into_inner()).unwrap();
    path
}

#[test]
fn an_encrypted_archive_needs_a_choice_for_the_zip() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = aes_zip(tmp.path(), &files);
    let before = snapshot(&archive);
    let zip = tmp.path().join("locked.zip.zip");
    let run = convert(&archive, &["-o", s(&zip), "--password", &*PW_IN], &[]);
    assert!(!run.status.success());
    assert!(text(&run).contains("--no-encrypt"), "{}", text(&run));
    assert_unchanged(&before);
    assert!(!zip.exists() && !work(&zip).exists() && !journal(&zip).exists());

    let run = convert(
        &archive,
        &["-o", s(&zip), "--password", &*PW_IN, "--no-encrypt"],
        &[],
    );
    assert_ok(&run);
    assert!(!archive.exists());
    assert_zip(&zip, &files, None);
}

#[test]
fn encrypt_protects_every_file_with_the_new_password() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = aes_zip(tmp.path(), &files);
    let zip = tmp.path().join("locked.zip.zip");
    let pw_file = tmp.path().join("zip-password");
    fs::write(&pw_file, format!("{PW_OUT}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pw_file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    // Killed in the pack, the same command goes on with the same password.
    let crashed = convert(
        &archive,
        &["-o", s(&zip), "--encrypt-password-file", s(&pw_file)],
        &[
            ("HATCHZIP_PASSWORD", &*PW_IN),
            ("HATCHZIP_CRASH_AT", "pack-after-journal"),
        ],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    let run = convert(
        &archive,
        &["-o", s(&zip), "--encrypt-password-file", s(&pw_file)],
        &[("HATCHZIP_PASSWORD", &*PW_IN)],
    );
    assert_ok(&run);
    assert!(!archive.exists());
    assert_zip(&zip, &files, Some(&PW_OUT));
    let mut z = zip::ZipArchive::new(fs::File::open(&zip).unwrap()).unwrap();
    for i in 0..z.len() {
        if !z.by_index_raw(i).unwrap().is_dir() {
            assert!(z.by_index(i).is_err(), "entry {i} opens without a password");
        }
    }
}

/// The archive's download mark goes on the ZIP, never on the files in the
/// work folder, which pack would refuse for a stream it does not keep.
#[cfg(windows)]
#[test]
fn the_download_mark_lands_on_the_zip_only() {
    const MARK: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.com/game.7z\r\n";
    let stream = |p: &Path| {
        let mut n = p.as_os_str().to_owned();
        n.push(":Zone.Identifier");
        PathBuf::from(n)
    };
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &files, false);
    fs::write(stream(&archive), MARK).unwrap();
    let zip = tmp.path().join("game.zip");
    let crashed = convert(
        &archive,
        &[],
        &[("HATCHZIP_CRASH_AT", "convert-before-packing")],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    for name in files.keys() {
        let file = work(&zip).join(name);
        assert!(file.is_file(), "{name}");
        assert!(
            fs::read(stream(&file)).is_err(),
            "{name} carries the mark in the work folder"
        );
    }
    assert_ok(&convert(&archive, &[], &[]));
    assert_converted(&archive, &zip, &files);
    assert_eq!(fs::read(stream(&zip)).unwrap(), MARK);
}

/// A file only its owner reads, as a password file has to be.
fn password_file(dir: &Path, name: &str, password: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("{password}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

/// A run that did not convert: it says so, and the way on is still there.
fn assert_not_converted(run: &Output, zip: &Path, what: &str) {
    assert!(!run.status.success(), "{what}: {}", text(run));
    assert!(!text(run).contains("Converted"), "{what}: {}", text(run));
    assert!(journal(zip).exists(), "{what}: the journal went");
}

/// `files` are in `folder`, each byte for byte, whatever else is there.
fn assert_holds(folder: &Path, files: &Files) {
    for (name, data) in files {
        let got = fs::read(folder.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(got == *data, "{name} differs");
    }
}

/// `files` are in `folder` or in `zip`, each byte for byte.
fn assert_between(folder: &Path, zip: &Path, files: &Files) {
    let packed = zip_contents(zip, None);
    for (name, data) in files {
        let got = match fs::read(folder.join(name)) {
            Ok(b) => b,
            Err(_) => packed
                .get(name)
                .and_then(Clone::clone)
                .unwrap_or_else(|| panic!("{name} is in neither")),
        };
        assert!(got == *data, "{name} differs");
    }
}

/// The pack half stopped before it had a journal, as it also does when it
/// finds too little space. Whatever turns up at the ZIP's name then is not
/// the pack's, for a resume or for a restore.
#[test]
fn a_file_put_at_the_zips_name_after_the_pack_stopped_is_not_the_result() {
    let files = sample_files();
    for point in ["pack-after-record", "convert-after-packing"] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        crash_at(&archive, point, "0");
        fs::write(&zip, b"my notes").unwrap();
        let run = convert(&archive, &[], &[]);
        assert_not_converted(&run, &zip, point);
        assert_eq!(fs::read(&zip).unwrap(), b"my notes");

        let back = convert(&archive, &["--restore"], &[]);
        assert_ok(&back);
        assert!(!text(&back).contains("packed so far"), "{}", text(&back));
        assert!(text(&back).contains("was left as it is"), "{}", text(&back));
        assert_eq!(fs::read(&zip).unwrap(), b"my notes");
        assert_tree(&tmp.path().join("game"), &files);
        assert!(!journal(&zip).exists());
    }
}

/// The same with no kill at all: the pack finds too little space and
/// refuses, a file turns up, and the command is run again.
#[test]
fn a_file_put_at_the_zips_name_after_a_full_disk_is_not_the_result() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    crash_at(&archive, "convert-before-packing", "0");
    let full = convert(&archive, &[], &[("HATCHZIP_FREE", "1000")]);
    assert_eq!(status(&full), Some(3), "{}", text(&full));
    fs::write(&zip, b"my notes").unwrap();
    assert_not_converted(&convert(&archive, &[], &[]), &zip, "full disk");
    assert_eq!(fs::read(&zip).unwrap(), b"my notes");
    fs::remove_file(&zip).unwrap();
    assert_ok(&convert(&archive, &[], &[]));
    assert_converted(&archive, &zip, &files);
}

/// `pack --finish` makes a normal ZIP of what is packed so far. That is not
/// the archive, so it is never called the result; restore gives the rest.
#[test]
fn a_pack_finished_partway_is_not_the_result() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    crash_at(&archive, "pack-after-remove", "1");
    assert_ok(&hatchzip(&["pack", "--finish", s(&zip)], &[]));
    let partial = fs::read(&zip).unwrap();
    let run = convert(&archive, &[], &[]);
    assert_not_converted(&run, &zip, "finished partway");
    assert!(text(&run).contains("--restore"), "{}", text(&run));

    let back = convert(&archive, &["--restore"], &[]);
    assert_ok(&back);
    assert!(fs::read(&zip).unwrap() == partial, "the ZIP was changed");
    assert_between(&tmp.path().join("game"), &zip, &files);
    assert!(!journal(&zip).exists() && !work(&zip).exists());
}

/// `pack --finish` once every file is in: the pack itself says the ZIP is
/// whole, so the conversion ends with it, and the empty folders it left go.
/// What someone put there stays, and the run says so.
#[test]
fn a_pack_finished_whole_is_the_result() {
    let files = sample_files();
    for theirs in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        crash_at(&archive, "pack-after-done", "0");
        assert_ok(&hatchzip(&["pack", "--finish", s(&zip)], &[]));
        let folder = work(&zip).join("game/data");
        assert!(folder.is_dir(), "no empty folder was left");
        if theirs {
            fs::write(folder.join("letter.txt"), b"mine").unwrap();
            fs::create_dir(work(&zip).join("their folder")).unwrap();
        }
        let run = convert(&archive, &[], &[]);
        assert!(text(&run).contains("Converted"), "{}", text(&run));
        assert!(!text(&run).contains("listed above"), "{}", text(&run));
        if theirs {
            assert_eq!(status(&run), Some(1), "{}", text(&run));
            assert_eq!(fs::read(folder.join("letter.txt")).unwrap(), b"mine");
            assert!(work(&zip).join("their folder").is_dir());
            assert!(!journal(&zip).exists());
            assert_zip(&zip, &files, None);
        } else {
            assert_ok(&run);
            assert_converted(&archive, &zip, &files);
        }
    }
}

/// On a disk that keeps case apart, README in the ZIP is not readme.
#[test]
fn a_name_in_another_case_is_another_file() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("case"), b"").unwrap();
    if tmp.path().join("CASE").exists() {
        return; // One file here; CI runs this on Linux.
    }
    let files: Files = [("d/README", "one"), ("d/readme", "two")]
        .map(|(n, d)| (n.to_string(), d.into()))
        .into();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    crash_at(&archive, "pack-after-remove", "0");
    assert_ok(&hatchzip(&["pack", "--finish", s(&zip)], &[]));
    // As many files as the archive had, one of them another.
    fs::write(work(&zip).join("d/other"), b"three").unwrap();
    assert_not_converted(&convert(&archive, &[], &[]), &zip, "one of two");
    assert_ok(&convert(&archive, &["--restore"], &[]));
    assert_between(&tmp.path().join("game"), &zip, &files);
}

/// A file the pack cannot read stops the conversion with the ZIP still
/// unnamed, instead of ending with a ZIP that lacks it.
#[cfg(unix)]
#[test]
fn a_file_the_pack_cannot_read_stops_the_conversion() {
    use std::os::unix::fs::PermissionsExt;
    let files = sample_files();
    let locked = "game/data/small.pak";
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    crash_at(&archive, "convert-after-packing", "0");
    let file = work(&zip).join(locked);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&file).is_ok() {
        return; // Root reads it anyway.
    }
    for _ in 0..2 {
        let run = convert(&archive, &[], &[]);
        assert_not_converted(&run, &zip, "unreadable file");
        assert!(text(&run).contains(locked), "{}", text(&run));
        assert!(!zip.exists(), "a ZIP without {locked} got the name");
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_ok(&convert(&archive, &[], &[]));
    assert_converted(&archive, &zip, &files);
}

/// What is asked for on a resume is what the conversion began with, or the
/// run is refused with nothing changed. In either half.
#[test]
fn a_resume_that_asks_for_something_else_is_refused() {
    let files = sample_files();
    for point in [
        "after-journal",
        "convert-after-packing",
        "pack-after-journal",
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        let pw = password_file(tmp.path(), "pw", &PW_OUT);
        crash_at(&archive, point, "0");
        let before = fs::read(journal(&zip)).unwrap();
        for extra in [
            &["--encrypt"][..],
            &["--encrypt-password-file", s(&pw)],
            &["--store"],
            &["--level", "1"],
        ] {
            let run = convert(&archive, extra, &[]);
            assert_not_converted(&run, &zip, &format!("{point} {extra:?}"));
            assert!(
                text(&run).contains("this conversion began"),
                "{point} {extra:?}: {}",
                text(&run)
            );
            assert!(fs::read(journal(&zip)).unwrap() == before, "{point}");
        }
        // Naming what it began with is fine.
        assert_ok(&convert(&archive, &["--level", "6", "--no-encrypt"], &[]));
        assert_converted(&archive, &zip, &files);
    }

    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    let pw = password_file(tmp.path(), "pw", &PW_OUT);
    let start = ["--encrypt-password-file", s(&pw)];
    let crashed = convert(&archive, &start, &[("HATCHZIP_CRASH_AT", "after-journal")]);
    assert!(aborted(&crashed), "{}", text(&crashed));
    let run = convert(&archive, &["--no-encrypt"], &[]);
    assert_not_converted(&run, &zip, "--no-encrypt");
    assert_ok(&convert(&archive, &start, &[]));
    assert_zip(&zip, &files, Some(&PW_OUT));
}

/// The ZIP's password is the one chosen for it: never HATCHZIP_PASSWORD or
/// the archive's, on the first run or a later one.
#[test]
fn the_zips_password_is_never_the_archives() {
    let files = sample_files();
    let env = ("HATCHZIP_PASSWORD", &*PW_IN);
    let ask = ("HATCHZIP_ASK_ANYWAY", "1");
    for (point, after) in [
        ("after-journal", "0"),
        ("convert-before-packing", "0"),
        ("pack-after-remove", "1"),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = aes_zip(tmp.path(), &files);
        let zip = tmp.path().join("new.zip");
        let args = [
            "convert",
            s(&archive),
            "-o",
            s(&zip),
            "--keep-free",
            "0",
            "--yes",
        ];
        let crashed = hatchzip_input(
            &[&args[..], &["--encrypt"]].concat(),
            &[
                env,
                ask,
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ],
            &format!("{PW_OUT}\n{PW_OUT}\n"),
        );
        assert!(aborted(&crashed), "{point}: {}", text(&crashed));

        // Nothing to ask on: the run stops before it changes anything, and
        // names the flag that works here.
        for extra in [&[][..], &["--password", &*PW_IN]] {
            let env = extra.is_empty().then_some(env);
            let run = hatchzip(&[&args[..], extra].concat(), env.as_slice());
            assert_not_converted(&run, &zip, point);
            assert_eq!(status(&run), Some(5), "{point}: {}", text(&run));
            assert!(
                text(&run).contains("--encrypt-password-file"),
                "{point}: {}",
                text(&run)
            );
            assert!(
                !text(&run).contains("--password-stdin"),
                "{point}: {}",
                text(&run)
            );
        }

        // With a terminal it is asked for.
        let run = hatchzip_input(&args, &[env, ask], &format!("{PW_OUT}\n{PW_OUT}\n"));
        assert_ok(&run);
        assert!(!archive.exists());
        assert_zip(&zip, &files, Some(&PW_OUT));
    }
}

#[test]
fn a_changed_source_or_extra_bytes_stop_the_first_encrypted_commit() {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([("game/photo".into(), b"original".to_vec())]);
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    let pw = password_file(tmp.path(), "pw", &PW_OUT);
    let other = password_file(tmp.path(), "other", &WRONG);
    let killed = convert(
        &archive,
        &["--encrypt-password-file", s(&pw)],
        &[("HATCHZIP_CRASH_AT", "pack-after-entry")],
    );
    assert!(aborted(&killed), "{}", text(&killed));
    let photo = work(&zip).join("game/photo");
    let partial = suffixed(&zip, ".hatchzip-packing");
    let bytes = fs::read(&partial).unwrap();
    let record = suffixed(&zip, ".hatchzip-pack");
    let saved = fs::read(&record).unwrap();
    let mut extra = bytes.clone();
    extra.push(1);
    for (contents, current) in [
        (b"replaced", bytes.as_slice()),
        (b"replaced", &[]),
        (b"original", &extra),
    ] {
        fs::write(&photo, contents).unwrap();
        fs::write(&partial, current).unwrap();
        for args in [&["--restore"][..], &["--encrypt-password-file", s(&other)]] {
            let run = convert(&archive, args, &[]);
            assert_not_converted(&run, &zip, "changed before first commit");
            assert_eq!(fs::read(&partial).unwrap(), current);
            assert_eq!(fs::read(&record).unwrap(), saved);
        }
    }
    // Damage confined to this uncommitted entry is recoverable from
    // the original source, even with a different ZIP password.
    let mut damaged = bytes;
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&partial, damaged).unwrap();
    assert_ok(&convert(
        &archive,
        &["--encrypt-password-file", s(&other)],
        &[],
    ));
    assert_zip(&zip, &files, Some(&WRONG));
}

/// Until the pack has committed an encrypted file, no password can be told
/// from a mistyped one, so it is asked for twice; one from a file is taken
/// and said to be the ZIP's now. After that only the first one goes on.
#[test]
fn a_typo_before_the_first_commit_does_not_encrypt_the_zip() {
    let files = sample_files();
    let ask = ("HATCHZIP_ASK_ANYWAY", "1");
    // The temp folder's random name, so no password is in the source.
    let another = |tmp: &TempDir| {
        let name = tmp.path().file_name().unwrap();
        name.to_string_lossy().into_owned()
    };
    let begin = |tmp: &TempDir, point: &str, after: &str| {
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let pw = password_file(tmp.path(), "pw", &PW_OUT);
        let crashed = convert(
            &archive,
            &["--encrypt-password-file", s(&pw)],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ],
        );
        assert!(aborted(&crashed), "{point}: {}", text(&crashed));
        (archive, tmp.path().join("game.zip"))
    };
    for point in ["pack-after-start", "pack-after-entry", "pack-after-verify"] {
        let tmp = TempDir::new().unwrap();
        let (archive, zip) = begin(&tmp, point, "0");
        let before = manifest(&work(&zip));
        let args = ["convert", s(&archive), "--keep-free", "0", "--yes"];
        for typed in [format!("{TYPO}\n"), format!("{TYPO}\n{PW_OUT}\n")] {
            let run = hatchzip_input(&args, &[ask], &typed);
            assert_not_converted(&run, &zip, point);
            assert!(!text(&run).contains("it began with"), "{}", text(&run));
            assert_eq!(manifest(&work(&zip)), before, "{point}: {typed:?}");
        }
        let run = hatchzip_input(&args, &[ask], &format!("{PW_OUT}\n{PW_OUT}\n"));
        assert_ok(&run);
        assert!(!archive.exists() && !work(&zip).exists());
        assert_zip(&zip, &files, Some(&PW_OUT));

        // Another password in the file is used, and the output says so.
        let tmp = TempDir::new().unwrap();
        let (archive, zip) = begin(&tmp, point, "0");
        let new = another(&tmp);
        let other = password_file(tmp.path(), "other", &new);
        let run = convert(&archive, &["--encrypt-password-file", s(&other)], &[]);
        assert_ok(&run);
        assert!(
            text(&run).contains("every file gets the password given now"),
            "{point}: {}",
            text(&run)
        );
        assert_zip(&zip, &files, Some(&new));

        // Nothing is encrypted, so --restore needs no password.
        let tmp = TempDir::new().unwrap();
        let (archive, zip) = begin(&tmp, point, "0");
        assert_ok(&convert(&archive, &["--restore"], &[]));
        assert_tree(&tmp.path().join("game"), &files);
        assert!(!journal(&zip).exists());
    }

    let tmp = TempDir::new().unwrap();
    let (archive, zip) = begin(&tmp, "pack-after-remove", "2");
    let before = manifest(&work(&zip));
    let other = password_file(tmp.path(), "other", &another(&tmp));
    let run = convert(&archive, &["--encrypt-password-file", s(&other)], &[]);
    assert_not_converted(&run, &zip, "another password");
    assert_eq!(status(&run), Some(5), "{}", text(&run));
    assert_eq!(manifest(&work(&zip)), before);
}

/// `--restore` of an encrypted pack takes the ZIP's password from a file,
/// and says so when it has none.
#[test]
fn restore_takes_the_zips_password_without_a_terminal() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    let pw = password_file(tmp.path(), "pw", &PW_OUT);
    let wrong = password_file(tmp.path(), "wrong", &WRONG);
    let crashed = convert(
        &archive,
        &["--encrypt-password-file", s(&pw)],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    for (extra, env) in [
        (&["--restore"][..], None),
        (&["--restore", "--password", &*PW_OUT], None),
        (&["--restore"], Some(("HATCHZIP_PASSWORD", &*PW_OUT))),
    ] {
        let run = convert(&archive, extra, env.as_slice());
        assert_eq!(status(&run), Some(5), "{extra:?}: {}", text(&run));
        assert!(
            text(&run).contains("--encrypt-password-file"),
            "{}",
            text(&run)
        );
        assert!(!text(&run).contains("Pass --password"), "{}", text(&run));
    }
    let run = convert(
        &archive,
        &["--restore", "--encrypt-password-file", s(&wrong)],
        &[],
    );
    assert_eq!(status(&run), Some(5), "{}", text(&run));
    let run = convert(
        &archive,
        &["--restore", "--encrypt-password-file", s(&pw)],
        &[],
    );
    assert_ok(&run);
    assert_tree(&tmp.path().join("game"), &files);
    assert!(!zip.exists() && !journal(&zip).exists());
}

/// Gives the folder id in a journal another device number, as a drive
/// mounted again has.
fn renumber_device(path: &Path) {
    edit_folder_id(path, |id| {
        id["volume"] = (id["volume"].as_u64().unwrap() ^ 0x55).into();
    });
}

/// Journals written before the folder's id held a time are followed by its
/// numbers alone, in both halves.
#[test]
fn journals_without_the_folders_time_still_resume() {
    let files = sample_files();
    let strip = |path: &Path| {
        edit_folder_id(path, |id| {
            let made = id.as_object_mut().unwrap().remove("made");
            assert_eq!(made.is_some(), cfg!(target_os = "linux"), "{made:?}");
        });
    };
    for (point, after) in [("after-journal", "0"), ("pack-after-remove", "2")] {
        let tmp = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        crash_at(&archive, point, after);
        strip(&journal(&zip));
        let pack = suffixed(&zip, ".hatchzip-pack");
        assert_eq!(pack.exists(), point == "pack-after-remove");
        if pack.exists() {
            strip(&pack);
        }
        assert_ok(&convert(&archive, &[], &[]));
        assert_converted(&archive, &zip, &files);
    }
}

/// A drive mounted again can have another device number, which says nothing
/// about the folder: both halves go on, and restore works.
#[test]
fn another_device_number_stops_neither_a_resume_nor_a_restore() {
    let files = sample_files();
    for (point, after) in [
        ("after-journal", "0"),
        ("convert-after-packing", "0"),
        ("pack-after-remove", "2"),
    ] {
        for restore in [false, true] {
            let tmp = TempDir::new().unwrap();
            let archive = tar_of(tmp.path(), "game.tar", &files);
            let zip = tmp.path().join("game.zip");
            crash_at(&archive, point, after);
            renumber_device(&journal(&zip));
            let pack = suffixed(&zip, ".hatchzip-pack");
            if pack.exists() {
                renumber_device(&pack);
            }
            if restore {
                let run = convert(&archive, &["--restore"], &[]);
                assert!(run.status.success(), "{point}: {}", text(&run));
                assert_all_back(&archive, &tmp.path().join("game"), &files);
            } else {
                let run = convert(&archive, &[], &[]);
                assert!(run.status.success(), "{point}: {}", text(&run));
                assert_converted(&archive, &zip, &files);
            }
        }
    }
}

/// The same on a real disk image that comes back under another number.
#[cfg(target_os = "macos")]
#[test]
fn a_drive_mounted_again_goes_on() {
    use std::os::unix::fs::MetadataExt;
    fn hdiutil(args: &[&str]) {
        for attempt in 1..=4 {
            let out = std::process::Command::new("hdiutil")
                .args(args)
                .output()
                .unwrap();
            if out.status.success() {
                return;
            }
            assert!(attempt < 4, "hdiutil {args:?}: {}", text(&out));
            std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
        }
    }
    struct Mounted(PathBuf);
    impl Drop for Mounted {
        fn drop(&mut self) {
            let _ = std::process::Command::new("hdiutil")
                .args(["detach", "-force", s(&self.0)])
                .output();
        }
    }
    fn attach(image: &Path, mount: &Path) -> Mounted {
        hdiutil(&["attach", "-nobrowse", "-mountpoint", s(mount), s(image)]);
        Mounted(mount.to_path_buf())
    }
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let image = |name: &str| {
        let image = tmp.path().join(format!("{name}.sparseimage"));
        hdiutil(&[
            "create",
            "-size",
            "64m",
            "-type",
            "SPARSE",
            "-fs",
            "APFS",
            "-volname",
            name,
            s(&image),
        ]);
        let mount = tmp.path().join(name);
        fs::create_dir(&mount).unwrap();
        (image, mount)
    };
    let (disk, mnt) = image("hzconv");
    let (other, other_mnt) = image("hzother");
    let mounted = attach(&disk, &mnt);
    let archive = tar_of(&mnt, "game.tar", &files);
    let zip = mnt.join("game.zip");
    crash_at(&archive, "after-journal", "0");
    let before = fs::metadata(&mnt).unwrap().dev();
    drop(mounted);
    // Another drive takes the number this one had.
    let in_the_way = attach(&other, &other_mnt);
    let mounted = attach(&disk, &mnt);
    let between = fs::metadata(&mnt).unwrap().dev();
    assert_ne!(before, between, "same number");
    // Now inside the pack.
    crash_at(&archive, "pack-after-remove", "2");
    drop(mounted);
    drop(in_the_way);
    let _mounted = attach(&disk, &mnt);
    assert_ne!(between, fs::metadata(&mnt).unwrap().dev(), "same number");
    assert_ok(&convert(&archive, &[], &[]));
    assert_converted(&archive, &zip, &files);
}

/// A run that waited at its question while another began the same
/// conversion leaves that one's record, journal and folder alone.
#[test]
fn a_second_run_leaves_the_firsts_conversion_alone() {
    use std::io::BufReader;
    use std::process::{Command, Stdio};
    let files = sample_files();
    for restore in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        let mut waiting = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
            .args(["convert", s(&archive), "--keep-free", "0"])
            .env("HATCHZIP_STATE_DIR", state_dir())
            .env("HATCHZIP_ASK_ANYWAY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(waiting.stdout.take().unwrap());
        let mut said = Vec::new();
        while !said.ends_with(b"[y/N]") {
            let mut byte = [0];
            out.read_exact(&mut byte).unwrap();
            said.push(byte[0]);
        }
        crash_at(&archive, "convert-before-packing", "0");
        waiting.stdin.take().unwrap().write_all(b"y\n").unwrap();
        let waited = waiting.wait_with_output().unwrap();
        assert!(!waited.status.success(), "{}", text(&waited));

        if restore {
            assert_ok(&convert(&archive, &["--restore"], &[]));
            assert_tree(&tmp.path().join("game"), &files);
        } else {
            assert_ok(&convert(&archive, &[], &[]));
            assert_converted(&archive, &zip, &files);
        }
    }
}

/// Another archive put in the place of the one that was planned, before
/// the extraction has a journal of its own, is not extracted.
#[test]
fn an_archive_changed_before_its_extraction_began_is_refused() {
    let files = sample_files();
    let hard_link = || {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(6);
        h.set_mode(0o644);
        b.append_data(&mut h, "game/a.txt", &b"hello\n"[..])
            .unwrap();
        let mut l = tar::Header::new_gnu();
        l.set_entry_type(tar::EntryType::Link);
        l.set_size(0);
        b.append_link(&mut l, "game/b.txt", "game/a.txt").unwrap();
        b.into_inner().unwrap()
    };
    let locked = |dir: &Path| fs::read(aes_zip(dir, &files)).unwrap();
    for case in ["hard link", "encrypted"] {
        let tmp = TempDir::new().unwrap();
        let archive = zip_of(tmp.path(), "game.old.zip", &files);
        let zip = tmp.path().join("new.zip");
        let to = ["-o", s(&zip), "--password", &*PW_IN];
        let crashed = convert(
            &archive,
            &to,
            &[("HATCHZIP_CRASH_AT", "convert-after-journal")],
        );
        assert!(aborted(&crashed), "{}", text(&crashed));
        let original = fs::read(&archive).unwrap();
        let other = match case {
            "encrypted" => locked(tmp.path()),
            _ => hard_link(),
        };
        fs::write(&archive, &other).unwrap();
        let run = convert(&archive, &to, &[]);
        assert_not_converted(&run, &zip, case);
        assert!(fs::read(&archive).unwrap() == other, "{case}: cut");
        assert!(!zip.exists(), "{case}");

        // With the planned one back, it goes on.
        fs::write(&archive, &original).unwrap();
        assert_ok(&convert(&archive, &to, &[]));
        assert_zip(&zip, &files, None);
    }
}

/// The names come out as the first run was told to read them.
#[test]
fn a_resume_keeps_the_encoding_of_the_names() {
    // One stored file named `テスト.txt` in Shift-JIS, without the flag that
    // says UTF-8.
    let name = encoding_rs::SHIFT_JIS.encode("テスト.txt").0.into_owned();
    let archive_bytes = {
        let data = b"hello\n";
        let mut fixed = Vec::new();
        for n in [20u16, 0, 0, 0, 0x21] {
            fixed.extend_from_slice(&n.to_le_bytes());
        }
        fixed.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(name.len() as u16).to_le_bytes());
        fixed.extend_from_slice(&0u16.to_le_bytes());
        let mut z = b"PK\x03\x04".to_vec();
        z.extend_from_slice(&fixed);
        z.extend_from_slice(&name);
        z.extend_from_slice(data);
        let start = z.len() as u32;
        z.extend_from_slice(b"PK\x01\x02");
        z.extend_from_slice(&20u16.to_le_bytes());
        z.extend_from_slice(&fixed);
        z.extend_from_slice(&[0; 6]);
        z.extend_from_slice(&0x20u32.to_le_bytes());
        z.extend_from_slice(&0u32.to_le_bytes());
        z.extend_from_slice(&name);
        let len = z.len() as u32 - start;
        z.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&start.to_le_bytes());
        z.extend_from_slice(&[0; 2]);
        z
    };
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("game.old.zip");
    fs::write(&archive, archive_bytes).unwrap();
    let zip = tmp.path().join("new.zip");
    let to = ["-o", s(&zip)];
    let crashed = convert(
        &archive,
        &[&to[..], &["--name-encoding", "cp932"]].concat(),
        &[("HATCHZIP_CRASH_AT", "convert-after-journal")],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    let other = convert(
        &archive,
        &[&to[..], &["--name-encoding", "cp866"]].concat(),
        &[],
    );
    assert_not_converted(&other, &zip, "another encoding");
    assert_ok(&convert(&archive, &to, &[]));
    let got = zip_contents(&zip, None);
    assert_eq!(got.keys().collect::<Vec<_>>(), ["テスト.txt"]);
}

/// A copy of the archive put back once every file is out is not needed: the
/// conversion goes on without it, and neither run touches it.
#[test]
fn an_archive_put_back_after_its_extraction_is_left_alone() {
    let files = sample_files();
    for restore in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        let copy = fs::read(&archive).unwrap();
        crash_at(&archive, "convert-before-packing", "0");
        fs::write(&archive, &copy).unwrap();
        let run = convert(&archive, if restore { &["--restore"] } else { &[] }, &[]);
        assert_ok(&run);
        assert!(fs::read(&archive).unwrap() == copy, "the copy was cut");
        assert!(!text(&run).contains("not extracted yet"), "{}", text(&run));
        assert!(!text(&run).contains("--replace"), "{}", text(&run));
        if restore {
            assert_tree(&tmp.path().join("game"), &files);
        } else {
            assert_zip(&zip, &files, None);
        }
        assert!(!journal(&zip).exists() && !work(&zip).exists());
    }
}

/// Stops a conversion once the pack has removed the work folder itself.
fn crash_with_the_work_folder_gone(archive: &Path, zip: &Path) {
    crash_at(archive, "pack-after-rmdir", "0");
    for _ in 0..50 {
        if !work(zip).exists() {
            return;
        }
        let next = convert(archive, &[], &[("HATCHZIP_CRASH_AT", "pack-after-rmdir")]);
        assert!(aborted(&next), "{}", text(&next));
    }
    panic!("the work folder never went");
}

/// `pack --restore`, which pack's own messages name, makes the work folder
/// again when the pack had removed it. It is still this conversion's.
#[test]
fn a_work_folder_pack_restore_made_again_is_still_ours() {
    let files = sample_files();
    for then in [&[][..], &["--restore"]] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        crash_with_the_work_folder_gone(&archive, &zip);
        let back = hatchzip(&["pack", "--restore", s(&zip), "--keep-free", "0"], &[]);
        assert_ok(&back);
        assert_tree(&work(&zip), &files);
        let run = convert(&archive, then, &[]);
        assert!(run.status.success(), "{then:?}: {}", text(&run));
        if then.is_empty() {
            assert_converted(&archive, &zip, &files);
        } else {
            assert_tree(&tmp.path().join("game"), &files);
            assert!(!journal(&zip).exists());
        }
    }

    // The same between the two steps of `convert --restore`. Without the
    // flag, the command says that only the restore goes on.
    for point in [
        "pack-restore-marked",
        "pack-restore-begun",
        "pack-restore-extracted",
        "pack-restore-forgotten",
        "convert-after-give-back",
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        crash_with_the_work_folder_gone(&archive, &zip);
        let killed = convert(&archive, &["--restore"], &[("HATCHZIP_CRASH_AT", point)]);
        assert!(aborted(&killed), "{point}: {}", text(&killed));
        // With its files back in the work folder, a conversion can go on.
        if point != "pack-restore-forgotten" {
            let run = convert(&archive, &[], &[]);
            assert_not_converted(&run, &zip, point);
            assert!(
                text(&run).contains("with --restore again"),
                "{point}: {}",
                text(&run)
            );
        }
        let run = convert(&archive, &["--restore"], &[]);
        assert!(run.status.success(), "{point}: {}", text(&run));
        assert_tree(&tmp.path().join("game"), &files);
    }
}

/// A folder of the person's at the work folder's name when `pack --restore`
/// puts the files back is not taken for the conversion's, so nothing in it
/// is ever packed or removed.
#[test]
fn pack_restore_into_someones_folder_does_not_make_it_ours() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    crash_with_the_work_folder_gone(&archive, &zip);
    fs::create_dir(work(&zip)).unwrap();
    fs::write(work(&zip).join("letter.txt"), b"mine").unwrap();
    assert_ok(&hatchzip(
        &["pack", "--restore", s(&zip), "--keep-free", "0"],
        &[],
    ));
    let run = convert(&archive, &[], &[]);
    assert_not_converted(&run, &zip, "someone's folder");
    assert_eq!(fs::read(work(&zip).join("letter.txt")).unwrap(), b"mine");
    assert_holds(&work(&zip), &files);
    assert!(!zip.exists());

    // Moved out of the way, it no longer keeps the conversion from ending.
    fs::rename(work(&zip), tmp.path().join("theirs")).unwrap();
    assert_ok(&convert(&archive, &["--restore"], &[]));
    assert!(!journal(&zip).exists());
}

/// Linux can give that folder the file number the work folder had. The
/// journal is given the new folder's number here, so this does not depend on
/// which one the file system picks.
#[cfg(target_os = "linux")]
#[test]
fn someones_folder_with_the_old_file_number_is_not_ours() {
    use std::os::unix::fs::MetadataExt;
    let files = sample_files();
    let tmp = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    crash_with_the_work_folder_gone(&archive, &zip);
    fs::create_dir(work(&zip)).unwrap();
    fs::write(work(&zip).join("letter.txt"), b"mine").unwrap();
    let number = fs::metadata(work(&zip)).unwrap().ino();
    edit_folder_id(&journal(&zip), |id| id["file"] = number.into());

    assert_ok(&hatchzip(
        &["pack", "--restore", s(&zip), "--keep-free", "0"],
        &[],
    ));
    let run = convert(&archive, &[], &[]);
    assert_not_converted(&run, &zip, "someone's folder");
    assert_eq!(fs::read(work(&zip).join("letter.txt")).unwrap(), b"mine");
    assert_holds(&work(&zip), &files);
    assert!(!zip.exists());
}

/// `sample_files` in a ZIP with one byte of one stored entry flipped.
fn damaged_archive(dir: &Path, files: &Files, name: &str) -> PathBuf {
    let path = zip_of_stored(dir, "game.old.zip", files);
    let mut bytes = fs::read(&path).unwrap();
    let (start, len) = {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(&bytes[..])).unwrap();
        let e = z.by_name(name).unwrap();
        (
            e.data_start().unwrap() as usize,
            e.compressed_size() as usize,
        )
    };
    bytes[start + len / 2] ^= 0x55;
    fs::write(&path, bytes).unwrap();
    path
}

/// A damaged entry stops the conversion with advice that works from there,
/// and nothing convert has no option for.
#[test]
fn a_damaged_entry_has_a_way_on() {
    let files = sample_files();
    let bad = "game/data/small.pak";
    let rest: Files = files
        .iter()
        .filter(|(n, _)| *n != bad)
        .map(|(n, d)| (n.clone(), d.clone()))
        .collect();
    // The build folder, not /tmp: see `exit_codes.rs`.
    let make = || TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let skip = |archive: &Path, out: &Path| {
        let args = [
            "extract",
            s(archive),
            "-o",
            s(out),
            "--keep-free",
            "0",
            "--yes",
            "--skip-damaged",
        ];
        let run = hatchzip(&args, &[]);
        assert_eq!(status(&run), Some(6), "{}", text(&run));
        assert!(!archive.exists());
    };

    // What the message says: restore, then extract past the damage.
    let tmp = make();
    let archive = damaged_archive(tmp.path(), &files, bad);
    let zip = tmp.path().join("new.zip");
    let to = ["-o", s(&zip)];
    let run = convert(&archive, &to, &[]);
    assert_not_converted(&run, &zip, "damage");
    let said = text(&run);
    assert!(
        !said.contains("run the command again with --skip-damaged"),
        "{said}"
    );
    assert!(
        said.contains("hatchzip convert") && said.contains("--restore"),
        "{said}"
    );
    assert!(
        said.contains("hatchzip extract") && said.contains("--skip-damaged"),
        "{said}"
    );
    assert_ok(&convert(&archive, &[&to[..], &["--restore"]].concat(), &[]));
    let folder = tmp.path().join("game.old");
    skip(&archive, &folder);
    assert_holds(&folder, &rest);
    assert!(folder.join(format!("{bad}.damaged")).exists());

    // Someone who finished the extraction themselves is not stuck either.
    let tmp = make();
    let archive = damaged_archive(tmp.path(), &files, bad);
    let zip = tmp.path().join("new.zip");
    let to = ["-o", s(&zip)];
    assert_not_converted(&convert(&archive, &to, &[]), &zip, "damage");
    skip(&archive, &work(&zip));
    let run = convert(&archive, &to, &[]);
    assert_not_converted(&run, &zip, "past damage");
    assert!(text(&run).contains("--restore"), "{}", text(&run));
    let run = convert(&archive, &[&to[..], &["--restore"]].concat(), &[]);
    assert_ok(&run);
    // Printed as a path of this system.
    let named = bad.replace('/', std::path::MAIN_SEPARATOR_STR);
    assert!(
        text(&run).contains(&named),
        "the missing entry is named: {}",
        text(&run)
    );
    let folder = tmp.path().join("game.old");
    assert_holds(&folder, &rest);
    assert!(folder.join(format!("{bad}.damaged")).exists());
    assert!(!journal(&zip).exists());

    // Nor someone who only began to, and went on with convert. One entry a
    // commit, so the damaged one is the first the second run commits.
    let tmp = make();
    let archive = damaged_archive(tmp.path(), &files, bad);
    let zip = tmp.path().join("new.zip");
    let to = ["-o", s(&zip)];
    let one = ("HATCHZIP_BATCH_ENTRIES", "1");
    assert_not_converted(&convert(&archive, &to, &[one]), &zip, "damage");
    let begun = hatchzip(
        &[
            "extract",
            s(&archive),
            "-o",
            s(&work(&zip)),
            "--keep-free",
            "0",
            "--yes",
            "--skip-damaged",
        ],
        &[one, ("HATCHZIP_CRASH_AT", "after-journal")],
    );
    assert!(aborted(&begun), "{}", text(&begun));
    assert!(work(&zip).join(format!("{bad}.damaged")).exists());
    let run = convert(&archive, &to, &[]);
    assert_not_converted(&run, &zip, "past damage partway");
    assert!(!archive.exists(), "the extraction did not complete");
    let run = convert(&archive, &[&to[..], &["--restore"]].concat(), &[]);
    assert_ok(&run);
    assert!(
        text(&run).contains("Not among them") && text(&run).contains(&named),
        "the missing entry is named: {}",
        text(&run)
    );
    assert_holds(&tmp.path().join("game.old"), &rest);
}

/// After `--restore` the files carry the archive's download mark, as the
/// ones `extract` writes do, whichever half was stopped.
#[cfg(windows)]
#[test]
fn restore_gives_the_files_the_download_mark() {
    const MARK: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.com/game.7z\r\n";
    let stream = |p: &Path| suffixed(p, ":Zone.Identifier");
    let files = sample_files();
    for (point, after) in [("convert-before-packing", "0"), ("pack-after-remove", "2")] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        fs::write(stream(&archive), MARK).unwrap();
        crash_at(&archive, point, after);
        let zip = tmp.path().join("game.zip");
        let time = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        let kept = "game/data/big.pak";
        let before = fs::metadata(work(&zip).join(kept))
            .is_ok()
            .then(|| time(&work(&zip).join(kept)));
        assert_ok(&convert(&archive, &["--restore"], &[]));
        let folder = tmp.path().join("game");
        assert_tree(&folder, &files);
        for name in files.keys() {
            let mark = fs::read(stream(&folder.join(name)));
            assert_eq!(mark.unwrap_or_default(), MARK, "{point}: {name}");
        }
        if let Some(before) = before {
            assert_eq!(time(&folder.join(kept)), before, "{point}: the time moved");
        }
    }
}

/// Refusals that can only come once the archive is read leave no journal
/// and no folder behind, so the command works once the cause is gone.
#[test]
fn a_refusal_before_anything_is_extracted_leaves_nothing() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    let sum = tmp.path().join("game.tar.sha256");
    fs::write(&sum, format!("{}  game.tar\n", "0".repeat(64))).unwrap();
    let before = snapshot(&archive);
    let run = convert(&archive, &[], &[]);
    assert!(!run.status.success(), "{}", text(&run));
    assert_untouched(&before, &zip);
    // What the message offers is an option convert has.
    assert!(text(&run).contains("--no-checksum-file"), "{}", text(&run));
    assert_ok(&convert(&archive, &["--no-checksum-file"], &[]));
    assert_converted(&archive, &zip, &files);
}

#[cfg(unix)]
#[test]
fn an_archive_named_through_a_link_is_refused_up_front() {
    let tmp = TempDir::new().unwrap();
    let real = tar_of(tmp.path(), "real.tar", &sample_files());
    let link = tmp.path().join("game.tar");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let before = snapshot(&real);
    for extra in [&["--check"][..], &[]] {
        let run = convert(&link, extra, &[]);
        assert!(!run.status.success(), "{extra:?}: {}", text(&run));
        assert!(text(&run).contains("is a link"), "{}", text(&run));
        assert_untouched(&before, &tmp.path().join("game.zip"));
    }
}

/// Killed while the conversion was only being set up: it goes on, and a
/// restore leaves the archive and nothing else.
#[test]
fn a_kill_while_it_is_set_up_goes_on() {
    let files = sample_files();
    for point in [
        "convert-journal-made",
        "convert-folder-made",
        "convert-after-journal",
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = tar_of(tmp.path(), "game.tar", &files);
        let zip = tmp.path().join("game.zip");
        let before = snapshot(&archive);
        crash_at(&archive, point, "0");
        assert_unchanged(&before);
        assert_ok(&convert(&archive, &["--restore"], &[]));
        assert_untouched(&before, &zip);
        assert!(!tmp.path().join("game").exists(), "{point}");

        crash_at(&archive, point, "0");
        assert_ok(&convert(&archive, &[], &[]));
        assert_converted(&archive, &zip, &files);
    }
}

#[cfg(unix)]
#[test]
fn first_conversion_link_cannot_confirm_a_password() {
    let tmp = TempDir::new().unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    link.set_mode(0o777);
    tar.append_link(&mut link, "a", "b").unwrap();
    for name in ["b", "c"] {
        let mut h = tar::Header::new_gnu();
        h.set_size(5);
        h.set_mode(0o600);
        tar.append_data(&mut h, name, &b"photo"[..]).unwrap();
    }
    let archive = tmp.path().join("game.tar");
    fs::write(&archive, tar.into_inner().unwrap()).unwrap();
    let zip = tmp.path().join("game.zip");
    let pw = password_file(tmp.path(), "pw", &PW_OUT);
    let killed = convert(
        &archive,
        &["--encrypt-password-file", s(&pw)],
        &[
            ("HATCHZIP_CRASH_AT", "pack-after-verify"),
            ("HATCHZIP_BATCH_ENTRIES", "1"),
        ],
    );
    assert!(aborted(&killed), "{}", text(&killed));
    let before = manifest(&work(&zip));
    let args = ["convert", s(&archive), "--keep-free", "0", "--yes"];
    let ask = [("HATCHZIP_ASK_ANYWAY", "1")];
    let typo = hatchzip_input(&args, &ask, &format!("{TYPO}\n"));
    assert_not_converted(&typo, &zip, "single password");
    assert_eq!(manifest(&work(&zip)), before);
    assert_ok(&hatchzip_input(
        &args,
        &ask,
        &format!("{PW_OUT}\n{PW_OUT}\n"),
    ));
    let files = zip_contents(&zip, Some(&PW_OUT));
    for name in ["b", "c"] {
        assert_eq!(files[name].as_deref(), Some(&b"photo"[..]));
    }
}

fn first_conversion_crash(point: &str) -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([("game/photo".into(), b"original".to_vec())]);
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let zip = tmp.path().join("game.zip");
    let pw = password_file(tmp.path(), "pw", &PW_OUT);
    let killed = convert(
        &archive,
        &["--encrypt-password-file", s(&pw)],
        &[("HATCHZIP_CRASH_AT", point)],
    );
    assert!(aborted(&killed), "{}", text(&killed));
    (tmp, archive, zip, pw)
}

fn local_pack_record(zip: &Path) -> (PathBuf, serde_json::Value) {
    let archive = zip
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap()
        .join("game.zip");
    fs::read_dir(state_dir().join("packs"))
        .unwrap()
        .flatten()
        .find_map(|e| {
            let v: serde_json::Value = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
            (v["archive"].as_str() == archive.to_str()).then(|| (e.path(), v))
        })
        .unwrap()
}

#[cfg(unix)]
#[test]
fn first_conversion_digest_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_tmp, _, zip, _) = first_conversion_crash("pack-after-entry");
    let (path, v) = local_pack_record(&zip);
    assert!(v["first"]["source"].is_array());
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn first_conversion_digest_is_gone_before_removal() {
    let (_tmp, _, zip, _) = first_conversion_crash("pack-after-remove");
    assert!(!work(&zip).join("game/photo").exists());
    assert!(local_pack_record(&zip).1.get("first").is_none());
}

#[test]
fn first_conversion_torn_entry_can_be_recovered() {
    recover_first_entry(|_, path| {
        let mut data = fs::read(path).unwrap();
        data.pop().unwrap();
        fs::write(path, data).unwrap();
    });
}

#[test]
fn first_conversion_missing_work_file_can_be_recreated() {
    recover_first_entry(|_, path| {
        fs::rename(path, path.with_extension("saved")).unwrap();
    });
}

#[test]
fn first_conversion_empty_work_file_with_legacy_digest_can_be_recovered() {
    recover_first_entry(|zip, path| {
        let (record, mut value) = local_pack_record(zip);
        let first = value["first"].as_object_mut().unwrap();
        first.remove("work").unwrap();
        // Any digest of a nonempty entry differs from that of an empty file.
        first.insert("stored".into(), serde_json::to_value([1u8; 32]).unwrap());
        fs::write(record, serde_json::to_vec(&value).unwrap()).unwrap();
        fs::write(path, []).unwrap();
    });
}

fn recover_first_entry(damage: impl Fn(&Path, &Path)) {
    for restore in [false, true] {
        let (tmp, archive, zip, pw) = first_conversion_crash("pack-after-entry");
        damage(&zip, &suffixed(&zip, ".hatchzip-packing"));
        let mut args = vec!["--encrypt-password-file", s(&pw)];
        if restore {
            args.push("--restore");
        }
        assert_ok(&convert(&archive, &args, &[]));
        if restore {
            assert_eq!(
                fs::read(tmp.path().join("game/game/photo")).unwrap(),
                b"original"
            );
        } else {
            assert_eq!(
                zip_contents(&zip, Some(&PW_OUT))["game/photo"].as_deref(),
                Some(&b"original"[..])
            );
        }
    }
}
