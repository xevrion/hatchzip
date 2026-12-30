//! Several archives in one command: extracted one after another, each
//! checked just before it starts, and the first one that fails stops the
//! run with a summary and its exit status.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn arg(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// `a.zip`, `b.tar` and `c.tar.gz`, each extracting to a folder named
/// after it.
fn three(dir: &Path, files: &Files) -> [PathBuf; 3] {
    [
        zip_of(dir, "a.zip", files),
        tar_of(dir, "b.tar", files),
        targz_of(dir, "c.tar.gz", files),
    ]
}

/// Flips a byte inside `name`'s data, so the archive fails its checksum.
/// Only for ZIP: tar has no checksum over data.
fn damage(archive: &Path, files: &Files, name: &str) {
    let mut bytes = fs::read(archive).unwrap();
    let needle = &files[name][5000..5032];
    let at = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("stored data to damage");
    bytes[at] ^= 0xFF;
    fs::write(archive, bytes).unwrap();
}

#[test]
fn extracts_several_archives_one_after_another() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let [a, b, c] = three(tmp.path(), &files);

    let run = hatchzip(
        &[
            "extract",
            arg(&a),
            arg(&b),
            arg(&c),
            "--keep-free",
            "0",
            "-y",
        ],
        &[],
    );
    assert_ok(&run);
    let out = text(&run);
    assert!(out.contains("Archive 1 of 3:"), "{out}");
    assert!(out.contains("Archive 3 of 3:"), "{out}");
    assert!(out.contains("All 3 archives extracted."), "{out}");
    for (archive, folder) in [(&a, "a"), (&b, "b"), (&c, "c")] {
        assert_tree(&tmp.path().join(folder), &files);
        assert_consumed(archive);
    }
}

#[test]
fn several_archives_can_all_be_kept() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archives = three(tmp.path(), &files);
    let before: Vec<_> = archives.iter().map(|a| snapshot(a)).collect();
    let mut args = vec!["extract", "--keep-archive", "--keep-free", "0"];
    args.extend(archives.iter().map(|a| arg(a)));

    assert_ok(&hatchzip(&args, &[]));
    for (archive, folder) in archives.iter().zip(["a", "b", "c"]) {
        assert_tree(&tmp.path().join(folder), &files);
        assert_no_side_files(archive);
    }
    for b in &before {
        assert_unchanged(b);
    }
}

/// Refused before anything is extracted: the second archive is damaged,
/// and --verify-first finds it before it is touched.
#[test]
fn a_failure_in_the_middle_stops_with_a_summary() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = tar_of(tmp.path(), "a.tar", &files);
    let b = zip_of(tmp.path(), "b.zip", &files);
    let c = zip_of(tmp.path(), "c.zip", &files);
    damage(&b, &files, "game/data/big.pak");
    let (b_before, c_before) = (snapshot(&b), snapshot(&c));

    let run = hatchzip(
        &[
            "extract",
            arg(&a),
            arg(&b),
            arg(&c),
            "--verify-first",
            "--keep-free",
            "0",
            "-y",
        ],
        &[],
    );
    // The status of the archive that stopped the run: damaged.
    assert_eq!(run.status.code(), Some(4), "{}", text(&run));
    let out = text(&run);
    assert!(out.contains("Stopped at archive 2 of 3."), "{out}");
    assert!(
        out.contains(&format!("{}  (extracted)", a.display())),
        "{out}"
    );
    assert!(
        out.contains(&format!("{}  (not extracted)", b.display())),
        "{out}"
    );
    assert!(
        out.contains(&format!("{}  (not started)", c.display())),
        "{out}"
    );

    assert_tree(&tmp.path().join("a"), &files);
    assert_consumed(&a);
    assert_unchanged(&b_before);
    assert_no_side_files(&b);
    assert_unchanged(&c_before);
    assert!(!tmp.path().join("c").exists());
}

/// Damage found halfway through an archive stops the run there; its
/// progress is saved and the summary says so.
#[test]
fn a_failure_halfway_through_an_archive_keeps_its_progress() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = tar_of(tmp.path(), "a.tar", &files);
    let b = zip_of(tmp.path(), "b.zip", &files);
    let c = zip_of(tmp.path(), "c.zip", &files);
    damage(&b, &files, "game/data/big.pak");
    let c_before = snapshot(&c);

    let run = hatchzip(
        &[
            "extract",
            arg(&a),
            arg(&b),
            arg(&c),
            "--keep-free",
            "0",
            "-y",
        ],
        &[("HATCHZIP_BATCH_ENTRIES", "1")],
    );
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    let out = text(&run);
    assert!(
        out.contains(&format!("{}  (not extracted, progress saved)", b.display())),
        "{out}"
    );
    assert!(out.contains("(not started)"), "{out}");
    assert_consumed(&a);
    assert!(side_files(&b)[0].exists(), "b's journal is kept");
    assert_unchanged(&c_before);
}

