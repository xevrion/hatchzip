//! The archive's download mark (its `Zone.Identifier` stream) is copied to
//! every file extracted from it, as Explorer and 7-Zip do, so Windows still
//! knows where a program that came out of a downloaded archive is from.
//! Only Windows has the stream.
#![cfg(windows)]

mod common;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

const MARK: &[u8] =
    b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://downloads.example.com/game.zip\r\n";

fn stream(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(":Zone.Identifier");
    name.into()
}

fn mark(path: &Path) {
    fs::write(stream(path), MARK).unwrap();
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            all.extend(files_in(&p));
        } else {
            all.push(p);
        }
    }
    all
}

/// Every file under `out` carries the mark, and has the same modified time
/// as in `plain`, the same archive extracted without a mark, begun at
/// `started`: writing the stream must not move the time the archive gave
/// the file. An entry with no time of its own (the 7z writer records none)
/// gets the time it was written, which differs between the two runs.
fn assert_marked(out: &Path, plain: &Path, started: std::time::SystemTime) {
    let files = files_in(out);
    assert!(!files.is_empty());
    for file in files {
        let got = fs::read(stream(&file))
            .unwrap_or_else(|e| panic!("{} has no download mark: {e}", file.display()));
        assert_eq!(got, MARK, "{}", file.display());
        let twin = plain.join(file.strip_prefix(out).unwrap());
        let given = fs::metadata(&twin).unwrap().modified().unwrap();
        if given >= started {
            continue;
        }
        assert_eq!(
            fs::metadata(&file).unwrap().modified().unwrap(),
            given,
            "{} lost its modified time",
            file.display()
        );
    }
}

/// Extracts the archive `build` makes once unmarked into `plain` and once,
/// a byte for byte copy, marked, with `extra` arguments and `env`, and
/// checks the marked output.
fn check(build: impl Fn(&Path) -> PathBuf, extra: &[&str], env: &[(&str, &str)]) {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    let unmarked = build(&a);
    fs::create_dir_all(&b).unwrap();
    for volume in files_in(&a) {
        fs::copy(&volume, b.join(volume.file_name().unwrap())).unwrap();
    }
    let archive = b.join(unmarked.file_name().unwrap());
    mark(&archive);

    let plain = tmp.path().join("plain");
    let started = std::time::SystemTime::now();
    assert_ok(&run(&unmarked, &plain, extra, env));
    for f in files_in(&plain) {
        assert!(fs::metadata(stream(&f)).is_err(), "{}", f.display());
    }

    let out = tmp.path().join("out");
    assert_ok(&run(&archive, &out, extra, env));
    assert_tree(&out, &sample_files());
    assert_marked(&out, &plain, started);
    assert!(!archive.exists());
}

fn run(archive: &Path, out: &Path, extra: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn in_dir(dir: &Path) -> &Path {
    fs::create_dir_all(dir).unwrap();
    dir
}

/// What salvage writes itself, the list of the entries it lost.
const LOST_LIST: &str = "hatchzip-damaged-entries.txt";

#[test]
fn zip_entries_get_the_mark() {
    check(|d| zip_of(in_dir(d), "a.zip", &sample_files()), &[], &[]);
}

#[test]
fn solid_7z_files_get_the_mark_on_writer_threads_too() {
    let build = |d: &Path| sevenz_of(in_dir(d), "a.7z", &sample_files(), true);
    check(build, &[], &[]);
    check(build, &["--writers", "2"], &[]);
}

#[test]
fn a_compressed_tar_gets_the_mark() {
    let build = |d: &Path| targz_of(in_dir(d), "a.tar.gz", &sample_files());
    check(build, &[], &[]);
    check(build, &["--writers", "2"], &[]);
}

#[test]
fn a_split_set_takes_the_first_volume_mark() {
    check(
        |d| split_up(&sevenz_of(in_dir(d), "a.7z", &sample_files(), false), 3),
        &[],
        &[],
    );
}

/// A run killed after a commit and after the files of a batch are written,
/// then resumed: the files of both runs carry the mark.
#[test]
fn a_resumed_run_marks_every_file() {
    let files = sample_files();
    for point in ["after-extract", "after-journal"] {
        for after in ["0", "5"] {
            let tmp = TempDir::new().unwrap();
            let archive = zip_of(tmp.path(), "a.zip", &files);
            mark(&archive);
            let out = tmp.path().join("out");
            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", after),
                ],
            );
            assert!(aborted(&crashed), "{point}#{after} should have crashed");
            assert_ok(&extract(&archive, &out, &[]));
            assert_tree(&out, &files);
            assert_consumed(&archive);
            for f in files_in(&out) {
                assert_eq!(fs::read(stream(&f)).unwrap(), MARK, "{point}#{after}");
            }
        }
    }
}

