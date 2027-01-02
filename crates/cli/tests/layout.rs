//! Archives whose entries can't all be created where they say: two entries
//! with one name, a link where other entries need a folder, a link other
//! entries would be written through. Each must be refused before anything is
//! touched, since links are only made once the archive is gone.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use common::*;
use hatchzip_core::session;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

fn stored() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

fn write(dir: &Path, name: &str, bytes: Vec<u8>) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

enum Tar<'a> {
    File(&'a str, &'a [u8]),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
    HardLink(&'a str, &'a str),
}

fn tar_bytes(entries: &[Tar]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        match *e {
            Tar::File(name, data) => {
                h.set_size(data.len() as u64);
                b.append_data(&mut h, name, data).unwrap();
            }
            Tar::Dir(name) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o755);
                h.set_size(0);
                b.append_data(&mut h, name, &[][..]).unwrap();
            }
            Tar::Symlink(name, target) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                b.append_link(&mut h, name, target).unwrap();
            }
            Tar::HardLink(name, target) => {
                h.set_entry_type(tar::EntryType::Link);
                h.set_size(0);
                b.append_link(&mut h, name, target).unwrap();
            }
        }
    }
    b.into_inner().unwrap()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

/// `check` and `extract` both refuse, with and without `--keep-archive`,
/// saying `why`, and leave the archive exactly as it was, with no output
/// and no side files.
fn assert_refused(archive: &Path, why: &str) {
    let before = fs::read(archive).unwrap();
    let out = archive.with_file_name("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let check = hatchzip(&["check", a], &[]);
    let run = extract(archive, &out, &[]);
    let keep_check = hatchzip(&["check", a, "--keep-archive"], &[]);
    let keep_run = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    );
    for (what, o) in [
        ("check", &check),
        ("extract", &run),
        ("check --keep-archive", &keep_check),
        ("extract --keep-archive", &keep_run),
    ] {
        // Windows prints paths with backslashes.
        let stderr = String::from_utf8_lossy(&o.stderr).replace('\\', "/");
        assert!(!o.status.success(), "{what} should refuse");
        assert!(stderr.contains(why), "{what}: {stderr}");
        assert!(
            stderr.contains("refused") || stderr.contains("was not modified"),
            "{what}: {stderr}"
        );
    }
    assert_eq!(fs::read(archive).unwrap(), before, "the archive changed");
    for p in side_files(archive) {
        assert!(!p.exists(), "{} was created", p.display());
    }
    assert!(!out.exists(), "output was written");
}

/// `-o` reads the archive before the extraction, to compare export sets. A
/// folder or a link must still get the extraction's own message.
#[test]
fn a_folder_or_a_link_given_with_an_output_says_what_to_do() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let out = dir.join("out");
    let refused = |given: &Path| {
        let o = hatchzip(
            &[
                "extract",
                given.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
                "--keep-archive",
            ],
            &[],
        );
        assert!(!o.status.success());
        assert!(!out.exists(), "output was written");
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    let folder = dir.join("photos");
    fs::create_dir(&folder).unwrap();
    let why = refused(&folder);
    assert!(why.contains("is a folder, not an archive"), "{why}");
    #[cfg(unix)]
    {
        let link = dir.join("link.zip");
        std::os::unix::fs::symlink(zip_of(dir, "a.zip", &sample_files()), &link).unwrap();
        let why = refused(&link);
        assert!(why.contains("is a link"), "{why}");
    }
}

/// The reporter's symlink.zip: a file below `d`, and a link at `d`.
#[test]
fn zip_link_where_a_file_needs_a_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file("d/inner.txt", stored()).unwrap();
    z.write_all(b"inner\n").unwrap();
    z.add_symlink("d", "elsewhere", stored()).unwrap();
    let archive = write(tmp.path(), "symlink.zip", z.finish().unwrap().into_inner());
    assert_refused(
        &archive,
        "'d' is a symbolic link, but 'd/inner.txt' requires a folder",
    );
}

/// The reporter's dircollide.zip: the folder has an entry of its own.
#[test]
fn zip_link_at_a_folder_entry_is_refused() {
    let tmp = TempDir::new().unwrap();
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.add_directory("d/", stored()).unwrap();
    z.start_file("d/inner.txt", stored()).unwrap();
    z.write_all(b"inner\n").unwrap();
    z.add_symlink("d", "elsewhere", stored()).unwrap();
    let archive = write(
        tmp.path(),
        "dircollide.zip",
        z.finish().unwrap().into_inner(),
    );
    assert_refused(&archive, "'d' is both a symbolic link and a folder");
}

/// Extracts `archive` where its folder keeps names apart that differ only in
/// case. Anywhere else, such as the macOS and Windows runners, `check` and
/// `extract` refuse it untouched. Both are what the archive should get on
/// that filesystem.
fn assert_extracts_where_case_is_kept(archive: &Path, extracted: impl Fn(&Path)) {
    if session::case_sensitive(archive.parent().unwrap()) {
        let out = archive.with_file_name("out");
        assert_ok(&extract(archive, &out, &[]));
        extracted(&out);
        assert_consumed(archive);
    } else {
        assert_refused(archive, "differ only in case");
    }
}

fn case_files() -> Files {
    let mut files = Files::new();
    // Over two xz blocks, so a `.tar.xz` killed at its resume points still
    // has the other name to do.
    files.insert("game/Makefile".into(), noise(12_000, 1));
    files.insert("game/makefile".into(), b"lower\n".to_vec());
    files.insert("game/other.txt".into(), b"other\n".to_vec());
    files
}

type Build = fn(&Path, &Files) -> PathBuf;

fn case_builders() -> Vec<(&'static str, Build)> {
    vec![
        ("zip", |d, f| zip_of(d, "case.zip", f)),
        ("7z", |d, f| sevenz_of(d, "case.7z", f, false)),
        ("solid 7z", |d, f| sevenz_of(d, "case.7z", f, true)),
        ("tar", |d, f| tar_of(d, "case.tar", f)),
        ("tar.gz", |d, f| targz_of(d, "case.tar.gz", f)),
        ("tar.xz", |d, f| tarxz_of(d, "case.tar.xz", f)),
    ]
}

/// What kills a run after its second commit. A `.tar.xz` commits at resume
/// points, which come at the ends of its blocks once they are due this often.
fn crash_env(archive: &Path) -> [(&'static str, &'static str); 3] {
    let (often, at) = if archive.to_string_lossy().ends_with(".tar.xz") {
        (("HATCHZIP_STREAM_STEP", "1024"), "stream-after-journal")
    } else {
        (("HATCHZIP_BATCH_ENTRIES", "1"), "after-journal")
    };
    [
        often,
        ("HATCHZIP_CRASH_AT", at),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ]
}

/// Two files in every format, as a Linux source tree has them.
#[test]
fn names_differing_only_in_case_depend_on_the_destination() {
    for (name, build) in case_builders() {
        let files = case_files();
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        eprintln!("{name}");
        assert_extracts_where_case_is_kept(&archive, |out| assert_tree(out, &files));
    }
}

/// Nothing is written, so there is no destination to ask about.
#[test]
fn listing_and_testing_names_differing_only_in_case_always_work() {
    for (name, build) in case_builders() {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &case_files());
        let a = archive.to_str().unwrap();
        for command in ["list", "test"] {
            let run = hatchzip(&[command, a], &[]);
            assert!(run.status.success(), "{name}: {command}: {run:?}");
        }
    }
}