#[test]
fn check_test_and_list_go_through_every_archive() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = tar_of(tmp.path(), "a.tar", &files);
    let b = zip_of(tmp.path(), "b.zip", &files);
    let c = zip_of(tmp.path(), "c.zip", &files);
    let missing = tmp.path().join("missing.zip");

    // The missing one fails; the one after it is still checked.
    let check = hatchzip(
        &["check", arg(&a), arg(&missing), arg(&c), "--keep-free", "0"],
        &[],
    );
    assert_eq!(check.status.code(), Some(1));
    let out = text(&check);
    assert!(out.contains("c.zip  "), "{out}");
    assert!(out.contains("Each archive is checked against the space available now"));

    damage(&b, &files, "game/data/big.pak");
    let test = hatchzip(&["test", arg(&a), arg(&b), arg(&c)], &[]);
    assert_eq!(test.status.code(), Some(4));
    assert_eq!(text(&test).matches("Test passed:").count(), 2);

    let list = hatchzip(&["list", arg(&a), arg(&c)], &[]);
    assert_ok(&list);
    let out = text(&list);
    assert!(out.contains(&a.display().to_string()) && out.contains(&c.display().to_string()));
    // Windows lists entries with backslashes.
    assert_eq!(
        out.replace('\\', "/").matches("game/data/big.pak").count(),
        2
    );
}

/// A misspelled name is found before the first archive is removed.
#[test]
fn a_missing_archive_is_refused_before_anything_starts() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = zip_of(tmp.path(), "a.zip", &files);
    let before = snapshot(&a);
    let run = hatchzip(
        &[
            "extract",
            arg(&a),
            arg(&tmp.path().join("b.zip")),
            "--keep-free",
            "0",
            "-y",
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(1));
    assert!(text(&run).contains("does not exist"), "{}", text(&run));
    assert_unchanged(&before);
    assert!(!tmp.path().join("a").exists());
}

/// A shell glob such as `game.7z.*` names every volume of one archive.
#[test]
fn volumes_of_one_split_archive_count_once() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let first = split_up(&sevenz_of(tmp.path(), "game.7z", &files, true), 3);
    let volumes: Vec<PathBuf> = snapshot(&first).into_iter().map(|(p, _)| p).collect();
    let mut args = vec!["extract", "--keep-free", "0", "-y"];
    args.extend(volumes.iter().map(|v| arg(v)));

    let run = hatchzip(&args, &[]);
    assert_ok(&run);
    assert!(!text(&run).contains("Archive 1 of"), "{}", text(&run));
    assert_tree(&tmp.path().join("game"), &files);
    for v in &volumes {
        assert!(!v.exists());
    }
}

/// [`hatchzip`] run from `dir`, so archives can be named relative to it.
fn hatchzip_in(dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_hatchzip"))
        .current_dir(dir)
        .args(args)
        .env("HATCHZIP_STATE_DIR", state_dir())
        .env("HATCHZIP_RESTART_READS", "4000000000")
        .output()
        .unwrap()
}

/// One archive named three ways is extracted once, not refused as missing
/// the second time.
#[test]
fn an_archive_named_three_ways_is_extracted_once() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    // macOS's temporary folder is under /var, a symbolic link; see
    // `an_archive_named_through_a_linked_folder_is_extracted_once`.
    let dir = fs::canonicalize(tmp.path()).unwrap();
    let x = zip_of(&dir, "x.zip", &files);
    let run = hatchzip_in(
        &dir,
        &[
            "extract",
            "-y",
            "x.zip",
            "./x.zip",
            arg(&x),
            "--keep-free",
            "0",
        ],
    );
    assert_ok(&run);
    let out = text(&run);
    assert!(!out.contains("Archive 1 of"), "{out}");
    assert_eq!(out.matches("Extraction complete").count(), 1, "{out}");
    assert_tree(&dir.join("x"), &files);
    assert_consumed(&x);
}

