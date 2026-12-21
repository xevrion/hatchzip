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
        "entries": [],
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

const PW_IN: &str = "archive pass";
const PW_OUT: &str = "zip pass";

fn aes_zip(dir: &Path, files: &Files) -> PathBuf {
    use zip::write::{SimpleFileOptions, ZipWriter};
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (name, data) in files {
        w.start_file(
            name,
            SimpleFileOptions::default().with_aes_encryption(zip::AesMode::Aes256, PW_IN),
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
    let run = convert(&archive, &["-o", s(&zip), "--password", PW_IN], &[]);
    assert!(!run.status.success());
    assert!(text(&run).contains("--no-encrypt"), "{}", text(&run));
    assert_unchanged(&before);
    assert!(!zip.exists() && !work(&zip).exists() && !journal(&zip).exists());

    let run = convert(
        &archive,
        &["-o", s(&zip), "--password", PW_IN, "--no-encrypt"],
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
            ("HATCHZIP_PASSWORD", PW_IN),
            ("HATCHZIP_CRASH_AT", "pack-after-journal"),
        ],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    let run = convert(
        &archive,
        &["-o", s(&zip), "--encrypt-password-file", s(&pw_file)],
        &[("HATCHZIP_PASSWORD", PW_IN)],
    );
    assert_ok(&run);
    assert!(!archive.exists());
    assert_zip(&zip, &files, Some(PW_OUT));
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