/// A kept archive would race for one file just the same, so it gets the
/// same answer, and a run killed halfway decides the same way on resuming.
#[test]
fn keeping_and_resuming_names_differing_only_in_case() {
    let files = case_files();
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    for (name, build) in case_builders() {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let kept = tmp.path().join("kept");
        let (a, k) = (archive.to_str().unwrap(), kept.to_str().unwrap());
        let before = snapshot(&archive);
        let run = hatchzip(
            &["extract", a, "-o", k, "--keep-free", "0", "--keep-archive"],
            &[],
        );
        assert_ok(&run);
        assert_tree(&kept, &files);
        assert_unchanged(&before);

        let out = tmp.path().join("out");
        let crashed = extract(&archive, &out, &crash_env(&archive));
        // A `.tar.gz` this small is one unit, with no point to crash at.
        if name != "tar.gz" {
            assert!(!crashed.status.success(), "{name} should have crashed");
            assert_ok(&extract(&archive, &out, &[]));
        }
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Every file below `dir`, for showing that a refusal left them alone.
fn files_below(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_below(&path));
        } else {
            found.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
    found.sort();
    found
}

/// Crashes a run after its first batch, then has it find a folder that may
/// ignore case, as if the output had moved to another disk. An entry left to
/// do would resolve to its twin that is already out, so a resume and a
/// restore must both stop before they touch anything, and a tar no longer
/// lists that twin, so only the journal can say so. Back on a disk that keeps
/// case, the run finishes.
fn assert_refused_where_case_may_be_ignored(archive: &Path, finished: impl Fn(&Path)) {
    assert_refused_where_case_may_be_ignored_from(archive, 1, finished);
}

/// `check` exits with `check_status`: 0 when only the cleanup is left, since
/// there is nothing to plan or list, though a run is still refused.
fn assert_refused_where_case_may_be_ignored_from(
    archive: &Path,
    check_status: i32,
    finished: impl Fn(&Path),
) {
    let out = archive.with_file_name("out");
    let crashed = extract(archive, &out, &crash_env(archive));
    assert!(!crashed.status.success(), "it should have crashed");
    let (before, written) = (snapshot(archive), files_below(&out));
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let ignore = [("HATCHZIP_IGNORE_CASE", "1")];
    let check = hatchzip(&["check", a], &ignore);
    assert_eq!(check.status.code(), Some(check_status), "{check:?}");
    for run in [
        extract(archive, &out, &ignore),
        hatchzip(&["restore", a, "-o", o], &ignore),
    ] {
        assert_eq!(run.status.code(), Some(1), "{run:?}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("differ only in case"), "{stderr}");
        assert_unchanged(&before);
        assert_eq!(files_below(&out), written);
    }
    // Only looking stays possible, while there is something to look at.
    if check_status != 0 {
        assert_ok(&hatchzip(&["list", a], &ignore));
    }
    assert_ok(&extract(archive, &out, &[]));
    finished(&out);
    assert_consumed(archive);
}

#[test]
fn a_resume_or_restore_where_case_may_be_ignored_is_refused() {
    let files = case_files();
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    for (name, build) in case_builders() {
        // A `.tar.gz` this small has no point to crash at.
        if name != "tar.gz" {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path(), &files);
            eprintln!("{name}");
            assert_refused_where_case_may_be_ignored(&archive, |out| assert_tree(out, &files));
        }
    }
}

/// A file and a folder clash too, and only a fresh archive lists both. With
/// two entries the crash leaves only the cleanup to do, with no archive to
/// list anything, and with a third there is a resume.
#[test]
fn a_run_with_a_file_differing_only_in_case_from_a_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    let (first, second) = (
        Tar::File("D", b"file\n"),
        Tar::File("d/inner.txt", b"inner\n"),
    );
    for (bytes, check_status) in [
        (tar_bytes(&[first, second]), 0),
        (
            tar_bytes(&[
                Tar::File("before.txt", b"before\n"),
                Tar::File("D", b"file\n"),
                Tar::File("d/inner.txt", b"inner\n"),
            ]),
            1,
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "case.tar", bytes);
        assert_refused_where_case_may_be_ignored_from(&archive, check_status, |out| {
            assert_eq!(fs::read(out.join("D")).unwrap(), b"file\n");
        });
    }
}

fn kelvin_files() -> Files {
    let mut files = Files::new();
    files.insert("K.txt".into(), b"ascii\n".to_vec());
    files.insert("\u{212a}.txt".into(), b"kelvin\n".to_vec());
    files
}

/// U+212A KELVIN SIGN lowercases to `k`, and where the system normalizes
/// names it is `K`, whatever the filesystem says about case.
#[test]
fn names_outside_ascii_are_refused_where_the_system_normalizes_names() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "case.zip", &kelvin_files());
    let before = snapshot(&archive);
    let run = extract(
        &archive,
        &tmp.path().join("out"),
        &[("HATCHZIP_NORMALIZE_NAMES", "1")],
    );
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("outside ASCII"), "{stderr}");
    assert_unchanged(&before);
}

/// Names only full case folding or normalization makes one, which
/// lowercasing alone misses: `straße` and `STRASSE`, `s` and `ſ`, and the
/// two forms of `é`. Refused where names may be folded or normalized, so one
/// can't overwrite the other once the archive is gone.
#[test]
fn names_a_filesystem_folds_together_are_refused_there() {
    for (a, b, says) in [
        ("stra\u{df}e.txt", "STRASSE.txt", "differ only in case"),
        ("s.txt", "\u{17f}.txt", "differ only in case"),
        // Not a difference of case, though the two print the same.
        (
            "caf\u{e9}.txt",
            "cafe\u{301}.txt",
            "are one name with its accented letters encoded two ways",
        ),
        (
            "CAF\u{c9}.txt",
            "cafe\u{301}.txt",
            "differ in case and in how their accented letters are encoded",
        ),
    ] {
        let mut files = Files::new();
        files.insert(a.into(), b"first file\n".to_vec());
        files.insert(b.into(), b"second file\n".to_vec());
        let tmp = TempDir::new().unwrap();
        let archive = zip_of(tmp.path(), "fold.zip", &files);
        let before = snapshot(&archive);
        let run = extract(
            &archive,
            &tmp.path().join("out"),
            &[("HATCHZIP_NORMALIZE_NAMES", "1")],
        );
        assert_eq!(run.status.code(), Some(1), "{a} {b}: {run:?}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains(says), "{a} {b}: {stderr}");
        assert_unchanged(&before);
    }
}

/// A run can start where names aren't normalized and go on where they are,
/// so it records that it has such names. A system that normalizes them never
/// starts one, so there this has nothing to resume.
#[test]
fn a_run_with_names_outside_ascii_stops_where_the_system_normalizes_names() {
    let mut files = kelvin_files();
    // Sorts between the two, so a run that crashes has both kinds left to do.
    files.insert("a.txt".into(), b"other\n".to_vec());
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    let archive = tar_of(tmp.path(), "case.tar", &files);
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    if !side_files(&archive)[0].exists() {
        assert!(!crashed.status.success());
        return;
    }
    let (before, written) = (snapshot(&archive), files_below(&out));
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let normalize = [("HATCHZIP_NORMALIZE_NAMES", "1")];
    for run in [
        hatchzip(&["check", a], &normalize),
        extract(&archive, &out, &normalize),
        hatchzip(&["restore", a, "-o", o], &normalize),
    ] {
        assert_eq!(run.status.code(), Some(1), "{run:?}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("outside ASCII"), "{stderr}");
        assert_unchanged(&before);
        assert_eq!(files_below(&out), written);
    }
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
}

/// A resume asks about the recorded folders before anything else, and a FIFO
/// at one would keep a plain open waiting for a writer forever.
#[cfg(unix)]
#[test]
fn a_fifo_where_a_folder_was_recorded_cannot_hang_a_resume() {
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    let archive = zip_of(tmp.path(), "case.zip", &case_files());
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    let recorded = out.join("game");
    fs::rename(&recorded, tmp.path().join("aside")).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&recorded).status();
    assert!(made.unwrap().success());
    let mut run = std::process::Command::new(env!("CARGO_BIN_EXE_hatchzip"))
        .args(["extract", "--keep-free", "0", "--yes", "-o"])
        .args([&out, &archive])
        .env("HATCHZIP_STATE_DIR", state_dir())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if let Some(status) = run.try_wait().unwrap() {
            assert!(!status.success());
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    run.kill().unwrap();
    panic!("the run hung on the FIFO");
}

/// The journal lists these folders and is rewritten at every commit, so
/// their number has a limit. Nothing is written by looking.
#[test]
fn too_many_folders_with_names_differing_only_in_case_are_refused() {
    let tmp = TempDir::new().unwrap();
    let names: Vec<(String, String)> = (0..1001)
        .map(|i| (format!("d{i}/A"), format!("d{i}/a")))
        .collect();
    let entries: Vec<Tar> = names
        .iter()
        .flat_map(|(a, b)| [Tar::File(a, b"a\n"), Tar::File(b, b"b\n")])
        .collect();
    let archive = write(tmp.path(), "case.tar", tar_bytes(&entries));
    assert_ok(&hatchzip(&["list", archive.to_str().unwrap()], &[]));
    assert_refused(&archive, "more than HatchZip can keep track of");
}

/// An older build never asks, so it must refuse to touch such a run.
#[test]
fn a_run_with_names_differing_only_in_case_records_their_folders() {
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    // No folder entries, which would take the journal to version 8.
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in &case_files() {
        z.start_file(name, stored()).unwrap();
        z.write_all(data).unwrap();
    }
    let archive = write(tmp.path(), "case.zip", z.finish().unwrap().into_inner());
    let crashed = extract(
        &archive,
        &tmp.path().join("out"),
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
    assert_eq!(journal["version"], 7);
    assert_eq!(journal["case_folders"], serde_json::json!(["game"]));
}

/// A case-insensitive filesystem would put both in one place: a link where
/// the other entry needs a folder.
#[test]
fn zip_link_differing_only_in_case_depends_on_the_destination() {
    let tmp = TempDir::new().unwrap();
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file("D/inner.txt", stored()).unwrap();
    z.write_all(b"inner\n").unwrap();
    z.add_symlink("d", "elsewhere", stored()).unwrap();
    let archive = write(tmp.path(), "case.zip", z.finish().unwrap().into_inner());
    assert_extracts_where_case_is_kept(&archive, |out| {
        assert_eq!(fs::read(out.join("D/inner.txt")).unwrap(), b"inner\n");
        assert!(fs::symlink_metadata(out.join("d")).unwrap().is_symlink());
    });
}

/// The same with a file where the other entry needs a folder.
#[test]
fn tar_file_differing_only_in_case_from_a_folder_depends_on_the_destination() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[
        Tar::File("D", b"file\n"),
        Tar::File("d/inner.txt", b"inner\n"),
    ]);
    let archive = write(tmp.path(), "case.tar", bytes);
    assert_extracts_where_case_is_kept(&archive, |out| {
        assert_eq!(fs::read(out.join("D")).unwrap(), b"file\n");
        assert_eq!(fs::read(out.join("d/inner.txt")).unwrap(), b"inner\n");
    });
}

/// Folders that differ only in case merge on a filesystem that ignores case,
/// which is fine while no file inside them clashes, so this always extracts.
#[test]
fn folders_differing_only_in_case_extract_everywhere() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[Tar::File("D/a.txt", b"a\n"), Tar::File("d/b.txt", b"b\n")]);
    let archive = write(tmp.path(), "case.tar", bytes);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("D/a.txt")).unwrap(), b"a\n");
    assert_eq!(fs::read(out.join("d/b.txt")).unwrap(), b"b\n");
    assert_consumed(&archive);
}