/// Repeats are told apart by the file, not the absolute path: a folder
/// reached through a symbolic link names the archive a second time, which
/// used to be extracted, then read again and not found.
#[cfg(unix)]
#[test]
fn an_archive_named_through_a_linked_folder_is_extracted_once() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, tmp.path().join("via")).unwrap();
    let x = zip_of(&real, "x.zip", &files);
    let run = hatchzip(
        &[
            "extract",
            "-y",
            arg(&x),
            arg(&tmp.path().join("via/x.zip")),
            "--keep-free",
            "0",
        ],
        &[],
    );
    assert_ok(&run);
    let out = text(&run);
    assert!(!out.contains("Archive 1 of"), "{out}");
    assert_eq!(out.matches("Extraction complete").count(), 1, "{out}");
    assert_tree(&real.join("x"), &files);
    assert_consumed(&x);
}

#[test]
fn check_test_and_list_show_an_archive_named_twice_once() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = zip_of(tmp.path(), "a.zip", &files);
    let before = snapshot(&a);
    for command in ["list", "test", "check"] {
        let run = hatchzip(&[command, arg(&a), arg(&a)], &[]);
        assert_ok(&run);
        let out = text(&run);
        assert!(!out.contains("Archive 1 of"), "{command}: {out}");
        let once = match command {
            "list" => "game/data/big.pak",
            "test" => "Test passed:",
            _ => "a.zip  ",
        };
        assert_eq!(
            out.replace('\\', "/").matches(once).count(),
            1,
            "{command}: {out}"
        );
    }
    assert_unchanged(&before);
}

/// Two names of one file are one archive, which emptying through either
/// name would take from the other: both are refused in place.
#[test]
fn a_hard_linked_archive_is_refused_in_place_under_either_name() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = zip_of(tmp.path(), "a.zip", &files);
    let b = tmp.path().join("b.zip");
    fs::hard_link(&a, &b).unwrap();
    let before = snapshot(&a);
    for args in [vec![arg(&a)], vec![arg(&b)], vec![arg(&a), arg(&b)]] {
        let mut all = vec!["extract", "-y", "--keep-free", "0"];
        all.extend(args);
        let run = hatchzip(&all, &[]);
        assert_eq!(run.status.code(), Some(1), "{}", text(&run));
        assert!(
            text(&run).contains("has another hard link"),
            "{}",
            text(&run)
        );
        assert_unchanged(&before);
        assert_eq!(fs::read(&b).unwrap(), before[0].1);
        assert!(!tmp.path().join("a").exists() && !tmp.path().join("b").exists());
    }
}

const ALBUM: &str = "Takeout/Google Photos/Album";

fn export_zip(dir: &Path, name: &str, photo: &[u8]) -> PathBuf {
    zip_of(
        dir,
        &format!("{name}.zip"),
        &Files::from([
            (format!("{ALBUM}/{name}.txt"), name.as_bytes().to_vec()),
            (format!("{ALBUM}/photo.jpg"), photo.to_vec()),
            (format!("{ALBUM}/metadata.json"), b"same".to_vec()),
        ]),
    )
}

#[test]
fn merged_sets_only_collapse_exact_matches() {
    for flag in ["", "--keep-both", "--skip-existing", "--replace"] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let a = export_zip(dir, "a", b"first");
        let b = export_zip(dir, "b", b"first");
        let c = export_zip(dir, "c", b"third");
        let before = snapshot(&c);
        let out = dir.join("out");
        let mut args = vec![
            "extract",
            arg(&a),
            arg(&b),
            arg(&c),
            "-o",
            arg(&out),
            "-y",
            "--keep-free",
            "0",
        ];
        if !flag.is_empty() {
            args.push(flag);
        }
        let run = hatchzip(&args, &[]);
        assert_consumed(&a);
        assert_consumed(&b);
        let mut expected = Files::from([
            (format!("{ALBUM}/a.txt"), b"a".to_vec()),
            (format!("{ALBUM}/b.txt"), b"b".to_vec()),
            (format!("{ALBUM}/photo.jpg"), b"first".to_vec()),
            (format!("{ALBUM}/metadata.json"), b"same".to_vec()),
        ]);
        if flag.is_empty() {
            assert_eq!(run.status.code(), Some(1), "{}", text(&run));
            assert!(text(&run).contains("--keep-both"));
            assert_unchanged(&before);
            assert_no_side_files(&c);
        } else {
            assert_ok(&run);
            assert_consumed(&c);
            expected.insert(format!("{ALBUM}/c.txt"), b"c".to_vec());
            if flag == "--keep-both" {
                expected.insert(format!("{ALBUM}/photo (2).jpg"), b"third".to_vec());
            } else if flag == "--replace" {
                expected.insert(format!("{ALBUM}/photo.jpg"), b"third".to_vec());
            }
        }
        assert_tree(&out, &expected);
    }
}