/// A large entry streamed while its archive bytes are freed, killed after
/// a resume point and finished by the next run from its part file.
#[test]
fn a_streamed_entry_resumed_from_its_point_gets_the_mark() {
    let mut files = sample_files();
    files.insert("game/data/huge.bin".into(), noise(24_000_000, 9));
    let tmp = TempDir::new().unwrap();
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (n, data) in &files {
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .large_file(data.len() > 10_000_000);
        w.start_file(n, opts).unwrap();
        w.write_all(data).unwrap();
    }
    let archive = tmp.path().join("a.zip");
    fs::write(&archive, w.finish().unwrap().into_inner()).unwrap();
    mark(&archive);
    let out = tmp.path().join("out");
    let env = [
        ("HATCHZIP_STREAM_STEP", "2097152"),
        ("HATCHZIP_BATCH_ENTRIES", "1"),
    ];
    let crashed = extract(
        &archive,
        &out,
        &[
            env[0],
            env[1],
            ("HATCHZIP_CRASH_AT", "stream-after-journal"),
            ("HATCHZIP_CRASH_AFTER", "3"),
        ],
    );
    assert!(aborted(&crashed));
    assert_ok(&extract(&archive, &out, &env));
    assert_tree(&out, &files);
    for f in files_in(&out) {
        assert_eq!(fs::read(stream(&f)).unwrap(), MARK, "{}", f.display());
    }
}

/// `--nested` extracts the archives that came out of the first one, which
/// carry its mark, so their files get it too.
#[test]
fn nested_archives_pass_the_mark_on() {
    let mut inner = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    inner
        .start_file("setup.exe", SimpleFileOptions::default())
        .unwrap();
    inner.write_all(b"MZ not really").unwrap();
    let inner = inner.finish().unwrap().into_inner();
    let mut outer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    outer
        .start_file("tools.zip", SimpleFileOptions::default())
        .unwrap();
    outer.write_all(&inner).unwrap();
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("outer.zip");
    fs::write(&archive, outer.finish().unwrap().into_inner()).unwrap();
    mark(&archive);
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    assert_ok(&hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--nested",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    ));
    let files = files_in(&out);
    assert!(files.iter().any(|f| f.ends_with("setup.exe")), "{files:?}");
    for f in files {
        assert_eq!(fs::read(stream(&f)).unwrap(), MARK, "{}", f.display());
    }
}

/// Salvage reads a ZIP whose download stopped before its end.
#[test]
fn salvaged_files_get_the_mark() {
    let tmp = TempDir::new().unwrap();
    let whole = fs::read(zip_of(tmp.path(), "whole.zip", &sample_files())).unwrap();
    let archive = tmp.path().join("cut.zip");
    fs::write(&archive, &whole[..whole.len() * 2 / 3]).unwrap();
    mark(&archive);
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let _ = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--salvage"],
        &[],
    );
    let files: Vec<_> = files_in(&out)
        .into_iter()
        .filter(|f| !f.ends_with(LOST_LIST))
        .collect();
    assert!(!files.is_empty());
    for f in files {
        assert_eq!(fs::read(stream(&f)).unwrap(), MARK, "{}", f.display());
    }
}

/// A mark that can't be written, as on a share whose file system refuses
/// streams with an error of its own, is skipped: every file still comes
/// out, without it, and the run warns once.
#[test]
fn a_mark_that_cannot_be_written_is_skipped_with_one_warning() {
    for (build, name, extra) in [
        (
            zip_of as fn(&Path, &str, &Files) -> PathBuf,
            "a.zip",
            &[][..],
        ),
        (
            |d: &Path, n: &str, f: &Files| sevenz_of(d, n, f, true),
            "a.7z",
            &["--writers", "2"][..],
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), name, &sample_files());
        mark(&archive);
        let out = tmp.path().join("out");
        let ran = run(&archive, &out, extra, &[("HATCHZIP_MARK_FAIL", "write")]);
        assert_ok(&ran);
        assert_tree(&out, &sample_files());
        assert_consumed(&archive);
        for f in files_in(&out) {
            assert!(fs::metadata(stream(&f)).is_err(), "{}", f.display());
        }
        let stderr = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(stderr.matches("download mark").count(), 1, "{stderr}");
        assert!(stderr.contains("could not be given to"), "{stderr}");
    }
}

/// A mark that can't be read leaves the files unmarked and the run warns;
/// it never stops the extraction.
#[test]
fn a_mark_that_cannot_be_read_is_skipped_with_a_warning() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "a.zip", &sample_files());
    mark(&archive);
    let out = tmp.path().join("out");
    let ran = run(&archive, &out, &[], &[("HATCHZIP_MARK_FAIL", "read")]);
    assert_ok(&ran);
    assert_tree(&out, &sample_files());
    for f in files_in(&out) {
        assert!(fs::metadata(stream(&f)).is_err(), "{}", f.display());
    }
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(stderr.contains("could not be read"), "{stderr}");
}

/// A mark far larger than a browser writes is not copied as it is; the
/// files get the Internet zone alone, so Windows still asks first.
#[test]
fn an_oversized_mark_becomes_the_internet_zone() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "a.zip", &sample_files());
    let mut huge = b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.com/".to_vec();
    huge.extend(std::iter::repeat_n(b'a', 20_000));
    fs::write(stream(&archive), &huge).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&run(&archive, &out, &[], &[]));
    for f in files_in(&out) {
        assert_eq!(
            fs::read(stream(&f)).unwrap(),
            b"[ZoneTransfer]\r\nZoneId=3\r\n",
            "{}",
            f.display()
        );
    }
}