/// Windows may also open `Documents list.doc` as `DOCUME~1.DOC`, and an
/// entry of that name would then replace it. A drive that gives files no
/// short names keeps the two apart, as every other system does.
#[test]
fn a_name_windows_may_give_another_entry_depends_on_the_destination() {
    let clashing = Files::from([
        ("a/DOCUME~1.DOC".into(), b"short\n".to_vec()),
        ("a/Documents list.doc".into(), b"long\n".to_vec()),
    ]);
    let apart = Files::from([
        ("a/DOCUME~1.DOC".into(), b"short\n".to_vec()),
        ("a/Letters list.doc".into(), b"long\n".to_vec()),
        ("b/Documents list.doc".into(), b"elsewhere\n".to_vec()),
    ]);
    let probe = TempDir::new().unwrap();
    fs::write(probe.path().join("Documents list.doc"), b"").unwrap();
    let gives_short_names = probe.path().join("DOCUME~1.DOC").exists();
    for (name, build) in case_builders() {
        for files in [&clashing, &apart] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path(), files);
            if gives_short_names && files == &clashing {
                assert_refused(&archive, "could replace the other");
                continue;
            }
            let out = tmp.path().join("out");
            let run = extract(&archive, &out, &[]);
            assert!(run.status.success(), "{name}: {run:?}");
            assert_tree(&out, files);
            assert_consumed(&archive);
        }
    }
}

/// Only the root must keep A and a apart. Simulate a case-insensitive a
/// subfolder: its F and f may merge, including after a journaled crash.
#[test]
fn directory_aliases_in_a_separate_branch_need_no_case_record() {
    let files = Files::from([
        ("A/f".into(), noise(12_000, 1)),
        ("a/F/one.txt".into(), b"one\n".to_vec()),
        ("a/f/two.txt".into(), b"two\n".to_vec()),
    ]);
    for (name, build) in case_builders() {
        for keep in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let archive = build(tmp.path(), &files);
            if !session::case_sensitive(tmp.path()) {
                assert_refused(&archive, "differ only in case");
                continue;
            }
            let before = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let folding = out.join("a");
            fs::create_dir_all(&folding).unwrap();
            let folding = folding.to_str().unwrap();
            let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
            let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
            if keep {
                args.push("--keep-archive");
            }
            let crashed = hatchzip(
                &args,
                &[
                    ("HATCHZIP_IGNORE_CASE_AT", folding),
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "after-journal"),
                    ("HATCHZIP_CRASH_AFTER", "0"),
                ],
            );
            assert!(!crashed.status.success(), "{name}, keep={keep}");
            let journal: serde_json::Value =
                serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
            assert_eq!(journal["case_folders"], serde_json::json!([""]));
            let env = [("HATCHZIP_IGNORE_CASE_AT", folding)];
            assert_ok(&hatchzip(&["check", a, "--keep-free", "0"], &env));
            assert_ok(&extract(&archive, &out, &env));
            assert_tree(&out, &files);
            if keep {
                assert_eq!(fs::read(&archive).unwrap(), before);
                for side in side_files(&archive) {
                    assert!(!side.exists());
                }
            } else {
                assert_consumed(&archive);
            }
        }
    }
}

/// Case or no case, the same path twice is refused everywhere.
#[test]
fn tar_duplicate_names_are_refused() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[
        Tar::File("Makefile", b"one\n"),
        Tar::File("makefile", b"two\n"),
        Tar::File("Makefile", b"three\n"),
    ]);
    let archive = write(tmp.path(), "dup.tar", bytes);
    assert_refused(&archive, "'Makefile' appears more than once in the archive");
}

/// The reporter's symlink.tar.
#[test]
fn tar_symlink_where_a_file_needs_a_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[
        Tar::File("d/inner.txt", b"inner\n"),
        Tar::Symlink("d", "elsewhere"),
    ]);
    let archive = write(tmp.path(), "symlink.tar", bytes.clone());
    assert_refused(
        &archive,
        "'d' is a symbolic link, but 'd/inner.txt' requires a folder",
    );
    let archive = write(tmp.path(), "symlink.tar.gz", gzip(&bytes));
    assert_refused(
        &archive,
        "'d' is a symbolic link, but 'd/inner.txt' requires a folder",
    );
}

#[test]
fn tar_hard_link_where_a_file_needs_a_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[
        Tar::File("a.txt", b"a\n"),
        Tar::File("d/inner.txt", b"inner\n"),
        Tar::HardLink("d", "a.txt"),
    ]);
    let archive = write(tmp.path(), "hardlink.tar", bytes.clone());
    assert_refused(
        &archive,
        "'d' is a hard link, but 'd/inner.txt' requires a folder",
    );
    let archive = write(tmp.path(), "hardlink.tar.gz", gzip(&bytes));
    assert_refused(
        &archive,
        "'d' is a hard link, but 'd/inner.txt' requires a folder",
    );
}

#[test]
fn tar_link_at_a_folder_entry_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "dir.tar",
        tar_bytes(&[Tar::Dir("d"), Tar::Symlink("d", "elsewhere")]),
    );
    assert_refused(&archive, "'d' is both a symbolic link and a folder");
}

#[test]
fn tar_file_where_another_file_needs_a_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "file.tar",
        tar_bytes(&[
            Tar::File("d", b"plain\n"),
            Tar::File("d/inner.txt", b"inner\n"),
        ]),
    );
    assert_refused(
        &archive,
        "'d' is a file, but 'd/inner.txt' requires a folder",
    );
}

/// Made in order, `a/b` would be created inside whatever `a` points to.
#[test]
fn tar_link_inside_a_link_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "through.tar",
        tar_bytes(&[Tar::Symlink("a", "/tmp"), Tar::Symlink("a/b", "x")]),
    );
    assert_refused(
        &archive,
        "'a' is a symbolic link, but 'a/b' requires a folder",
    );
}

#[test]
fn tar_hard_link_to_a_folder_or_nothing_is_refused() {
    let tmp = TempDir::new().unwrap();
    for (name, entries) in [
        (
            "to-folder.tar",
            vec![
                Tar::File("d/inner.txt", b"inner\n"),
                Tar::HardLink("x", "d"),
            ],
        ),
        ("to-missing.tar", vec![Tar::HardLink("x", "missing.txt")]),
    ] {
        let archive = write(tmp.path(), name, tar_bytes(&entries));
        assert_refused(
            &archive,
            "which is not a file or symbolic link in the archive",
        );
    }
}

/// Some writers give a link or a folder a size though no data follows it.
/// Skipped as data, it took the entries after it along: where that ended in
/// the zeros after the last entry, they were deleted with the archive.
#[test]
fn a_size_on_a_tar_entry_without_data_hides_no_entry() {
    use tar::EntryType::{Directory, Link, Symlink};
    // One ends in the zeros after the last entry, one past the end.
    for size in [8_000, 1_000_000] {
        for kind in [Link, Symlink, Directory] {
            let (bytes, files) = tar_with_sized(kind, size);
            for (name, bytes) in [("t.tar", bytes.clone()), ("t.tar.gz", gzip(&bytes))] {
                let tmp = TempDir::new().unwrap();
                let archive = write(tmp.path(), name, bytes);
                let out = tmp.path().join("out");
                assert_ok(&extract(&archive, &out, &[]));
                for (file, data) in &files {
                    let there = fs::read(out.join(file)).ok();
                    assert!(
                        there.as_ref() == Some(data),
                        "{name} {kind:?} {size}: {file}"
                    );
                }
                if kind == Link {
                    assert_eq!(fs::read(out.join("sized")).unwrap(), files["a.bin"]);
                }
                assert_consumed(&archive);
            }
        }
    }
}