#[test]
fn merged_set_resumes_after_the_previous_zip_is_gone() {
    for point in ["set-aside", "settle", "merge-claimed", "merge-published"] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let a = export_zip(dir, "a", b"first");
        let b = export_zip(dir, "b", b"first");
        let out = dir.join("out");
        let run = hatchzip(
            &[
                "extract",
                arg(&a),
                arg(&b),
                "-o",
                arg(&out),
                "-y",
                "--keep-free",
                "0",
            ],
            &[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "0")],
        );
        assert!(!run.status.success(), "{point}");
        assert_consumed(&a);
        assert!(b.exists());
        let aside = out.join(".hatchzip-replaced");
        // Even a file changed while the extraction is stopped must survive.
        let mut expected = Files::from([
            (format!("{ALBUM}/a.txt"), b"a".to_vec()),
            (format!("{ALBUM}/b.txt"), b"b".to_vec()),
            (format!("{ALBUM}/photo.jpg"), b"first".to_vec()),
            (format!("{ALBUM}/metadata.json"), b"same".to_vec()),
        ]);
        if point == "set-aside" {
            let name = ["metadata.json", "photo.jpg"]
                .into_iter()
                .find(|n| aside.join(ALBUM).join(n).exists())
                .unwrap();
            let rel = format!("{ALBUM}/{name}");
            fs::write(aside.join(&rel), b"edited").unwrap();
            let original = expected.insert(rel, b"edited".to_vec()).unwrap();
            expected.insert(format!("{ALBUM}/{}", name.replace('.', " (2).")), original);
        }
        assert_ok(&hatchzip(
            &[
                "extract",
                arg(&b),
                "-o",
                arg(&out),
                "-y",
                "--keep-free",
                "0",
            ],
            &[],
        ));
        assert_tree(&out, &expected);
        assert_consumed(&b);
        assert!(!aside.exists());
    }
}

#[test]
fn merge_resume_keeps_a_backup_left_in_the_aside_folder() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let photo = format!("{ALBUM}/photo.jpg");
    let files = Files::from([(photo.clone(), b"first".to_vec())]);
    let a = zip_of(dir, "a.zip", &files);
    let b = zip_of(dir, "b.zip", &files);
    let out = dir.join("out");
    let run = hatchzip(
        &[
            "extract",
            arg(&a),
            arg(&b),
            "-o",
            arg(&out),
            "-y",
            "--keep-free",
            "0",
        ],
        &[
            ("HATCHZIP_CRASH_AT", "set-aside"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!run.status.success());
    assert_consumed(&a);
    let saved = out.join(".hatchzip-replaced").join(&photo);
    let backup = saved.with_extension("bak");
    fs::rename(&saved, &backup).unwrap();
    fs::write(&saved, b"edited").unwrap();
    let resume = || {
        hatchzip(
            &[
                "extract",
                arg(&b),
                "-o",
                arg(&out),
                "-y",
                "--keep-free",
                "0",
            ],
            &[],
        )
    };
    let run = resume();
    assert_eq!(fs::read(&backup).unwrap(), b"first");
    assert!(!run.status.success());
    assert!(text(&run).contains(".hatchzip-replaced"));
    fs::rename(&backup, out.join("photo.bak")).unwrap();
    assert_ok(&resume());
    assert_consumed(&b);
    assert_eq!(fs::read(out.join(photo)).unwrap(), b"edited");
    assert_eq!(
        fs::read(out.join(ALBUM).join("photo (2).jpg")).unwrap(),
        b"first"
    );
}

fn merge_with_arrival(when: &str) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let a = zip_of(
        dir,
        "a.zip",
        &Files::from([("shared".into(), b"first".to_vec())]),
    );
    let b = zip_of(
        dir,
        "b.zip",
        &Files::from([
            ("shared".into(), b"first".to_vec()),
            ("photo.jpg".into(), b"photo".to_vec()),
        ]),
    );
    let out = dir.join("out");
    let args = [
        "extract",
        arg(&a),
        arg(&b),
        "-o",
        arg(&out),
        "-y",
        "--keep-free",
        "0",
    ];
    let path = out.join(when);
    let resume = || {
        hatchzip(
            &[
                "extract",
                arg(&b),
                "-o",
                arg(&out),
                "-y",
                "--keep-free",
                "0",
            ],
            &[],
        )
    };
    let run = if when.ends_with(".hatchzip-part") {
        let stopped = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "after-set-aside")]);
        assert!(!stopped.status.success());
        assert_consumed(&a);
        assert!(out.join(".hatchzip-replaced/shared").exists());
        fs::write(&path, b"appeared while the files were put back").unwrap();
        resume()
    } else {
        hatchzip(&args, &[("HATCHZIP_APPEAR", when)])
    };
    assert_eq!(
        fs::read(&path).unwrap(),
        b"appeared while the files were put back"
    );
    assert!(!run.status.success(), "{}", text(&run));
    assert_consumed(&a);
    assert!(b.exists());
    fs::rename(&path, dir.join("saved")).unwrap();
    assert_ok(&resume());
    assert_eq!(fs::read(out.join("shared")).unwrap(), b"first");
    assert_eq!(fs::read(out.join("photo.jpg")).unwrap(), b"photo");
}

