//! Wildcards in `--only`, and `--exclude`. Exactly the entries the patterns
//! pick land in the output, byte for byte, the archive comes out as it went
//! in, a pattern that picks nothing is refused before anything is written,
//! and a crashed run resumes with the selection its journal recorded.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

type Build = fn(&Path, &Files) -> PathBuf;

fn cases() -> Vec<(&'static str, Build)> {
    vec![
        ("zip", |d, f| zip_of(d, "game.zip", f)),
        ("7z", |d, f| sevenz_of(d, "game.7z", f, false)),
        ("solid 7z", |d, f| sevenz_of(d, "game.7z", f, true)),
        ("tar.gz", |d, f| targz_of(d, "game.tar.gz", f)),
    ]
}

/// `pairs` is (`--only` or `--exclude`, value).
fn run(archive: &Path, out: &Path, pairs: &[(&str, &str)], env: &[(&str, &str)]) -> Output {
    let mut args = vec![
        "extract".to_string(),
        archive.to_string_lossy().into_owned(),
        "-o".into(),
        out.to_string_lossy().into_owned(),
        "--keep-free".into(),
        "0".into(),
    ];
    for (flag, value) in pairs {
        args.push((*flag).into());
        args.push((*value).into());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    hatchzip(&args, env)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn walk_files(root: &Path, dir: &Path, found: &mut Vec<String>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() && !p.is_symlink() {
            walk_files(root, &p, found);
        } else {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy();
            found.push(rel.replace('\\', "/"));
        }
    }
}

/// The files of `files` that `wanted` picks are in `out` as in the archive,
/// and no other file is.
fn assert_picked(out: &Path, files: &Files, wanted: fn(&str) -> bool, what: &str) {
    let mut count = 0;
    for (name, data) in files {
        let path = out.join(name);
        if wanted(name) {
            count += 1;
            let got = fs::read(&path).unwrap_or_else(|e| panic!("{what}: {name}: {e}"));
            assert!(got == *data, "{what}: {name} differs from the archive");
        } else {
            assert!(
                fs::symlink_metadata(&path).is_err(),
                "{what}: {name} was not picked but was extracted"
            );
        }
    }
    assert!(count > 0, "{what}: the patterns pick nothing in the sample");
    let mut found = Vec::new();
    walk_files(out, out, &mut found);
    for rel in found {
        assert!(
            files.contains_key(&rel) && wanted(&rel),
            "{what}: unexpected file {rel}"
        );
    }
}

struct Pick {
    args: &'static [(&'static str, &'static str)],
    wanted: fn(&str) -> bool,
    /// Whether the empty folder entry `game/saves` is picked.
    saves: bool,
}

fn picks() -> Vec<Pick> {
    vec![
        Pick {
            args: &[("--only", "**/*.txt")],
            wanted: |n| n.ends_with(".txt"),
            saves: false,
        },
        Pick {
            args: &[("--only", "game/*.txt")],
            wanted: |n| n == "game/empty.txt",
            saves: false,
        },
        Pick {
            args: &[("--only", "game/many/**")],
            wanted: |n| n.starts_with("game/many/"),
            saves: false,
        },
        Pick {
            args: &[("--exclude", "game/many/**")],
            wanted: |n| !n.starts_with("game/many/"),
            saves: true,
        },
        Pick {
            args: &[("--only", "game/many/file1?.txt")],
            wanted: |n| n.starts_with("game/many/file1"),
            saves: false,
        },
        // A plain path and a pattern together; --exclude subtracts from
        // what --only picks.
        Pick {
            args: &[
                ("--only", "game/config"),
                ("--only", "game/many/*"),
                ("--exclude", "**/file?7.txt"),
                ("--exclude", "game/many/file0*"),
            ],
            wanted: |n| {
                n.starts_with("game/config/")
                    || (n.starts_with("game/many/file")
                        && !n.starts_with("game/many/file0")
                        && !n.ends_with("7.txt"))
            },
            saves: false,
        },
        Pick {
            args: &[("--only", "*"), ("--exclude", "game/d?t?")],
            wanted: |n| !n.starts_with("game/data/"),
            saves: true,
        },
    ]
}

#[test]
fn patterns_extract_exactly_what_they_pick_and_keep_the_archive() {
    let files = sample_files();
    for (name, build) in cases() {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let before = snapshot(&archive);
        for (i, pick) in picks().iter().enumerate() {
            let what = format!("{name} {:?}", pick.args);
            let out = tmp.path().join(format!("out{i}"));
            let ran = run(
                &archive,
                &out,
                pick.args,
                &[("HATCHZIP_BATCH_ENTRIES", "1")],
            );
            assert_ok(&ran);
            let said = stdout(&ran);
            let flag = pick.args[0].0;
            assert!(
                said.contains(&format!("{flag} implies --keep-archive"))
                    && said.contains("The archive was kept."),
                "{what}: {said}"
            );
            assert_picked(&out, &files, pick.wanted, &what);
            assert_eq!(out.join(EMPTY_DIR).is_dir(), pick.saves, "{what}");
            assert_unchanged(&before);
            assert_no_side_files(&archive);
        }
    }
}

#[test]
fn a_pattern_that_picks_nothing_is_refused_before_anything() {
    let files = sample_files();
    for (name, build) in cases() {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let before = snapshot(&archive);
        let out = tmp.path().join("out");
        for (args, said) in [
            (&[("--only", "*.mkv")][..], "'*.mkv' matches no entry in"),
            // `*` stays within one name: every .txt is inside game/.
            (&[("--only", "*.txt")], "'*.txt' matches no entry in"),
            (&[("--exclude", "game")], "every entry of"),
            (
                &[("--only", "game/many/*"), ("--exclude", "**/*.txt")],
                "every entry of",
            ),
            (&[("--only", "../*")], "is not a path inside the archive"),
        ] {
            let what = format!("{name} {args:?}");
            let ran = run(&archive, &out, args, &[]);
            assert_eq!(ran.status.code(), Some(1), "{what}");
            let err = stderr(&ran);
            assert!(
                err.contains(said) && err.contains("Nothing was modified"),
                "{what}: {err}"
            );
            assert!(!out.exists(), "{what} created the output");
            assert_unchanged(&before);
            assert_no_side_files(&archive);
        }
        // Where `\` can be part of a name, a pattern written with it
        // matches nothing, and the refusal says paths use `/`. On Windows
        // it separates folders, so the pattern works there.
        if std::path::MAIN_SEPARATOR == '/' {
            let ran = run(&archive, &out, &[("--only", "game\\*.txt")], &[]);
            assert_eq!(ran.status.code(), Some(1), "{name}");
            let err = stderr(&ran);
            assert!(
                err.contains("matches no entry") && err.contains("Paths use / between folders"),
                "{name}: {err}"
            );
            assert!(!out.exists(), "{name}");
            assert_unchanged(&before);
        }
    }
}

/// An --exclude that matches nothing, as `**/Thumbs.db` on an archive that
/// has none, is noted and the run goes on.
#[test]
fn an_exclude_that_matches_nothing_is_noted() {
    let files = sample_files();
    for (name, build) in cases() {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let before = snapshot(&archive);
        let out = tmp.path().join("out");
        let ran = run(
            &archive,
            &out,
            &[
                ("--only", "**/*.txt"),
                ("--exclude", "**/Thumbs.db"),
                ("--exclude", "game/many/file0?.txt"),
            ],
            &[],
        );
        assert_ok(&ran);
        let said = stdout(&ran);
        assert!(
            said.contains("'**/Thumbs.db' excludes nothing in")
                && !said.contains("'game/many/file0?.txt' excludes nothing"),
            "{name}: {said}"
        );
        assert_picked(
            &out,
            &files,
            |n| n.ends_with(".txt") && !n.starts_with("game/many/file0"),
            name,
        );
        assert_unchanged(&before);
        assert_no_side_files(&archive);
    }
}

fn journal(archive: &Path) -> serde_json::Value {
    let [journal, _] = side_files(archive);
    serde_json::from_slice(&fs::read(journal).unwrap()).unwrap()
}

/// The journal records the folders picked whole, not every entry inside
/// them, and the same command run again after a crash finishes the run.
/// Patterns that disagree with the recorded selection are refused.
#[test]
fn a_crashed_pattern_selection_resumes_with_the_same_entries() {
    let files = sample_files();
    let args: &[(&str, &str)] = &[("--exclude", "game/many/**")];
    let wanted = |n: &str| !n.starts_with("game/many/");
    for (name, build) in cases() {
        if name == "tar.gz" {
            // One unit, so nothing commits before the end.
            continue;
        }
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let before = snapshot(&archive);
        let out = tmp.path().join("out");
        let crashed = run(
            &archive,
            &out,
            args,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ],
        );
        assert!(!crashed.status.success(), "{name} should have crashed");
        let j = journal(&archive);
        assert_eq!(j["keep"], true, "{name}");
        // The journal holds paths as this system writes them, `\` between
        // folders on Windows, as for a plain --only.
        let recorded: Vec<PathBuf> = j["only"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: {j}"))
            .iter()
            .map(|v| PathBuf::from(v.as_str().unwrap()))
            .collect();
        let expected: Vec<PathBuf> = [
            "game/config",
            "game/data",
            "game/empty.txt",
            "game/naïve résumé",
            "game/saves",
        ]
        .iter()
        .map(|p| p.split('/').collect())
        .collect();
        assert_eq!(recorded, expected, "{name}");
        assert_unchanged(&before);

        for (other, said) in [
            (&[("--only", "game/many/**")][..], "other entries selected"),
            (&[("--exclude", "game/d*")], "excludes"),
        ] {
            let refused = run(&archive, &out, other, &[]);
            assert_eq!(refused.status.code(), Some(1), "{name} {other:?}");
            assert!(
                stderr(&refused).contains(said),
                "{name}: {}",
                stderr(&refused)
            );
            assert!(!out.join("game/many").exists(), "{name}");
            assert_unchanged(&before);
        }

        assert_ok(&run(&archive, &out, args, &[]));
        assert_picked(&out, &files, wanted, name);
        assert!(out.join(EMPTY_DIR).is_dir(), "{name}");
        assert_unchanged(&before);
        assert_no_side_files(&archive);
    }
}

#[test]
fn exclude_takes_one_archive() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let a = zip_of(tmp.path(), "a.zip", &files);
    let b = zip_of(tmp.path(), "b.zip", &files);
    let ran = hatchzip(
        &[
            "extract",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "--exclude",
            "game/data",
        ],
        &[],
    );
    assert!(!ran.status.success());
    assert!(stderr(&ran).contains("single archive"), "{}", stderr(&ran));
    assert!(!tmp.path().join("a").exists() && !tmp.path().join("b").exists());
}