/// A pax archive may store a hard link's data again behind the link.
#[test]
fn a_pax_hard_link_with_its_data_extracts() {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_ustar();
    h.set_mode(0o644);
    h.set_size(4);
    b.append_data(&mut h, "a.txt", &b"data"[..]).unwrap();
    b.append_pax_extensions([("mtime", &b"1700000000.5"[..])])
        .unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(tar::EntryType::Link);
    h.set_mode(0o644);
    h.set_size(4);
    h.set_path("b.txt").unwrap();
    h.set_link_name("a.txt").unwrap();
    h.set_cksum();
    b.append(&h, &b"data"[..]).unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_mode(0o644);
    h.set_size(5);
    b.append_data(&mut h, "c.txt", &b"after"[..]).unwrap();
    let bytes = b.into_inner().unwrap();
    for (name, bytes) in [("t.tar", bytes.clone()), ("t.tar.gz", gzip(&bytes))] {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), name, bytes);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        for (file, data) in [("a.txt", "data"), ("b.txt", "data"), ("c.txt", "after")] {
            assert_eq!(fs::read_to_string(out.join(file)).unwrap(), data, "{name}");
        }
        assert_consumed(&archive);
    }
}

/// A tree copied with `cp -al` has several names for one symbolic link, and
/// tar records all but the first as hard links to it.
#[cfg(unix)]
#[test]
fn a_hard_link_to_a_symbolic_link_is_made_as_one() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[
        Tar::File("old/a.txt", b"a\n"),
        Tar::Symlink("old/soft", "a.txt"),
        Tar::Symlink("old/gone", "../../elsewhere"),
        Tar::HardLink("new/a.txt", "old/a.txt"),
        Tar::HardLink("new/soft", "old/soft"),
        Tar::HardLink("new/gone", "old/gone"),
    ]);
    let check = |out: &Path| {
        for dir in ["old", "new"] {
            let target = |name: &str| fs::read_link(out.join(dir).join(name)).unwrap();
            assert_eq!(target("soft"), Path::new("a.txt"));
            assert_eq!(target("gone"), Path::new("../../elsewhere"));
            assert_eq!(fs::read(out.join(dir).join("soft")).unwrap(), b"a\n");
        }
    };
    for (name, bytes) in [("t.tar", bytes.clone()), ("t.tar.gz", gzip(&bytes))] {
        let archive = write(tmp.path(), name, bytes);
        let kept = tmp.path().join(format!("{name}-kept"));
        assert_ok(&hatchzip(
            &[
                "extract",
                archive.to_str().unwrap(),
                "-o",
                kept.to_str().unwrap(),
                "--keep-free",
                "0",
                "--keep-archive",
            ],
            &[],
        ));
        check(&kept);

        // A run stopped before its links were flushed makes them again.
        let out = tmp.path().join(format!("{name}-out"));
        let stopped = extract(&archive, &out, &[("HATCHZIP_FAIL_LINK_FLUSH", "1")]);
        assert!(!stopped.status.success(), "{stopped:?}");
        assert_ok(&extract(&archive, &out, &[]));
        check(&out);
        assert_consumed(&archive);
    }
}

/// Links that don't collide with anything still extract.
#[cfg(unix)]
#[test]
fn links_next_to_folders_still_extract() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "fine.tar",
        tar_bytes(&[
            Tar::File("d/inner.txt", b"inner\n"),
            Tar::Symlink("e", "d"),
            Tar::HardLink("d/hard.txt", "d/inner.txt"),
            Tar::Symlink("d/soft", "inner.txt"),
        ]),
    );
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]));
    assert_eq!(fs::read(out.join("e/inner.txt")).unwrap(), b"inner\n");
    assert_eq!(fs::read(out.join("d/hard.txt")).unwrap(), b"inner\n");
    assert_eq!(fs::read(out.join("d/soft")).unwrap(), b"inner\n");
    assert_consumed(&archive);
}

#[test]
fn a_crash_after_staging_a_text_link_resumes_extraction() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "links.tar",
        tar_bytes(&[
            Tar::File("target.txt", b"target content\n"),
            Tar::Symlink("soft", "target.txt"),
        ]),
    );
    let out = tmp.path().join("out");
    let link = out.join("soft");
    let part = out.join("soft.hatchzip-part");
    let crash = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "text-link-staged")]);
    if fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
        // Native symlinks have no staging step.
        assert_ok(&crash);
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("target.txt"));
    } else {
        assert!(aborted(&crash), "{crash:?}");
        assert_eq!(journal(&archive)["links"].as_array().unwrap().len(), 1);
        assert!(!link.exists());
        assert_eq!(fs::read(&part).unwrap(), b"target.txt");

        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(fs::read(&link).unwrap(), b"target.txt");
    }
    assert_eq!(
        fs::read(out.join("target.txt")).unwrap(),
        b"target content\n"
    );
    assert!(!part.exists());
    assert_consumed(&archive);
}

/// A failure to flush a link leaves enough progress to finish on resume.
#[test]
fn a_link_flush_failure_keeps_the_extraction_journal() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "links.tar",
        tar_bytes(&[
            Tar::Dir("files"),
            Tar::File("files/target.txt", b"target content\n"),
            Tar::Symlink("files/soft", "target.txt"),
            Tar::HardLink("files/hard", "files/target.txt"),
        ]),
    );
    let out = tmp.path().join("out");
    let check_links = || {
        let soft = out.join("files/soft");
        if fs::symlink_metadata(&soft).unwrap().is_symlink() {
            assert_eq!(fs::read_link(&soft).unwrap(), Path::new("target.txt"));
        } else {
            assert_eq!(fs::read(&soft).unwrap(), b"target.txt");
        }
        assert_eq!(
            fs::read(out.join("files/target.txt")).unwrap(),
            b"target content\n"
        );
        assert_eq!(
            fs::read(out.join("files/hard")).unwrap(),
            b"target content\n"
        );
    };

    let journal = hatchzip_core::journal::Paths::for_archive(&archive).journal;
    for (knob, said) in [
        ("HATCHZIP_FAIL_LINK_FLUSH", "simulated link flush failure"),
        (
            "HATCHZIP_FAIL_LINK_FOLDER_FLUSH",
            "simulated link folder flush failure",
        ),
    ] {
        let failed = extract(&archive, &out, &[(knob, "1")]);
        assert!(
            !failed.status.success(),
            "a failed flush must stop extraction"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(stderr.contains(said), "{stderr}");
        assert!(journal.exists());
        check_links();
    }

    // Once flushing works, a process interruption before folder metadata is
    // recoverable too.
    let crashed = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "before-folders")]);
    assert!(!crashed.status.success(), "should have crashed");
    assert!(journal.exists());
    check_links();

    assert_ok(&extract(&archive, &out, &[]));
    check_links();
    assert_consumed(&archive);

    let target = out.join("files/target.txt");
    // Filesystems without hard links get a copy instead.
    if fs::hard_link(&target, out.join("files/probe")).is_ok() {
        fs::write(&target, b"same underlying file\n").unwrap();
        assert_eq!(
            fs::read(out.join("files/hard")).unwrap(),
            b"same underlying file\n"
        );
    }
}

/// The reporter's collision.zip: two entries named `dup.txt`. The zip crate
/// keys entries by name and keeps the last, so this is checked on the raw
/// central directory.
fn duplicate_zip() -> Vec<u8> {
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file("dup.txt", stored()).unwrap();
    z.write_all(b"one").unwrap();
    z.start_file("dux.txt", stored()).unwrap();
    z.write_all(b"two").unwrap();
    let mut bytes = z.finish().unwrap().into_inner();
    // The writer refuses a second `dup.txt`, so the name is patched in, in
    // the local header and the central directory alike.
    let mut patched = 0;
    for i in 0..bytes.len() - 7 {
        if &bytes[i..i + 7] == b"dux.txt" {
            bytes[i..i + 7].copy_from_slice(b"dup.txt");
            patched += 1;
        }
    }
    assert_eq!(patched, 2);
    bytes
}

#[test]
fn zip_duplicate_names_are_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = write(tmp.path(), "collision.zip", duplicate_zip());
    // Listing shows the archive and says extraction refuses it.
    let list = hatchzip(&["list", archive.to_str().unwrap()], &[]);
    let said = String::from_utf8_lossy(&list.stdout);
    assert_ok(&list);
    assert!(said.contains("dup.txt"), "{said}");
    assert!(
        said.contains("note: 'dup.txt' appears more than once in the archive")
            && said.contains("HatchZip does not extract it"),
        "{said}"
    );
    let test = hatchzip(&["test", archive.to_str().unwrap()], &[]);
    assert!(!test.status.success());
    assert_refused(&archive, "'dup.txt' appears more than once in the archive");
}