#[test]
fn merge_arrival_at_publication() {
    merge_with_arrival("photo.jpg");
}

#[test]
fn merge_arrival_at_set_aside() {
    merge_with_arrival(".hatchzip-replaced/shared");
}

#[test]
fn merge_arrival_before_resume() {
    merge_with_arrival("photo.jpg.hatchzip-part");
}

fn interrupted_merge(case: &str, both: bool) {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let out = dir.join("out");
    let photo = if both { b"other" } else { b"first" };
    let data = vec![23; 8 << 20];
    let a = zip_of_stored(
        dir,
        "a.zip",
        &Files::from([("photo".into(), b"first".to_vec())]),
    );
    let b = zip_of_stored(
        dir,
        "b.zip",
        &Files::from([
            ("photo".into(), photo.to_vec()),
            ("video".into(), data.clone()),
        ]),
    );
    let mut args = vec![
        "extract",
        arg(&a),
        arg(&b),
        "-o",
        arg(&out),
        "-y",
        "--keep-free",
        "0",
    ];
    if both {
        args.push("--keep-both");
    }
    let part = out.join("video.hatchzip-part");
    let resume = || extract(&b, &out, &[]);
    match case {
        "stream" => {
            let run = hatchzip(
                &args,
                &[
                    ("HATCHZIP_STREAM_STEP", "2097152"),
                    ("HATCHZIP_CRASH_AT", "stream-after-journal"),
                ],
            );
            assert!(aborted(&run), "{}", text(&run));
            let saved = dir.join("saved");
            fs::rename(&part, &saved).unwrap();
            let mut foreign = fs::read(&saved).unwrap();
            foreign.extend_from_slice(b"foreign suffix");
            fs::write(&part, &foreign).unwrap();
            let witness = dir.join("witness");
            fs::hard_link(&part, &witness).unwrap();
            let run = resume();
            assert!(fs::read(witness).unwrap() == foreign);
            assert!(!run.status.success());
            fs::rename(&part, dir.join("foreign")).unwrap();
            fs::rename(saved, &part).unwrap();
        }
        "same" => {
            let run = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "after-set-aside")]);
            assert!(aborted(&run));
            let path = out.join("photo");
            fs::write(&path, photo).unwrap();
            let witness = dir.join("witness");
            fs::hard_link(&path, &witness).unwrap();
            let run = resume();
            fs::write(witness, b"changed").unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"changed");
            assert!(!run.status.success());
            fs::rename(path, dir.join("foreign")).unwrap();
        }
        _ => {
            let mut child = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
                .args(args)
                .env("HATCHZIP_STATE_DIR", state_dir())
                .env("HATCHZIP_SLOW_DISK", "80")
                .env("HATCHZIP_BATCH_ENTRIES", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let start = Instant::now();
            while !fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
                assert!(child.try_wait().unwrap().is_none());
                if start.elapsed() > Duration::from_secs(30) {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("write did not start");
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if case == "swap" {
                fs::rename(&part, dir.join("saved")).unwrap();
                fs::write(&part, b"foreign").unwrap();
                fs::write(out.join("video"), b"late").unwrap();
                assert!(!child.wait().unwrap().success());
                assert_eq!(fs::read(&part).unwrap(), b"foreign");
                fs::rename(&part, dir.join("foreign")).unwrap();
                fs::rename(out.join("video"), dir.join("late")).unwrap();
            } else {
                child.kill().unwrap();
                child.wait().unwrap();
            }
        }
    }
    assert_consumed(&a);
    assert_ok(&resume());
    assert_consumed(&b);
    assert!(fs::read(out.join("video")).unwrap() == data);
    assert_eq!(fs::read(out.join("photo")).unwrap(), b"first");
    if both {
        assert_eq!(fs::read(out.join("photo (2)")).unwrap(), photo);
    }
}

#[test]
fn ownership_kill_mid_write() {
    for both in [false, true] {
        interrupted_merge("kill", both);
    }
}

#[test]
fn ownership_swapped_part() {
    interrupted_merge("swap", false);
}

#[test]
fn ownership_stream_checkpoint() {
    interrupted_merge("stream", false);
}

