//! `extract -`: a tar, compressed or not, read from standard input. Nothing
//! is stored or journaled, a rerun keeps whatever is already in the output
//! folder, and formats with their index at the end are refused.

mod common;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::*;
use tempfile::TempDir;

fn pipe(bytes: &[u8], out: &Path, more: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
    cmd.args([
        "extract",
        "-",
        "-o",
        out.to_str().unwrap(),
        "--keep-free",
        "0",
    ])
    .args(more)
    .env("HATCHZIP_STATE_DIR", state_dir())
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let bytes = bytes.to_vec();
    // A run that stops early closes the pipe; that is its answer.
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    output
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn part_files(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() && !p.is_symlink() {
                found.extend(part_files(&p));
            } else if p.to_string_lossy().ends_with(".hatchzip-pipe") {
                found.push(p.to_string_lossy().into_owned());
            }
        }
    }
    found
}

fn compressed(kind: &str, files: &Files) -> Vec<u8> {
    let tmp = TempDir::new().unwrap();
    let path = match kind {
        "tar" => tar_of(tmp.path(), "a.tar", files),
        "tar.gz" => targz_of(tmp.path(), "a.tar.gz", files),
        "tar.xz" => tarxz_of(tmp.path(), "a.tar.xz", files),
        "tar.zst" => tarzst_of(tmp.path(), "a.tar.zst", files),
        _ => unreachable!(),
    };
    fs::read(path).unwrap()
}

#[test]
fn every_tar_format_extracts_from_a_pipe() {
    let files = sample_files();
    for kind in ["tar", "tar.gz", "tar.xz", "tar.zst"] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(&compressed(kind, &files), &out, &[], &[]);
        assert_ok(&run);
        assert_tree(&out, &files);
        assert!(part_files(&out).is_empty(), "{kind}");
        assert!(
            stdout(&run).contains(&format!("from a {kind} on standard input")),
            "{}",
            stdout(&run)
        );
    }
}

#[test]
fn a_rerun_keeps_every_file_already_there() {
    let files = sample_files();
    let bytes = compressed("tar.gz", &files);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    assert_ok(&pipe(&bytes, &out, &[], &[]));
    // The person's own change to one file, and a file the first run never
    // got to.
    let mine = out.join("game/config/settings.ini");
    fs::write(&mine, b"mine").unwrap();
    fs::remove_file(out.join("game/data/small.pak")).unwrap();

    let again = pipe(&bytes, &out, &[], &[]);
    assert_ok(&again);
    assert_eq!(fs::read(&mine).unwrap(), b"mine");
    assert_eq!(
        fs::read(out.join("game/data/small.pak")).unwrap(),
        files["game/data/small.pak"]
    );
    let said = stdout(&again);
    assert!(said.contains("Extracted 1 file"), "{said}");
    assert!(said.contains("were kept as they were"), "{said}");
    assert!(said.contains("game/config/settings.ini"), "{said}");
}

#[test]
fn a_leftover_part_file_is_replaced() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let part = out.join("game/data/big.pak.hatchzip-pipe");
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    fs::write(&part, b"half of it").unwrap();
    assert_ok(&pipe(&compressed("tar", &files), &out, &[], &[]));
    assert_tree(&out, &files);
    assert!(!part.exists());
}

#[test]
fn a_cut_stream_exits_4_and_keeps_the_whole_files() {
    let files = sample_files();
    let tar = tar_bytes_of(&files);
    // The first entries are the folder and game/config/settings.ini; cut
    // inside big.pak's data, then right before the end marker, where a tar
    // that was cut between two entries looks whole but for the marker.
    for cut in [400_000, tar.len() - 1024] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(&tar[..cut], &out, &[], &[]);
        assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
        assert!(stderr(&run).contains("cut off"), "{}", stderr(&run));
        assert_eq!(
            fs::read(out.join("game/config/settings.ini")).unwrap(),
            files["game/config/settings.ini"]
        );
        assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
    }
    // A compressed stream cut short.
    let gz = compressed("tar.gz", &files);
    let tmp = TempDir::new().unwrap();
    let run = pipe(&gz[..gz.len() - 20], &tmp.path().join("out"), &[], &[]);
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
}

#[test]
fn zip_and_7z_are_refused_with_nothing_written() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let zip = fs::read(zip_of(tmp.path(), "a.zip", &files)).unwrap();
    let sevenz = fs::read(sevenz_of(tmp.path(), "a.7z", &files, true)).unwrap();
    for (bytes, name) in [(zip, "ZIP"), (sevenz, "7z")] {
        let out = tmp.path().join(format!("out-{name}"));
        let run = pipe(&bytes, &out, &[], &[]);
        assert_eq!(run.status.code(), Some(1));
        let said = stderr(&run);
        assert!(said.contains(&format!("a {name} archive")), "{said}");
        assert!(said.contains("Save it to a file first"), "{said}");
        assert!(!out.exists(), "nothing may be written for a refused {name}");
    }
}

#[test]
fn a_file_that_does_not_fit_stops_with_status_3() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(
        &compressed("tar", &files),
        &out,
        &[],
        // settings.ini (180 kB) fits, big.pak (3 MB) does not.
        &[("HATCHZIP_FREE", "1000000")],
    );
    assert_eq!(run.status.code(), Some(3), "{}", stderr(&run));
    let said = stderr(&run);
    assert!(said.contains("big.pak"), "{said}");
    assert!(!out.join("game/data/big.pak").exists());
    assert!(part_files(&out).is_empty());
}

#[test]
fn options_that_need_a_file_are_refused() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    for flag in [
        &["--replace"][..],
        &["--keep-archive"],
        &["--only", "x"],
        &["--password-stdin"],
    ] {
        let run = pipe(b"", &out, flag, &[]);
        assert_eq!(run.status.code(), Some(2), "{flag:?}: {}", stderr(&run));
    }
    assert!(!out.exists());
}

#[test]
fn a_name_hatchzip_writes_under_is_refused() {
    let mut files = Files::new();
    files.insert("x.hatchzip-pipe".into(), b"planted".to_vec());
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(&compressed("tar", &files), &out, &[], &[]);
    assert_eq!(run.status.code(), Some(1));
    assert!(stderr(&run).contains(".hatchzip-pipe"), "{}", stderr(&run));
    assert!(!out.join("x.hatchzip-pipe").exists());
}