#[test]
fn zip_duplicate_names_in_a_self_extractor_are_refused() {
    let tmp = TempDir::new().unwrap();
    let mut bytes = vec![0x90; 4096];
    bytes.extend(duplicate_zip());
    let archive = write(tmp.path(), "collision.exe", bytes);
    assert_refused(&archive, "'dup.txt' appears more than once in the archive");
}

/// The journal a run left next to `archive`.
fn journal(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

/// An extraction an older release started on such an archive runs until
/// only its links are left, and then can't make them. That state must say
/// what failed and what to do, keep the links until then, and finish once
/// the way is clear; restore must not send the person back to extract in a
/// loop.
#[cfg(unix)]
#[test]
fn links_that_cannot_be_made_at_the_end_can_be_fixed_and_resumed() {
    let tmp = TempDir::new().unwrap();
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file("a.txt", stored()).unwrap();
    z.write_all(b"a\n").unwrap();
    z.add_symlink("d", "a.txt", stored()).unwrap();
    z.add_symlink("sub/e", "a.txt", stored()).unwrap();
    let archive = write(tmp.path(), "late.zip", z.finish().unwrap().into_inner());
    let out = tmp.path().join("out");

    // Stop right after the last entry is committed, then put a folder where
    // one link goes and a link where the other one's folder goes, as an
    // archive with colliding entries would have.
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert!(!crashed.status.success());
    assert_eq!(journal(&archive)["committed_len"], 0);
    fs::create_dir(out.join("d")).unwrap();
    fs::write(out.join("d/mine.txt"), b"mine\n").unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, out.join("sub")).unwrap();

    for _ in 0..2 {
        let run = extract(&archive, &out, &[]);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success());
        assert!(
            stderr.contains("every file is extracted, but 2 links could not be created"),
            "{stderr}"
        );
        assert!(
            stderr.contains("'d' (symbolic link to 'a.txt'): a folder already exists"),
            "{stderr}"
        );
        assert!(
            stderr.contains("'sub' is a link, and this one would be created through it"),
            "{stderr}"
        );
        assert!(stderr.contains("resume the extraction"), "{stderr}");
        // Nothing is lost or written anywhere it shouldn't be, however
        // often it is retried.
        assert_eq!(fs::read(out.join("d/mine.txt")).unwrap(), b"mine\n");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(journal(&archive)["links"].as_array().unwrap().len(), 2);
    }

    let restore = hatchzip(
        &[
            "restore",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&restore.stderr);
    assert!(!restore.status.success());
    assert!(stderr.contains("nothing to restore"), "{stderr}");
    assert!(stderr.contains("only the links remain"), "{stderr}");

    fs::rename(out.join("d"), out.join("d-folder")).unwrap();
    fs::remove_file(out.join("sub")).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read_link(out.join("d")).unwrap(), Path::new("a.txt"));
    assert!(fs::symlink_metadata(out.join("sub")).unwrap().is_dir());
    assert_eq!(
        fs::read_link(out.join("sub/e")).unwrap(),
        Path::new("a.txt")
    );
    assert_consumed(&archive);
}

/// In a run over several archives, a colliding one stops the run before it
/// is touched, after the ones before it are done.
#[test]
fn a_colliding_archive_among_several_is_refused_untouched() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = zip_of(tmp.path(), "a.zip", &files);
    let b = write(
        tmp.path(),
        "b.tar",
        tar_bytes(&[
            Tar::File("d/inner.txt", b"inner\n"),
            Tar::Symlink("d", "elsewhere"),
        ]),
    );
    let c = zip_of(tmp.path(), "c.zip", &files);
    let (b_before, c_before) = (snapshot(&b), snapshot(&c));
    let arg = |p: &Path| p.to_str().unwrap().to_string();

    let run = hatchzip(
        &[
            "extract",
            &arg(&a),
            &arg(&b),
            &arg(&c),
            "--keep-free",
            "0",
            "-y",
        ],
        &[],
    );
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    )
    .replace('\\', "/");
    assert!(!run.status.success(), "{out}");
    assert!(
        out.contains("'d' is a symbolic link, but 'd/inner.txt' requires a folder"),
        "{out}"
    );
    assert!(out.contains("Stopped at archive 2 of 3."), "{out}");
    assert_tree(&tmp.path().join("a"), &files);
    assert_consumed(&a);
    assert_unchanged(&b_before);
    assert_no_side_files(&b);
    assert!(!tmp.path().join("b").exists());
    assert_unchanged(&c_before);
    assert!(!tmp.path().join("c").exists());
}

/// A path the system can't create used to fail only when its turn came,
/// after the files behind it had been cut off the archive (macOS stops at
/// 1024 bytes). It is refused up front instead. Windows takes paths this
/// long through the `\\?\` form, so there it extracts.
#[test]
fn a_path_longer_than_the_system_allows_is_refused_up_front() {
    let tmp = TempDir::new().unwrap();
    let deep = format!("{}/deep.txt", vec!["d".repeat(200); 21].join("/"));
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file(deep.as_str(), stored()).unwrap();
    z.write_all(b"deep\n").unwrap();
    for name in ["a.pak", "b.pak"] {
        z.start_file(name, stored()).unwrap();
        z.write_all(&[7u8; 30_000]).unwrap();
    }
    let archive = write(tmp.path(), "deep.zip", z.finish().unwrap().into_inner());
    if cfg!(windows) {
        assert_ok(&extract(&archive, &tmp.path().join("out"), &[]));
    } else {
        assert_refused(&archive, "longer than this system allows");
    }
}

/// Every file is first written under its name plus `.hatchzip-part`. An
/// entry named that way would share the name with another entry's file, or
/// stay in the folder as a link for a later extraction to write through.
#[test]
fn an_entry_named_like_a_part_file_is_refused() {
    let tmp = TempDir::new().unwrap();
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file("x", stored()).unwrap();
    z.write_all(b"first\n").unwrap();
    z.start_file("x.hatchzip-part", stored()).unwrap();
    z.write_all(b"second\n").unwrap();
    let archive = write(tmp.path(), "collide.zip", z.finish().unwrap().into_inner());
    assert_refused(
        &archive,
        "'x.hatchzip-part' uses a name ending in .hatchzip-part",
    );

    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.add_symlink("report.pdf.hatchzip-part", "../outside.txt", stored())
        .unwrap();
    let archive = write(tmp.path(), "link.zip", z.finish().unwrap().into_inner());
    assert_refused(&archive, "'report.pdf.hatchzip-part' uses a name ending");

    // In a folder name too, and in any case.
    let bytes = tar_bytes(&[Tar::File("docs.HATCHZIP-PART/a.txt", b"a\n")]);
    let archive = write(tmp.path(), "folder.tar", bytes);
    assert_refused(&archive, "'docs.HATCHZIP-PART/a.txt' uses a name ending");

    // The name pack writes an archive under, which its next run removes.
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file("Site.Zip.HatchZip-Pack-Part", stored())
        .unwrap();
    z.write_all(b"PK\x03\x04").unwrap();
    let archive = write(tmp.path(), "pack.zip", z.finish().unwrap().into_inner());
    assert_refused(&archive, "uses a name ending in .hatchzip-pack-part");
}

/// The copy fallback for hard links and the Windows text link are written
/// under `<name>.hatchzip-part` too. A file at that name is the person's,
/// refused before anything runs, and never deleted to make room.
#[test]
fn a_file_at_a_pending_links_part_name_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "link-parts.tar",
        tar_bytes(&[
            Tar::File("a.txt", b"a\n"),
            Tar::Symlink("s", "a.txt"),
            Tar::HardLink("h", "a.txt"),
        ]),
    );
    let before = fs::read(&archive).unwrap();
    for name in ["s", "h"] {
        let out = tmp.path().join(format!("out-{name}"));
        fs::create_dir(&out).unwrap();
        let part = out.join(format!("{name}.hatchzip-part"));
        fs::write(&part, b"a file of the person's").unwrap();

        let run = extract(&archive, &out, &[]);
        let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
        assert!(!run.status.success(), "{stderr}");
        assert!(
            stderr.contains(&format!("{name}.hatchzip-part already exists")),
            "{stderr}"
        );
        assert_eq!(fs::read(&part).unwrap(), b"a file of the person's");
        assert!(!out.join(name).exists());
    }
    assert_eq!(fs::read(&archive).unwrap(), before, "the archive changed");
}