#[test]
fn ownership_identical_newcomer() {
    interrupted_merge("same", false);
}

#[test]
fn merge_staging_recovers_after_a_crash() {
    for point in ["merge-creating", "merge-staged"] {
        for both in [false, true] {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let a = export_zip(dir, "a", b"first");
            let b = export_zip(dir, "b", b"first");
            let out = dir.join("out");
            let mut args = vec![
                "extract",
                arg(&a),
                arg(&b),
                "-o",
                arg(&out),
                "-y",
                "--keep-free",
                "0",
            ];
            if both {
                args.push("--keep-both");
            }
            let run = hatchzip(&args, &[("HATCHZIP_CRASH_AT", point)]);
            assert!(aborted(&run), "{run:?}");
            let unrelated = format!("{ALBUM}/.hatchzip-0123456789abcdef0123456789abcdef");
            fs::write(out.join(&unrelated), b"mine").unwrap();
            assert_ok(&extract(&a, &out, &[]));
            assert_tree(
                &out,
                &Files::from([
                    (format!("{ALBUM}/a.txt"), b"a".to_vec()),
                    (format!("{ALBUM}/photo.jpg"), b"first".to_vec()),
                    (format!("{ALBUM}/metadata.json"), b"same".to_vec()),
                    (unrelated, b"mine".to_vec()),
                ]),
            );
        }
    }
}

#[test]
fn merge_resumes_between_archives() {
    for both in [false, true] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let a = export_zip(dir, "a", b"first");
        let b = export_zip(dir, "b", b"first");
        let out = dir.join("out");
        let mut args = vec![
            "extract",
            arg(&a),
            arg(&b),
            "-o",
            arg(&out),
            "-y",
            "--keep-free",
            "0",
        ];
        if both {
            args.push("--keep-both");
        }
        let run = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "between-archives")]);
        assert!(aborted(&run), "{run:?}");
        assert_consumed(&a);
        assert!(b.exists());
        args.remove(1);
        assert_ok(&hatchzip(&args, &[]));
        assert_tree(
            &out,
            &Files::from([
                (format!("{ALBUM}/a.txt"), b"a".to_vec()),
                (format!("{ALBUM}/b.txt"), b"b".to_vec()),
                (format!("{ALBUM}/photo.jpg"), b"first".to_vec()),
                (format!("{ALBUM}/metadata.json"), b"same".to_vec()),
            ]),
        );
        assert_consumed(&b);
        assert!(!out.join(".hatchzip-replaced").exists());
    }
}

#[test]
fn merge_tail_requires_the_same_archive_and_output() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let a = export_zip(dir, "a", b"first");
    let b = export_zip(dir, "b", b"first");
    let out = dir.join("out");
    let other = dir.join("other");
    let run = hatchzip(
        &[
            "extract",
            arg(&a),
            arg(&b),
            "-o",
            arg(&out),
            "-y",
            "--keep-free",
            "0",
        ],
        &[("HATCHZIP_CRASH_AT", "between-archives")],
    );
    assert!(aborted(&run));
    fs::create_dir_all(other.join(ALBUM)).unwrap();
    fs::write(other.join(ALBUM).join("photo.jpg"), b"first").unwrap();
    let refuse = |dest: &Path| {
        let run = hatchzip(
            &[
                "extract",
                arg(&b),
                "-o",
                arg(dest),
                "-y",
                "--keep-free",
                "0",
            ],
            &[],
        );
        assert!(!run.status.success());
        assert!(b.exists());
    };
    refuse(&other);
    let saved = dir.join("original.zip");
    fs::rename(&b, &saved).unwrap();
    fs::copy(saved, &b).unwrap();
    refuse(&out);
}

