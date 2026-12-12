//! Every exit status the command documents, produced by the real binary on
//! small archives made here, and checked by number. The list in `--help` is
//! checked against the `EXIT_*` constants, so the two can't drift apart.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use std::process::Output;

use common::*;
use tempfile::TempDir;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::{AesMode, CompressionMethod};

const CLI_SOURCE: &str = include_str!("../src/cli.rs");

/// The `EXIT_*` constants of `src/cli.rs`, as name and value.
fn exit_constants() -> Vec<(String, u8)> {
    CLI_SOURCE
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("pub const EXIT_")?;
            let (name, value) = rest.split_once(": u8 = ")?;
            let value = value.trim_end_matches(';').parse().ok()?;
            Some((format!("EXIT_{name}"), value))
        })
        .collect()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn code(out: &Output) -> Option<i32> {
    out.status.code()
}

/// The `Exit status:` block of `--help`, one `(code, meaning)` per entry.
fn documented() -> Vec<(i32, String)> {
    let help = hatchzip(&["--help"], &[]);
    assert_ok(&help);
    let help = String::from_utf8(help.stdout).unwrap();
    let block = help
        .split_once("Exit status:\n")
        .unwrap_or_else(|| panic!("--help has no exit status list:\n{help}"))
        .1;
    block
        .lines()
        .take_while(|l| l.starts_with("  "))
        .filter_map(|l| {
            let (num, meaning) = l.trim_start().split_once(' ')?;
            Some((num.parse().ok()?, meaning.trim().to_string()))
        })
        .collect()
}

#[test]
fn help_lists_every_exit_constant() {
    let constants = exit_constants();
    assert_eq!(
        constants.len(),
        6,
        "the EXIT_* constants changed; update this suite: {constants:?}"
    );
    let codes: Vec<i32> = documented().iter().map(|(c, _)| *c).collect();
    for (name, value) in &constants {
        assert!(
            codes.contains(&i32::from(*value)),
            "{name} = {value} is not in the exit status list of --help: {codes:?}"
        );
    }
    // 0 is success and 2 is clap's status for a bad command line; neither
    // has a constant.
    let mut expected: Vec<i32> = constants.iter().map(|(_, v)| i32::from(*v)).collect();
    expected.extend([0, 2]);
    expected.sort();
    let mut listed = codes.clone();
    listed.sort();
    assert_eq!(listed, expected, "--help lists a status no constant has");
}

#[test]
fn exit_0_on_success() {
    let tmp = TempDir::new().unwrap();
    let mut files = Files::new();
    files.insert("a.txt".into(), b"hello\n".to_vec());
    let archive = zip_of(tmp.path(), "ok.zip", &files);
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    assert_eq!(code(&run), Some(0), "{}", text(&run));
    assert_tree(&out, &files);
}

#[test]
fn exit_1_for_a_missing_archive() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("nothing-here.zip");
    let run = hatchzip(&["check", missing.to_str().unwrap()], &[]);
    assert_eq!(code(&run), Some(1), "{}", text(&run));
}

#[test]
fn exit_1_for_a_file_that_is_no_archive() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("notes.zip");
    fs::write(&file, b"this is not an archive at all\n".repeat(10)).unwrap();
    let before = fs::read(&file).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&file, &out, &[]);
    assert_eq!(code(&run), Some(1), "{}", text(&run));
    assert_eq!(
        fs::read(&file).unwrap(),
        before,
        "a refused file is untouched"
    );
}

#[test]
fn exit_1_for_a_folder() {
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("src");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("a.txt"), b"keep me").unwrap();
    let f = folder.to_str().unwrap();
    for args in [&["check", f][..], &["extract", f, "--keep-free", "0", "-y"]] {
        let run = hatchzip(args, &[]);
        assert_eq!(code(&run), Some(1), "{args:?}: {}", text(&run));
    }
    assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"keep me");
}

#[test]
fn exit_2_for_a_bad_flag() {
    let run = hatchzip(&["extract", "x.zip", "--no-such-flag"], &[]);
    assert_eq!(code(&run), Some(2), "{}", text(&run));
    let run = hatchzip(&["extract"], &[]);
    assert_eq!(code(&run), Some(2), "{}", text(&run));
}

#[test]
fn exit_3_for_a_keep_free_too_large_to_fit() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "big.zip", &sample_files());
    let before = fs::read(&archive).unwrap();
    let a = archive.to_str().unwrap();
    let out = tmp.path().join("out");
    let o = out.to_str().unwrap();

    let check = hatchzip(&["check", a, "--keep-free", "900TB"], &[]);
    assert_eq!(code(&check), Some(3), "{}", text(&check));
    let run = hatchzip(&["extract", a, "-o", o, "--keep-free", "900TB", "-y"], &[]);
    assert_eq!(code(&run), Some(3), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), before, "not modified");
}