/// A hard link that falls back to a copy, as on FAT32 and exFAT, writes it
/// under `<name>.hatchzip-part`. A file that appears at that name after the
/// run started, such as one another extraction into the same folder is
/// writing, is that run's: it is left as it was and the link waits.
#[test]
fn a_link_copy_leaves_a_part_file_it_did_not_create() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    let part = out.join("h.hatchzip-part");
    fs::write(&part, b"bytes only the other run has").unwrap();

    let copy = [("HATCHZIP_NO_HARD_LINKS", "1")];
    let run = extract(&archive, &out, &copy);
    let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    assert!(!run.status.success(), "{stderr}");
    assert!(stderr.contains("h.hatchzip-part is in the way"), "{stderr}");
    assert_eq!(fs::read(&part).unwrap(), b"bytes only the other run has");
    assert!(!out.join("h").exists());

    // Once that file is gone, the same command makes the copy.
    let kept = tmp.path().join("kept");
    fs::rename(&part, &kept).unwrap();
    assert_ok(&extract(&archive, &out, &copy));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
    assert!(!part.exists());
    assert_eq!(fs::read(&kept).unwrap(), b"bytes only the other run has");
}

/// A run that stopped partway through the copy leaves the start of the
/// target under the part name. That is the run's own, and the next run
/// replaces it with a whole copy instead of stopping for good.
#[test]
fn an_unfinished_link_copy_is_made_again() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    let part = out.join("h.hatchzip-part");
    for written in [0, 70_000, linked_bytes().len()] {
        fs::write(&part, &linked_bytes()[..written]).unwrap();
        let copy = [
            ("HATCHZIP_NO_HARD_LINKS", "1"),
            ("HATCHZIP_FAIL_LINK_FLUSH", "1"),
        ];
        // The flush knob stops the run after the copy, so each leftover
        // is met by a run that has links still to make.
        let run = extract(&archive, &out, &copy);
        assert!(!run.status.success(), "{run:?}");
        assert!(
            !part.exists(),
            "the leftover of {written} bytes was not taken"
        );
        assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
        fs::remove_file(out.join("h")).unwrap();
    }
    fs::write(&part, &linked_bytes()[..70_000]).unwrap();
    assert_ok(&extract(&archive, &out, &[("HATCHZIP_NO_HARD_LINKS", "1")]));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
    assert!(!part.exists());
    assert!(!archive.exists());
}

/// The copy is given its name by first taking it with an empty file on
/// FAT and exFAT. A run stopped before the rename leaves that empty file at
/// the link's name, with the finished copy under the part name, and the
/// next run takes both as its own. An empty file with no such copy beside
/// it may be another program's, and is kept.
#[test]
fn an_empty_file_left_at_a_link_name_is_replaced_by_the_link() {
    let copy = [("HATCHZIP_NO_HARD_LINKS", "1")];
    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    fs::write(out.join("h.hatchzip-part"), linked_bytes()).unwrap();
    fs::File::create(out.join("h")).unwrap();
    assert_ok(&extract(&archive, &out, &copy));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
    assert!(!out.join("h.hatchzip-part").exists());
    assert!(!archive.exists());

    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    fs::File::create(out.join("h")).unwrap();
    let run = extract(&archive, &out, &copy);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("a file of yours is already there"),
        "{stderr}"
    );
    assert_eq!(fs::read(out.join("h")).unwrap(), b"");
}

/// A hard link's copy is flushed before it takes the link's name, as an
/// extracted file is. The batch flush may not cover it: the copy can be on
/// another mount below the output. A copy whose flush failed must not have
/// the name, or a power cut could leave the name holding bytes the next
/// run does not accept as its own.
#[test]
fn a_link_copy_is_flushed_before_it_takes_its_name() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    let journal = side_files(&archive)[0].clone();
    let run = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_NO_HARD_LINKS", "1"),
            ("HATCHZIP_FAIL_LINK_COPY_FLUSH", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("simulated link copy flush failure"),
        "{stderr}"
    );
    assert!(!out.join("h").exists(), "an unflushed copy took the name");
    assert!(!out.join("h.hatchzip-part").exists());
    assert!(journal.exists());

    assert_ok(&extract(&archive, &out, &[("HATCHZIP_NO_HARD_LINKS", "1")]));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
    assert!(!archive.exists());
}

/// A link's folder on another mount below the output, where a hard link
/// falls back to a copy with `EXDEV`, is not reached by the batch flush, so
/// it is flushed on its own before the journal lets the link go. A resume
/// that finds the copy already made flushes it too.
#[test]
fn a_link_folder_on_another_file_system_is_flushed_on_its_own() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    let journal = side_files(&archive)[0].clone();
    let failing = [
        ("HATCHZIP_NO_HARD_LINKS", "1"),
        ("HATCHZIP_LINKS_ON_OTHER_FS", "1"),
        ("HATCHZIP_FAIL_OTHER_FS_FLUSH", "1"),
    ];
    for attempt in ["first run", "resume with the copy in place"] {
        let run = extract(&archive, &out, &failing);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{attempt}: {stderr}");
        assert!(
            stderr.contains("simulated flush failure of"),
            "{attempt}: {stderr}"
        );
        assert!(journal.exists(), "{attempt}");
        assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
    }
    assert_ok(&extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_NO_HARD_LINKS", "1"),
            ("HATCHZIP_LINKS_ON_OTHER_FS", "1"),
        ],
    ));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
    assert!(!archive.exists());

    // A folder on the output's own file system, as every one here really
    // is, is left to the batch flush: the failing flush is never reached.
    let tmp = TempDir::new().unwrap();
    let (archive, out) = crashed_before_links(tmp.path());
    assert_ok(&extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_NO_HARD_LINKS", "1"),
            ("HATCHZIP_FAIL_OTHER_FS_FLUSH", "1"),
        ],
    ));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
}

/// Windows writes a symbolic link as a small text file, under the part name
/// and then renamed, and flushes it before the rename as well. A symbolic
/// link elsewhere holds no data to flush.
#[test]
fn a_text_link_is_flushed_before_it_takes_its_name() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "links.tar",
        tar_bytes(&[Tar::File("a.txt", b"target\n"), Tar::Symlink("s", "a.txt")]),
    );
    let out = tmp.path().join("out");
    let fail = [("HATCHZIP_FAIL_LINK_COPY_FLUSH", "1")];
    let run = extract(&archive, &out, &fail);
    if !cfg!(windows) {
        assert_ok(&run);
        return;
    }
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("simulated link copy flush failure"),
        "{stderr}"
    );
    assert!(!out.join("s").exists(), "an unflushed link took the name");
    assert!(!out.join("s.hatchzip-part").exists());

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("s")).unwrap(), b"a.txt");
    assert!(!archive.exists());
}

fn linked_bytes() -> Vec<u8> {
    (0..200_000u32).map(|i| (i % 251) as u8).collect()
}

/// A tar with `h` a hard link to `a.bin`, extracted until a crash after the
/// first commit, so links are still to make.
fn crashed_before_links(dir: &Path) -> (PathBuf, PathBuf) {
    let data = linked_bytes();
    let archive = write(
        dir,
        "links.tar",
        tar_bytes(&[
            Tar::File("a.bin", &data),
            Tar::File("b.txt", b"b\n"),
            Tar::HardLink("h", "a.bin"),
        ]),
    );
    let out = dir.join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success(), "{crashed:?}");
    assert!(side_files(&archive)[0].exists());
    (archive, out)
}

/// One name past 255 bytes can't be created anywhere.
#[test]
fn a_name_longer_than_the_file_system_allows_is_refused_up_front() {
    let tmp = TempDir::new().unwrap();
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    z.start_file(format!("game/{}.txt", "n".repeat(252)), stored())
        .unwrap();
    z.write_all(b"long\n").unwrap();
    z.start_file("game/a.pak", stored()).unwrap();
    z.write_all(&[7u8; 30_000]).unwrap();
    let archive = write(tmp.path(), "long.zip", z.finish().unwrap().into_inner());
    assert_refused(&archive, "the name is longer than");
}

/// A file of the person's that appears at a pending link's path after the
/// crash is not the run's to replace. The link pass used to overwrite it
/// without a word, where a folder in the same place was already named.
#[cfg(unix)]
#[test]
fn a_file_at_a_pending_link_path_is_kept_and_named() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "stranger.tar",
        tar_bytes(&[Tar::File("a.txt", b"a\n"), Tar::Symlink("d", "a.txt")]),
    );
    let out = tmp.path().join("out");

    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());

    fs::write(out.join("d"), b"someone else's file\n").unwrap();
    let run = extract(&archive, &out, &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("every file is extracted, but 1 link could not be created"),
        "{stderr}"
    );
    assert!(
        stderr.contains("'d' (symbolic link to 'a.txt'): a file of yours is already there"),
        "{stderr}"
    );
    assert_eq!(fs::read(out.join("d")).unwrap(), b"someone else's file\n");

    fs::rename(out.join("d"), out.join("mine.txt")).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read_link(out.join("d")).unwrap(), Path::new("a.txt"));
    assert_consumed(&archive);
}