#[test]
fn merge_recovery_reports_a_damaged_tail_record() {
    for both in [false, true] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let a = export_zip(dir, "a", b"first");
        let b = export_zip(dir, "b", b"first");
        let out = dir.join("out");
        let state = dir.join("state");
        let mut args = vec![
            "extract",
            arg(&a),
            arg(&b),
            "-o",
            arg(&out),
            "-y",
            "--keep-free",
            "0",
        ];
        if both {
            args.push("--keep-both");
        }
        let env = ("HATCHZIP_STATE_DIR", arg(&state));
        let run = hatchzip(&args, &[env, ("HATCHZIP_CRASH_AT", "between-archives")]);
        assert!(aborted(&run), "{run:?}");
        args.remove(1);
        let record = fs::read_dir(state.join("merge-tails"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let good = fs::read(&record).unwrap();
        let before = fs::read(&b).unwrap();
        fs::write(&record, b"{").unwrap();
        let refused = hatchzip(&args, &[env]);
        assert!(!refused.status.success());
        let message = text(&refused);
        assert!(
            message.contains(record.file_name().unwrap().to_str().unwrap())
                && message.contains("restore"),
            "{message}"
        );
        assert_eq!(fs::read(&b).unwrap(), before);
        fs::write(&record, good).unwrap();
        assert_ok(&hatchzip(&args, &[env]));
        assert_consumed(&b);
    }
}

#[test]
fn merge_resume_checks_the_input_before_finishing() {
    for both in [false, true] {
        for point in [
            "after-journal",
            "merge-claimed",
            "merge-published",
            "settle",
        ] {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let a = export_zip(dir, "a", b"first");
            let b = export_zip(dir, "b", b"first");
            let out = dir.join("out");
            let mut args = vec![
                "extract",
                arg(&a),
                arg(&b),
                "-o",
                arg(&out),
                "-y",
                "--keep-free",
                "0",
            ];
            if both {
                args.push("--keep-both");
            }
            let run = hatchzip(&args, &[("HATCHZIP_CRASH_AT", point)]);
            assert!(aborted(&run), "{run:?}");
            let pending = if a.exists() { &a } else { &b };
            let saved = dir.join("saved");
            fs::rename(pending, &saved).unwrap();
            let replacement = export_zip(dir, "other", b"unrelated");
            fs::rename(replacement, pending).unwrap();
            let before = fs::read(pending).unwrap();
            let journal = pending.with_extension("zip.hatchzip");
            let progress = fs::read(&journal).unwrap();
            let refused = extract(pending, &out, &[]);
            assert!(!refused.status.success(), "{point} {both}");
            assert_eq!(fs::read(pending).unwrap(), before);
            assert_eq!(fs::read(&journal).unwrap(), progress);
            fs::remove_file(pending).unwrap();
            fs::rename(saved, pending).unwrap();
            if point == "after-journal" {
                let original = fs::read(pending).unwrap();
                let mut changed = original.clone();
                changed[0] ^= 1;
                fs::write(pending, &changed).unwrap();
                assert!(!extract(pending, &out, &[]).status.success());
                assert_eq!(fs::read(pending).unwrap(), changed);
                fs::write(pending, original).unwrap();
            }
            assert_ok(&extract(pending, &out, &[]));
            assert_consumed(pending);
        }
    }
}

#[test]
fn merge_tail_checks_identity_and_cleans_up_after_resume() {
    for point in ["between-archives", "merge-claimed"] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let a = export_zip(dir, "a", b"first");
        let b = export_zip(dir, "b", b"first");
        let out = dir.join("out");
        let state = dir.join("state");
        let env = ("HATCHZIP_STATE_DIR", arg(&state));
        let mut args = vec![
            "extract",
            arg(&a),
            arg(&b),
            "-o",
            arg(&out),
            "-y",
            "--keep-both",
            "--keep-free",
            "0",
        ];
        assert!(aborted(&hatchzip(
            &args,
            &[env, ("HATCHZIP_CRASH_AT", point)]
        )));
        args.remove(1);
        let record = fs::read_dir(state.join("merge-tails"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        if point == "between-archives" {
            let good = fs::read(&record).unwrap();
            let mut json: serde_json::Value = serde_json::from_slice(&good).unwrap();
            json["identity"]["size"] = 0.into();
            fs::write(&record, serde_json::to_vec(&json).unwrap()).unwrap();
            let before = fs::read(&b).unwrap();
            let run = hatchzip(&args, &[env]);
            assert!(!run.status.success());
            assert!(text(&run).contains(record.file_name().unwrap().to_str().unwrap()));
            assert_eq!(fs::read(&b).unwrap(), before);
            fs::write(&record, good).unwrap();
        }
        assert_ok(&hatchzip(&args, &[env]));
        assert!(!record.exists());
    }
}

#[test]
fn merge_resume_checks_the_header_before_a_pending_cut() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let a = export_zip(dir, "a", b"first");
    let b = export_zip(dir, "b", b"first");
    let out = dir.join("out");
    let args = [
        "extract",
        arg(&a),
        arg(&b),
        "-o",
        arg(&out),
        "-y",
        "--keep-free",
        "0",
    ];
    let run = hatchzip(
        &args,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(aborted(&run));
    let progress: serde_json::Value =
        serde_json::from_slice(&fs::read(a.with_extension("zip.hatchzip")).unwrap()).unwrap();
    let cut = progress["committed_len"].as_u64().unwrap();
    assert!(cut > 0 && cut < fs::metadata(&a).unwrap().len());
    let original = fs::read(&a).unwrap();
    let mut changed = original.clone();
    changed[0] ^= 1;
    fs::write(&a, &changed).unwrap();
    let refused = hatchzip(&args, &[]);
    assert!(!refused.status.success());
    assert_eq!(fs::read(&a).unwrap(), changed);
    fs::write(&a, original).unwrap();
    assert_ok(&hatchzip(&args, &[]));
    assert_consumed(&a);
    assert_consumed(&b);
}

fn swapped_merge_member(swap: usize, count: usize, both: bool) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let archives = ["a", "b", "c", "d"][..count]
        .iter()
        .map(|name| export_zip(dir, name, b"first"))
        .collect::<Vec<_>>();
    let out = dir.join("out");
    let state = dir.join("state");
    let env = ("HATCHZIP_STATE_DIR", arg(&state));
    let mut args = vec!["extract"];
    args.extend(archives.iter().map(|p| arg(p)));
    args.extend(["-o", arg(&out), "-y", "--keep-free", "0"]);
    if both {
        args.push("--keep-both");
    }
    let crashed = hatchzip(&args, &[env, ("HATCHZIP_CRASH_AT", "set-aside")]);
    assert!(aborted(&crashed), "{crashed:?}");
    assert_consumed(&archives[0]);
    args.remove(1);
    let path = &archives[swap];
    fs::rename(path, dir.join("original")).unwrap();
    fs::rename(export_zip(dir, "unrelated", b"first"), path).unwrap();
    // A rewrite with identical bytes must also fail this check.
    for entry in fs::read_dir(state.join("merge-tails")).unwrap() {
        set_mtime(&entry.unwrap().path(), 1_700_000_000);
    }
    let before = manifest(dir);
    let run = hatchzip(&args, &[env]);
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    assert_eq!(manifest(dir), before);
}

#[test]
fn merge_preflight_checks_the_interrupted_member() {
    for both in [false, true] {
        swapped_merge_member(1, 3, both);
    }
}

#[test]
fn merge_preflight_checks_every_unstarted_member() {
    for both in [false, true] {
        // The next archive can be the last one or in the middle of the set.
        for count in [3, 4] {
            swapped_merge_member(2, count, both);
        }
    }
}

#[test]
fn a_pending_member_can_be_moved_back_and_retagged() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let a = export_zip(dir, "a", b"first");
    let b = export_zip(dir, "b", b"first");
    let c = export_zip(dir, "c", b"first");
    let out = dir.join("out");
    let state = dir.join("state");
    let env = ("HATCHZIP_STATE_DIR", arg(&state));
    let mut args = vec![
        "extract",
        arg(&a),
        arg(&b),
        arg(&c),
        "-o",
        arg(&out),
        "-y",
        "--keep-free",
        "0",
    ];
    assert!(aborted(&hatchzip(
        &args,
        &[env, ("HATCHZIP_CRASH_AT", "set-aside")]
    )));
    args.remove(1);
    let saved = dir.join("original");
    fs::rename(&c, &saved).unwrap();
    let missing = hatchzip(&["extract", arg(&c), "-o", arg(&out), "-y"], &[env]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        text(&missing).contains("c.zip is missing"),
        "{}",
        text(&missing)
    );
    fs::rename(&saved, &c).unwrap();
    let original = fs::read(&c).unwrap();
    let mut changed = original.clone();
    *changed.last_mut().unwrap() ^= 1;
    fs::write(&c, &changed).unwrap();
    let refused = hatchzip(&args, &[env]);
    assert_eq!(refused.status.code(), Some(1));
    let message = text(&refused);
    assert!(
        message.contains("c.zip does not match")
            && message.contains("move the record aside and run the same command again"),
        "{message}"
    );
    assert_eq!(fs::read(&c).unwrap(), changed);
    fs::write(&c, original).unwrap();
    let permissions = fs::metadata(&c).unwrap().permissions();
    let mut readonly = permissions.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&c, readonly).unwrap();
    fs::set_permissions(&c, permissions).unwrap();
    set_mtime(&c, 1_700_000_000);
    assert_ok(&hatchzip(&args, &[env]));
    for name in ["a", "b", "c"] {
        assert_eq!(
            fs::read(out.join(ALBUM).join(format!("{name}.txt"))).unwrap(),
            name.as_bytes()
        );
    }
    assert_eq!(
        fs::read(out.join(ALBUM).join("photo.jpg")).unwrap(),
        b"first"
    );
    assert_eq!(
        fs::read(out.join(ALBUM).join("metadata.json")).unwrap(),
        b"same"
    );
    assert_consumed(&b);
    assert_consumed(&c);
}