/// A ZIP whose one stored entry has a byte flipped: it still reads, and its
/// checksum no longer matches.
fn damaged_zip(dir: &Path) -> std::path::PathBuf {
    let data = noise(200_000, 7);
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("a-first.txt", SimpleFileOptions::default())
        .unwrap();
    w.write_all(b"first\n").unwrap();
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    w.start_file("stored.bin", stored).unwrap();
    w.write_all(&data).unwrap();
    w.start_file("z-last.txt", SimpleFileOptions::default())
        .unwrap();
    w.write_all(b"last\n").unwrap();
    let mut zip = w.finish().unwrap().into_inner();

    let (start, len) = {
        let mut archive = zip::ZipArchive::new(Cursor::new(&zip[..])).unwrap();
        let entry = archive.by_name("stored.bin").unwrap();
        (
            entry.data_start().unwrap() as usize,
            entry.compressed_size() as usize,
        )
    };
    assert_eq!(len, data.len());
    zip[start + len / 2] ^= 0x55;
    let path = dir.join("damaged.zip");
    fs::write(&path, &zip).unwrap();
    path
}

#[test]
fn exit_4_for_a_damaged_archive() {
    let tmp = TempDir::new().unwrap();
    let archive = damaged_zip(tmp.path());
    let before = fs::read(&archive).unwrap();
    let run = hatchzip(&["test", archive.to_str().unwrap()], &[]);
    assert_eq!(code(&run), Some(4), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), before, "test changes nothing");
}

#[test]
fn exit_4_for_an_empty_archive() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("empty.zip");
    fs::write(&archive, b"").unwrap();
    let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert_eq!(code(&check), Some(4), "{}", text(&check));
    let run = extract(&archive, &tmp.path().join("out"), &[]);
    assert_eq!(code(&run), Some(4), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), b"", "not modified");
}

#[test]
fn exit_5_for_a_wrong_password() {
    let tmp = TempDir::new().unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().with_aes_encryption(AesMode::Aes256, "right one");
    zip.start_file("secret.txt", opts).unwrap();
    zip.write_all(&b"secret\n".repeat(100)).unwrap();
    let archive = tmp.path().join("locked.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();
    let before = fs::read(&archive).unwrap();
    let (a, out) = (archive.to_str().unwrap(), tmp.path().join("out"));
    let o = out.to_str().unwrap();

    let args = ["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    let wrong = hatchzip(&[&args[..], &["--password", "not it"]].concat(), &[]);
    assert_eq!(code(&wrong), Some(5), "{}", text(&wrong));
    // No password at all, and no terminal to ask on.
    let none = hatchzip(&args, &[]);
    assert_eq!(code(&none), Some(5), "{}", text(&none));
    assert_eq!(fs::read(&archive).unwrap(), before, "not modified");
}

#[test]
fn exit_6_for_skip_damaged_on_a_damaged_zip() {
    // The build folder, not /tmp: going past damage needs a read past the
    // system's cache, which HatchZip won't count on over an overlay mount.
    let tmp = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let archive = damaged_zip(tmp.path());
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--skip-damaged",
        ],
        &[],
    );
    assert_eq!(code(&run), Some(6), "{}", text(&run));
    assert!(out.join("stored.bin.damaged").exists());
    assert_eq!(fs::read(out.join("z-last.txt")).unwrap(), b"last\n");
}

/// Ctrl+C on a run that is waiting for space: it is stopped while waiting,
/// so the test doesn't race the extraction.
#[cfg(unix)]
#[test]
fn exit_130_when_paused_with_ctrl_c() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};

    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = zip_of(tmp.path(), "game.zip", &files);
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
    assert!(aborted(&crashed), "{}", text(&crashed));

    let free = tmp.path().join("free");
    fs::write(&free, "1000").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
        .args([
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--wait-for-space=1h",
        ])
        .env("HATCHZIP_STATE_DIR", state_dir())
        .env("HATCHZIP_FREE_FILE", &free)
        .env("HATCHZIP_WAIT_POLL_MS", "100")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut said = String::new();
    loop {
        let mut line = String::new();
        let n = err.read_line(&mut line).unwrap();
        assert!(n > 0, "the run ended without waiting: {said}");
        said.push_str(&line);
        if line.contains("Waiting for") {
            break;
        }
    }
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    err.read_to_string(&mut said).unwrap();
    let done = child.wait_with_output().unwrap();
    assert_eq!(code(&done), Some(130), "{said}");

    // Paused, not lost: the same command finishes it.
    fs::write(&free, "1000000000000").unwrap();
    let rest = extract(
        &archive,
        &out,
        &[("HATCHZIP_FREE_FILE", free.to_str().unwrap())],
    );
    assert_ok(&rest);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}