/// A link the run already made is made again on a retry: what sits at its
/// path then is the run's own link, not a file of the person's to keep.
#[cfg(unix)]
#[test]
fn a_link_the_run_made_is_made_again_on_a_retry() {
    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "remade.tar",
        tar_bytes(&[
            Tar::File("a.txt", b"a\n"),
            Tar::Symlink("soft", "a.txt"),
            Tar::HardLink("hard", "a.txt"),
            Tar::HardLink("hard2", "a.txt"),
        ]),
    );
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "3"),
        ],
    );
    assert!(!crashed.status.success());
    // One link blocked by a folder: the pass makes the other two, and the
    // retry leaves the hard one in place and re-makes the symlink.
    fs::create_dir(out.join("hard")).unwrap();
    for _ in 0..2 {
        let run = extract(&archive, &out, &[]);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{stderr}");
        assert!(
            stderr.contains("every file is extracted, but 1 link could not be created"),
            "{stderr}"
        );
        assert!(fs::symlink_metadata(out.join("hard")).unwrap().is_dir());
    }
    fs::rename(out.join("hard"), out.join("hard-folder")).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read_link(out.join("soft")).unwrap(), Path::new("a.txt"));
    assert!(fs::symlink_metadata(out.join("hard")).is_ok_and(|m| m.is_file()));
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        fs::metadata(out.join("hard2")).unwrap().ino(),
        fs::metadata(out.join("a.txt")).unwrap().ino(),
        "the unblocked hard link is not the target's file"
    );
    assert_consumed(&archive);
}

/// A symlink planted at a pending hard link's path is not the run's own,
/// even when it points at the target: it is named, and stays.
#[cfg(unix)]
#[test]
fn a_symlink_at_a_pending_hard_link_path_is_kept_and_named() {
    use std::os::unix::fs::MetadataExt;

    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "hard-symlink.tar",
        tar_bytes(&[Tar::File("a.txt", b"a\n"), Tar::HardLink("h", "a.txt")]),
    );
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    // The person's own symlink, pointing at the very file the hard link
    // names: a file index would match it, so only a regular file counts.
    std::os::unix::fs::symlink("a.txt", out.join("h")).unwrap();

    let run = extract(&archive, &out, &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("'h' (hard link to 'a.txt'): a file of yours is already there"),
        "{stderr}"
    );
    assert!(fs::symlink_metadata(out.join("h")).unwrap().is_symlink());

    fs::remove_file(out.join("h")).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        fs::metadata(out.join("h")).unwrap().ino(),
        fs::metadata(out.join("a.txt")).unwrap().ino()
    );
    assert_consumed(&archive);
}

/// A file with the target's exact bytes at a pending hard link's path is
/// the run's own copy on FAT32 and exFAT, and is left alone: re-making it
/// would change its inode, mode and modified time, and copy it again.
#[cfg(unix)]
#[test]
fn a_same_bytes_file_at_a_pending_hard_link_path_is_left_in_place() {
    use std::os::unix::fs::MetadataExt;

    let tmp = TempDir::new().unwrap();
    let archive = write(
        tmp.path(),
        "hard-copy.tar",
        tar_bytes(&[
            Tar::File("a.txt", b"same bytes\n"),
            Tar::HardLink("h", "a.txt"),
        ]),
    );
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    fs::write(out.join("h"), b"same bytes\n").unwrap();
    let before = fs::symlink_metadata(out.join("h")).unwrap();

    assert_ok(&extract(&archive, &out, &[]));
    let after = fs::symlink_metadata(out.join("h")).unwrap();
    assert_eq!(after.ino(), before.ino(), "the copy was re-made");
    assert_ne!(
        after.ino(),
        fs::metadata(out.join("a.txt")).unwrap().ino(),
        "the copy was turned into a hard link"
    );
    assert_consumed(&archive);
}

/// What Android's shared storage refuses, forced on so that a host without
/// those limits reaches the refusals. Each must stop the run before the
/// archive is touched, since the names and links only fail once it is gone.
#[cfg(unix)]
fn assert_refused_as_on_android(archive: &Path, why: &str) {
    let before = snapshot(archive);
    let out = archive.with_file_name("out");
    let a = archive.to_str().unwrap();
    let android = [("HATCHZIP_ANDROID_RULES", "1")];
    let check = hatchzip(&["check", a], &android);
    let run = extract(archive, &out, &android);
    for (what, o) in [("check", &check), ("extract", &run)] {
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{what} should refuse");
        assert!(stderr.contains(why), "{what}: {stderr}");
    }
    assert_unchanged(&before);
    assert!(!out.exists());
}

#[cfg(unix)]
#[test]
fn android_refuses_an_archive_with_a_symbolic_link() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[
        Tar::File("a.txt", b"a\n"),
        Tar::Symlink("one", "a.txt"),
        Tar::Symlink("two", "a.txt"),
    ]);
    let archive = write(tmp.path(), "links.tar", bytes);
    assert_refused_as_on_android(
        &archive,
        "Android's shared storage cannot hold symbolic links; this archive has 2",
    );
}

/// Names shared storage refuses come out under names it takes, from a tar
/// read entry by entry and from a compressed one read as a stream.
#[cfg(unix)]
#[test]
fn android_renames_names_its_storage_cannot_create() {
    for (name, safe) in [
        ("a:b.txt", "a\u{ff1a}b.txt"),
        ("what?.txt", "what\u{ff1f}.txt"),
        ("star*.txt", "star\u{ff0a}.txt"),
        ("q\"q.txt", "q\u{ff02}q.txt"),
        ("p|q.txt", "p\u{ff5c}q.txt"),
        ("dir./x.txt", "dir/x.txt"),
        ("end.", "end"),
    ] {
        for gz in [false, true] {
            let tmp = TempDir::new().unwrap();
            let bytes = tar_bytes(&[Tar::File(name, b"x\n")]);
            let (file, bytes) = match gz {
                false => ("names.tar", bytes),
                true => ("names.tar.gz", gzip(&bytes)),
            };
            let archive = write(tmp.path(), file, bytes);
            let out = tmp.path().join("out");
            assert_ok(&extract(&archive, &out, &[("HATCHZIP_ANDROID_RULES", "1")]));
            assert_eq!(fs::read(out.join(safe)).unwrap(), b"x\n", "{name} {file}");
            assert_consumed(&archive);
        }
    }
}

/// Samsung's `Download` folder makes one file of `Makefile` and `makefile`,
/// so Android counts every folder as one that may, and refuses the pair as
/// the desktop does on a folder not known to keep them apart. Without the
/// Android rules, Linux CI's ext4 keeps them apart and extracts both.
#[cfg(unix)]
#[test]
fn android_refuses_names_differing_only_in_case() {
    for (name, build) in case_builders() {
        if !matches!(name, "zip" | "tar") {
            continue;
        }
        eprintln!("{name}");
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &case_files());
        assert_refused_as_on_android(&archive, "is not known to keep such names apart");
    }
}

/// The Android rules refuse only the pair: an archive without one extracts
/// under them byte for byte.
#[cfg(unix)]
#[test]
fn android_extracts_names_that_do_not_differ_only_in_case() {
    let mut files = case_files();
    files.remove("game/makefile");
    for build in [
        |d: &Path, f: &Files| zip_of(d, "plain.zip", f),
        |d: &Path, f: &Files| tar_of(d, "plain.tar", f),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[("HATCHZIP_ANDROID_RULES", "1")]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// The same archives extract where nothing is forced.
#[cfg(unix)]
#[test]
fn the_android_rules_apply_only_when_forced() {
    let tmp = TempDir::new().unwrap();
    let bytes = tar_bytes(&[Tar::File("a:b.txt", b"a\n"), Tar::Symlink("one", "a:b.txt")]);
    let archive = write(tmp.path(), "plain.tar", bytes);
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    assert!(run.status.success(), "{run:?}");
    assert_eq!(fs::read(out.join("a:b.txt")).unwrap(), b"a\n");
}

/// A newline in an entry name is shown escaped in a refusal, so the message
/// stays on one line and the rest of the name can't pass for other text.
/// Windows refuses such a name for its own reason.
#[cfg(unix)]
#[test]
fn refusals_show_a_newline_in_a_name_escaped() {
    let tmp = TempDir::new().unwrap();
    let dup_tar = tar_bytes(&[Tar::File("a\nb.txt", b"1"), Tar::File("a\nb.txt", b"2")]);
    let case_tar = tar_bytes(&[Tar::File("A\nx.txt", b"1"), Tar::File("a\nx.txt", b"2")]);
    let mut z = ZipWriter::new(Cursor::new(Vec::new()));
    for name in ["a\nb.txt", "a\nx.txt"] {
        z.start_file(name, stored()).unwrap();
        z.write_all(b"x").unwrap();
    }
    let mut dup_zip = z.finish().unwrap().into_inner();
    for i in 0..dup_zip.len() - 7 {
        if &dup_zip[i..i + 7] == b"a\nx.txt" {
            dup_zip[i..i + 7].copy_from_slice(b"a\nb.txt");
        }
    }
    let dup = "'a\\nb.txt' appears more than once in the archive";
    let ignore_case = [("HATCHZIP_IGNORE_CASE", "1")];
    for (name, bytes, env, says) in [
        ("dup.tar", dup_tar, &[][..], dup),
        ("dup.zip", dup_zip, &[][..], dup),
        (
            "case.tar",
            case_tar,
            &ignore_case[..],
            "'A\\nx.txt' and 'a\\nx.txt' differ only in case",
        ),
    ] {
        let archive = write(tmp.path(), name, bytes);
        let run = hatchzip(&["check", archive.to_str().unwrap()], env);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{name}: {stderr}");
        assert!(stderr.lines().any(|l| l.contains(says)), "{name}: {stderr}");
    }
}

fn pending_merge_link(dir: &Path, soft: bool) -> (PathBuf, PathBuf) {
    let data = linked_bytes();
    let link = if soft {
        Tar::Symlink("h", "a.bin")
    } else {
        Tar::HardLink("h", "a.bin")
    };
    let archive = write(
        dir,
        "links.tar",
        tar_bytes(&[Tar::File("a.bin", &data), link]),
    );
    let next = zip_of(dir, "next.zip", &sample_files());
    let out = dir.join("out");
    let run = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            next.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "-y",
            "--keep-free",
            "0",
        ],
        &[("HATCHZIP_CRASH_AT", "after-journal")],
    );
    assert!(aborted(&run), "{run:?}");
    assert!(out.join("a.bin").is_file());
    (archive, out)
}

#[test]
fn merge_links_preserve_an_unrelated_copy_prefix() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = pending_merge_link(tmp.path(), false);
    let part = out.join("h.hatchzip-part");
    fs::write(&part, &linked_bytes()[..70_000]).unwrap();
    let witness = tmp.path().join("witness");
    fs::hard_link(&part, &witness).unwrap();
    let copy = [("HATCHZIP_NO_HARD_LINKS", "1")];
    let run = extract(&archive, &out, &copy);
    assert!(part.exists());
    assert!(!run.status.success());
    fs::rename(part, tmp.path().join("kept")).unwrap();
    assert_ok(&extract(&archive, &out, &copy));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
}

#[test]
fn merge_links_preserve_an_empty_destination() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = pending_merge_link(tmp.path(), false);
    let part = out.join("h.hatchzip-part");
    fs::write(&part, linked_bytes()).unwrap();
    fs::write(out.join("h"), []).unwrap();
    let run = extract(&archive, &out, &[("HATCHZIP_NO_HARD_LINKS", "1")]);
    assert_eq!(fs::metadata(out.join("h")).unwrap().len(), 0);
    assert!(!run.status.success());
    assert!(part.exists());
    fs::rename(part, tmp.path().join("kept")).unwrap();
    fs::rename(out.join("h"), tmp.path().join("empty")).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
}

#[cfg(unix)]
#[test]
fn merge_links_preserve_an_independent_matching_symlink() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let tmp = TempDir::new().unwrap();
    let (archive, out) = pending_merge_link(tmp.path(), true);
    let path = out.join("h");
    symlink("a.bin", &path).unwrap();
    fs::hard_link(&path, tmp.path().join("witness")).unwrap();
    let before = fs::symlink_metadata(&path).unwrap();
    let run = extract(&archive, &out, &[]);
    assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), before.ino());
    assert!(!run.status.success());
    fs::rename(&path, tmp.path().join("mine")).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read_link(path).unwrap(), Path::new("a.bin"));
}

#[test]
fn merge_links_reuse_only_recorded_links() {
    for soft in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (archive, out) = pending_merge_link(tmp.path(), soft);
        let failed = extract(&archive, &out, &[("HATCHZIP_FAIL_LINK_FLUSH", "1")]);
        assert!(!failed.status.success());
        assert_ok(&extract(&archive, &out, &[]));
        assert!(fs::symlink_metadata(out.join("h")).is_ok());
    }
}

#[test]
fn merge_links_resume_a_recorded_copy_and_refuse_a_substitute() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = pending_merge_link(tmp.path(), false);
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_NO_HARD_LINKS", "1"),
            ("HATCHZIP_CRASH_AT", "merge-link-copy"),
        ],
    );
    assert!(aborted(&crashed), "{crashed:?}");
    let part = out.join("h.hatchzip-part");
    let saved = tmp.path().join("saved");
    fs::rename(&part, &saved).unwrap();
    fs::write(&part, &linked_bytes()[..70000]).unwrap();
    assert!(!extract(&archive, &out, &[]).status.success());
    assert_eq!(fs::read(&part).unwrap(), &linked_bytes()[..70000]);
    fs::rename(&part, tmp.path().join("foreign")).unwrap();
    fs::rename(saved, part).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
}

#[test]
fn merge_links_resume_before_identity_save() {
    for (soft, fallback) in [(false, "0"), (true, "0"), (false, "1")] {
        let tmp = TempDir::new().unwrap();
        let (archive, out) = pending_merge_link(tmp.path(), soft);
        let mut env = vec![("HATCHZIP_CRASH_AT", "merge-link-created")];
        if fallback == "1" {
            env.push(("HATCHZIP_NO_HARD_LINKS", fallback));
        }
        let crashed = extract(&archive, &out, &env);
        assert!(aborted(&crashed), "{crashed:?}");
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
        if soft && cfg!(not(unix)) {
            assert_eq!(fs::read(out.join("h")).unwrap(), b"a.bin");
        } else {
            assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
        }
    }
}

#[test]
fn merge_recovery_publishes_links_when_the_saved_original_is_moved() {
    for point in ["after-set-aside", "merge-link-created"] {
        for (soft, fallback) in [(true, false), (false, false), (false, true)] {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let out = dir.join("out");
            fs::create_dir(&out).unwrap();
            fs::write(out.join("h"), b"original").unwrap();
            let link = if soft {
                Tar::Symlink("h", "a.bin")
            } else {
                Tar::HardLink("h", "a.bin")
            };
            let a = write(
                dir,
                "links.tar",
                tar_bytes(&[Tar::File("a.bin", b"target"), link]),
            );
            let b = zip_of(
                dir,
                "next.zip",
                &Files::from([("next".into(), b"next".to_vec())]),
            );
            let args = [
                "extract",
                a.to_str().unwrap(),
                b.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
                "--keep-both",
                "-y",
                "--keep-free",
                "0",
            ];
            let mut env = Vec::new();
            if fallback {
                env.push(("HATCHZIP_NO_HARD_LINKS", "1"));
            }
            env.push(("HATCHZIP_CRASH_AT", point));
            let run = hatchzip(&args, &env);
            assert!(aborted(&run), "{run:?}");
            let saved = dir.join("saved");
            fs::rename(out.join(".hatchzip-replaced/h"), &saved).unwrap();
            env.pop();
            assert_ok(&hatchzip(&args, &env));
            assert_eq!(fs::read(&saved).unwrap(), b"original");
            let want = if soft && cfg!(not(unix)) {
                &b"a.bin"[..]
            } else {
                &b"target"[..]
            };
            assert_eq!(fs::read(out.join("h")).unwrap(), want);
            assert_eq!(fs::read(out.join("a.bin")).unwrap(), b"target");
            assert_eq!(fs::read(out.join("next")).unwrap(), b"next");
            assert!(out.join(EMPTY_DIR).is_dir());
            assert_eq!(fs::read_dir(&out).unwrap().count(), 4);
            assert_consumed(&a);
            assert_consumed(&b);
        }
    }
}

#[test]
fn merge_recovery_publishes_a_read_only_fallback_copy() {
    let tmp = TempDir::new().unwrap();
    let (archive, out) = pending_merge_link(tmp.path(), false);
    let target = out.join("a.bin");
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&target, permissions).unwrap();
    let run = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_NO_HARD_LINKS", "1"),
            ("HATCHZIP_CRASH_AT", "merge-link-copy"),
        ],
    );
    assert!(aborted(&run), "{run:?}");
    assert_ok(&extract(&archive, &out, &[]));
    let link = out.join("h");
    assert_eq!(fs::read(&link).unwrap(), linked_bytes());
    assert!(fs::metadata(link).unwrap().permissions().readonly());
    assert!(!out.join("h.hatchzip-part").exists());
}

#[cfg(unix)]
#[test]
fn merge_resume_accepts_a_complete_copy_without_owner_write() {
    use std::os::unix::fs::PermissionsExt;
    for mode in [0o464, 0o446] {
        let tmp = TempDir::new().unwrap();
        let (archive, out) = pending_merge_link(tmp.path(), false);
        fs::set_permissions(out.join("a.bin"), fs::Permissions::from_mode(mode)).unwrap();
        let run = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_NO_HARD_LINKS", "1"),
                ("HATCHZIP_CRASH_AT", "merge-link-copy"),
            ],
        );
        assert!(aborted(&run));
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(fs::read(out.join("h")).unwrap(), linked_bytes());
        assert_eq!(
            fs::metadata(out.join("h")).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
}
