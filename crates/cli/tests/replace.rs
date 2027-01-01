//! `--replace`: extracting over files already in the output folder. They
//! are moved aside before anything is extracted, deleted once the run is
//! complete, and put back by `restore`. Without the option nothing changes.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use hatchzip_core::session;
use tempfile::TempDir;

const ASIDE: &str = ".hatchzip-replaced";

fn files() -> Files {
    let mut files = Files::new();
    files.insert("game/data/a.pak".into(), noise(20_000, 1));
    files.insert("game/data/b.pak".into(), noise(30_000, 2));
    for i in 0..6 {
        files.insert(format!("game/many/f{i}"), format!("file {i}\n").into());
    }
    // Last in the archive, so the first one a run extracts and commits.
    files.insert("game/readme.txt".into(), b"new readme\n".to_vec());
    files
}

/// What the output folder held before the run: three files the archive
/// replaces and one it doesn't touch.
fn old() -> Files {
    let mut old = Files::new();
    old.insert("game/data/a.pak".into(), noise(5_000, 10));
    old.insert("game/many/f3".into(), b"old f3\n".to_vec());
    old.insert("game/readme.txt".into(), b"old readme\n".to_vec());
    old.insert("mine.txt".into(), b"not in the archive\n".to_vec());
    old
}

fn put(out: &Path, files: &Files) {
    for (name, data) in files {
        let p = out.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
}

fn setup() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "patch.zip", &files());
    let out = tmp.path().join("out");
    put(&out, &old());
    (tmp, archive, out)
}

fn run(args: &[&str], archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut all = vec![args[0], a, "-o", o];
    all.extend_from_slice(&args[1..]);
    hatchzip(&all, env)
}

fn replace(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    run(
        &["extract", "--replace", "--keep-free", "0", "--yes"],
        archive,
        out,
        env,
    )
}

fn stderr(run: &Output) -> String {
    String::from_utf8_lossy(&run.stderr).replace('\\', "/")
}

/// The archive's files, and the person's file it doesn't name.
fn expected() -> Files {
    let mut all = files();
    all.insert("mine.txt".into(), old()["mine.txt"].clone());
    all
}

fn assert_refused_untouched(run: &Output, archive: &Path, before: &[u8], out: &Path, says: &str) {
    assert!(!run.status.success(), "should be refused");
    assert!(stderr(run).contains(says), "{}", stderr(run));
    assert_eq!(fs::read(archive).unwrap(), before);
    assert_no_side_files(archive);
    assert!(!out.join(ASIDE).exists());
}

#[test]
fn replaces_existing_files_and_deletes_them_when_complete() {
    let (_tmp, archive, out) = setup();
    let run = replace(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("3 existing files will be replaced"),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    assert_tree(&out, &expected());
    assert!(!out.join(ASIDE).exists());
    assert_consumed(&archive);
}

#[test]
fn without_replace_nothing_is_modified() {
    let (_tmp, archive, out) = setup();
    let before = fs::read(&archive).unwrap();
    let run = extract(&archive, &out, &[]);
    assert_refused_untouched(
        &run,
        &archive,
        &before,
        &out,
        "and 2 other files already exist. Use --replace to replace existing files, or choose \
         another destination",
    );
    for (name, data) in old() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert!(!out.join("game/data/b.pak").exists());

    // `check` says so, and changes nothing either.
    let a = archive.to_str().unwrap();
    let o = out.to_str().unwrap();
    let check = hatchzip(&["check", a, "-o", o, "--keep-free", "0"], &[]);
    assert_ok(&check);
    let said = String::from_utf8_lossy(&check.stdout);
    assert!(
        said.contains("3 files already exist in the destination"),
        "{said}"
    );
    assert_eq!(fs::read(&archive).unwrap(), before);
}

fn skip(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    run(
        &["extract", "--skip-existing", "--keep-free", "0", "--yes"],
        archive,
        out,
        env,
    )
}

fn check_setup(collisions: usize) -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "patch.zip", &files());
    let out = tmp.path().join("out");
    let mut existing: Files = old()
        .into_iter()
        .filter(|(name, _)| name != "mine.txt")
        .take(collisions)
        .collect();
    existing.insert("mine.txt".into(), b"not in the archive\n".to_vec());
    put(&out, &existing);
    (tmp, archive, out)
}

/// Includes directories and temporary files, so a check cannot leave even
/// an empty progress folder behind.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut tree = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            tree.insert(path.clone(), None);
            tree.extend(snapshot(&path));
        } else {
            let bytes = fs::read(&path).unwrap();
            tree.insert(path, Some(bytes));
        }
    }
    tree
}

fn check_untouched(archive: &Path, out: &Path, flags: &[&str]) -> Output {
    let dir = archive.parent().unwrap();
    let before = snapshot(dir);
    let mut args = vec!["check", "--keep-free", "0"];
    args.extend_from_slice(flags);
    let checked = run(&args, archive, out, &[]);
    assert_ok(&checked);
    assert!(checked.stderr.is_empty(), "{}", stderr(&checked));
    assert_eq!(snapshot(dir), before, "check changed files or directories");
    assert_no_side_files(archive);
    checked
}

#[test]
fn check_describes_the_existing_file_policy() {
    for count in [0, 1, 3] {
        let (_tmp, archive, out) = check_setup(count);
        for flag in [
            None,
            Some("--replace"),
            Some("--skip-existing"),
            Some("--keep-both"),
        ] {
            let flags: Vec<_> = flag.into_iter().collect();
            let checked = check_untouched(&archive, &out, &flags);
            let said = String::from_utf8_lossy(&checked.stdout);
            let notes: Vec<_> = said
                .lines()
                .filter(|line| line.contains("note:") && line.contains("existing"))
                .collect();
            if count == 0 {
                assert!(notes.is_empty(), "{flag:?}: {said}");
                continue;
            }
            let noun = if count == 1 { "file" } else { "files" };
            let expected = match flag {
                Some("--skip-existing") => format!(
                    "note: {count} existing {noun} will be kept instead of the archive's copies"
                ),
                Some("--replace") => format!("note: {count} existing {noun} will be replaced"),
                Some("--keep-both") => {
                    let (copies, them) = if count == 1 {
                        ("copy", "it")
                    } else {
                        ("copies", "them")
                    };
                    format!(
                        "note: {count} existing {noun} will be kept, and the archive's {copies} \
                         added beside {them} under a new name such as name (2).ext"
                    )
                }
                _ => {
                    let verb = if count == 1 { "exists" } else { "exist" };
                    format!(
                        "note: {count} {noun} already {verb} in the destination; extract with \
                         --replace to replace existing files"
                    )
                }
            };
            assert_eq!(notes.len(), 1, "{flag:?}: {said}");
            assert_eq!(notes[0].trim(), expected, "{flag:?}");
        }
    }
}

#[test]
fn check_quiet_silences_every_existing_file_policy() {
    let (_tmp, archive, out) = check_setup(3);
    for flag in [None, Some("--replace"), Some("--skip-existing")] {
        let mut flags = vec!["--quiet"];
        flags.extend(flag);
        let checked = check_untouched(&archive, &out, &flags);
        assert!(checked.stdout.is_empty(), "{flag:?}");
    }
}

#[test]
fn check_json_keeps_its_schema_with_every_existing_file_policy() {
    use serde_json::Value;

    let (_tmp, archive, out) = check_setup(3);
    for quiet in [false, true] {
        for flag in [None, Some("--replace"), Some("--skip-existing")] {
            let mut flags = vec!["--json"];
            flags.extend(flag);
            if quiet {
                flags.push("--quiet");
            }
            let checked = check_untouched(&archive, &out, &flags);
            let document: Value = serde_json::from_slice(&checked.stdout).unwrap();
            assert_eq!(document["version"], 1, "{flag:?}, quiet={quiet}");
            let archives = document["archives"].as_array().unwrap();
            assert_eq!(archives.len(), 1, "{flag:?}, quiet={quiet}");
            let result = &archives[0];
            assert_eq!(result["error"], Value::Null, "{flag:?}, quiet={quiet}");
            let plan = &result["space_plan"];
            for field in ["needed_bytes", "available_bytes"] {
                assert!(plan[field].is_u64(), "{field}: {document}");
            }
            assert_eq!(plan["reserved_bytes"], 0, "{flag:?}, quiet={quiet}");
            for field in ["fits_in_place", "fits_with_archive_kept"] {
                assert!(plan[field].is_boolean(), "{field}: {document}");
            }
            assert_eq!(
                plan["in_place_refusal_reason"],
                Value::Null,
                "{flag:?}, quiet={quiet}"
            );
        }
    }
}

/// The archive's files where nothing was in the way, and the person's own
/// files everywhere else.
fn expected_skipping() -> Files {
    let mut all = files();
    all.extend(old());
    all
}

#[test]
fn skipping_keeps_existing_files_and_extracts_the_rest() {
    let (_tmp, archive, out) = setup();
    let run = skip(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        String::from_utf8_lossy(&run.stdout)
            .contains("3 existing files will be kept instead of the archive's copies"),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    assert_tree(&out, &expected_skipping());
    assert!(!out.join(ASIDE).exists());
    assert_consumed(&archive);
}

/// A crash anywhere, including while the kept files go back, never loses
/// one: a resume finishes putting them back.
#[test]
fn a_crashed_skipping_run_resumes() {
    let points = [
        ("set-aside", 1),
        ("after-journal", 2),
        ("settle", 0),
        ("settle", 1),
    ];
    for (point, after) in points {
        let (_tmp, archive, out) = setup();
        let after_s = after.to_string();
        let crashed = skip(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &after_s),
            ],
        );
        assert!(!crashed.status.success(), "{point}#{after} should crash");
        // The journal remembers the choice; the option is not needed again.
        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &expected_skipping());
        assert!(!out.join(ASIDE).exists(), "{point}#{after}");
        assert_no_side_files(&archive);
    }
}

#[test]
fn a_crashed_run_resumes() {
    let points = [
        ("set-aside", 0),
        ("set-aside", 2),
        ("before-flush", 0),
        ("before-flush", 3),
        ("mid-flush", 3),
        ("after-extract", 0),
        ("after-extract", 3),
        ("after-journal", 0),
        ("after-journal", 3),
    ];
    for (point, after) in points {
        let (_tmp, archive, out) = setup();
        let after_s = after.to_string();
        let crashed = replace(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &after_s),
            ],
        );
        assert!(!crashed.status.success(), "{point}#{after} should crash");
        assert!(out.join(ASIDE).is_dir(), "{point}#{after}");

        // The journal decides; the option is not needed again.
        let resumed = if after == 0 {
            replace(&archive, &out, &[])
        } else {
            extract(&archive, &out, &[])
        };
        assert_ok(&resumed);
        assert_tree(&out, &expected());
        assert!(!out.join(ASIDE).exists(), "{point}#{after}");
        assert_consumed(&archive);
    }
}

/// A run whose archive is moved or deleted partway through never pretends
/// to finish: it is refused until the archive comes back, and what it moved
/// aside waits in the folder instead of being deleted.
#[test]
fn a_missing_archive_is_refused_until_it_comes_back() {
    let (_tmp, archive, out) = setup();
    let crashed = replace(
        &archive,
        &out,
        &[
            ("HATCHZIP_CRASH_AT", "set-aside"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    let aside = out.join(ASIDE);
    assert!(aside.is_dir(), "nothing was moved aside");

    let saved = fs::read(&archive).unwrap();
    fs::remove_file(&archive).unwrap();
    let run = replace(&archive, &out, &[]);
    let text = stderr(&run);
    assert!(!run.status.success(), "{text}");
    assert!(text.contains("before the extraction finished"), "{text}");
    // The journal waits for the archive, and every file the person had is
    // either where it was or safe in the aside folder.
    assert!(archive.with_extension("zip.hatchzip").exists(), "journal");
    for (name, _) in old() {
        assert!(
            out.join(&name).exists() || aside.join(&name).exists(),
            "{name} was lost"
        );
    }

    // With the archive back, the same command finishes the run.
    fs::write(&archive, saved).unwrap();
    assert_ok(&replace(&archive, &out, &[]));
    assert_tree(&out, &expected());
    assert_consumed(&archive);
}

fn restore(archive: &Path, out: &Path) -> Output {
    run(&["restore"], archive, out, &[])
}

/// Every path the run had not committed gets its file back, byte for byte,
/// and the archive holds what is not extracted.
#[test]
fn restore_puts_the_replaced_files_back() {
    for (point, after) in [("set-aside", 1), ("before-flush", 0), ("after-extract", 0)] {
        let (_tmp, archive, out) = setup();
        let before = fs::read(&archive).unwrap();
        let crashed = replace(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ],
        );
        assert!(!crashed.status.success(), "{point}#{after} should crash");

        assert_ok(&restore(&archive, &out));
        for (name, data) in old() {
            assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{point}: {name}");
        }
        assert!(!out.join(ASIDE).exists(), "{point}");
        assert!(!out.join("game/data/b.pak").exists(), "{point}");
        // Nothing was committed, so nothing was cut off.
        assert_eq!(fs::read(&archive).unwrap(), before, "{point}");
        assert_no_side_files(&archive);
    }
}

/// A file extracted in place is the only copy of its entry once committed,
/// so the file it replaced stays aside and restore says where.
#[test]
fn restore_keeps_aside_what_a_committed_file_replaced() {
    let (_tmp, archive, out) = setup();
    let crashed = replace(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());

    let restored = restore(&archive, &out);
    assert_ok(&restored);
    let said = String::from_utf8_lossy(&restored.stdout).replace('\\', "/");
    assert!(
        said.contains(
            &format!("1 replaced file remains in {}", out.join(ASIDE).display()).replace('\\', "/")
        ),
        "{said}"
    );
    assert_eq!(
        fs::read(out.join("game/readme.txt")).unwrap(),
        files()["game/readme.txt"]
    );
    assert_eq!(
        fs::read(out.join(ASIDE).join("game/readme.txt")).unwrap(),
        old()["game/readme.txt"]
    );
    for name in ["game/data/a.pak", "game/many/f3", "mine.txt"] {
        assert_eq!(fs::read(out.join(name)).unwrap(), old()[name], "{name}");
    }
    assert_no_side_files(&archive);

    // The folder left behind is not taken over by the next run.
    let again = replace(&archive, &out, &[]);
    assert!(!again.status.success());
    assert!(stderr(&again).contains("already exists, so existing files cannot be moved there"));
}

/// A kept archive still holds every entry, so restore puts every replaced
/// file back, over what was extracted in its place.
#[test]
fn restoring_a_kept_archive_puts_every_file_back() {
    let (_tmp, archive, out) = setup();
    let before = fs::read(&archive).unwrap();
    let crashed = run(
        &["extract", "--replace", "--keep-archive", "--keep-free", "0"],
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert!(!crashed.status.success());

    assert_ok(&restore(&archive, &out));
    for (name, data) in old() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert!(!out.join(ASIDE).exists());
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_no_side_files(&archive);
}

/// A file the run committed and the person changed afterwards is theirs
/// now: restoring a kept archive leaves it, and the file it replaced stays
/// aside, with both named. A file the person put where an entry the run
/// had not committed yet was is left the same way.
#[test]
fn restoring_a_kept_archive_leaves_files_changed_after_the_run() {
    // An edit, and a cut that leaves the start of the archive's copy, which
    // a committed file, flushed before its commit, never is.
    for edit in [&b"my edit of the new readme\n"[..], &b"new "[..]] {
        let (_tmp, archive, out) = setup();
        let before = fs::read(&archive).unwrap();
        let crashed = run(
            &["extract", "--replace", "--keep-archive", "--keep-free", "0"],
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-extract"),
                ("HATCHZIP_CRASH_AFTER", "3"),
            ],
        );
        assert!(!crashed.status.success());
        // readme.txt, f5 and f4 are committed; f3 is extracted and not.
        assert_eq!(
            fs::read(out.join("game/many/f3")).unwrap(),
            files()["game/many/f3"]
        );
        fs::write(out.join("game/readme.txt"), edit).unwrap();
        fs::write(out.join("game/many/f3"), b"my own f3\n").unwrap();

        let restored = restore(&archive, &out);
        assert_ok(&restored);
        let said = String::from_utf8_lossy(&restored.stdout).replace('\\', "/");
        assert_eq!(fs::read(out.join("game/readme.txt")).unwrap(), edit);
        assert_eq!(fs::read(out.join("game/many/f3")).unwrap(), b"my own f3\n");
        assert_eq!(
            fs::read(out.join(ASIDE).join("game/readme.txt")).unwrap(),
            old()["game/readme.txt"]
        );
        assert_eq!(
            fs::read(out.join(ASIDE).join("game/many/f3")).unwrap(),
            old()["game/many/f3"]
        );
        assert!(
            said.contains("2 files changed after the run were left as they are"),
            "{said}"
        );
        assert!(
            said.contains("game/readme.txt") && said.contains("game/many/f3"),
            "{said}"
        );
        // Every other file the run replaced goes back.
        for name in ["game/data/a.pak", "mine.txt"] {
            assert_eq!(fs::read(out.join(name)).unwrap(), old()[name], "{name}");
        }
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert_no_side_files(&archive);
    }
}

#[test]
fn a_folder_and_a_file_never_replace_each_other() {
    let (_tmp, archive, out) = setup();
    let before = fs::read(&archive).unwrap();
    fs::create_dir_all(out.join("game/data/b.pak")).unwrap();
    let run = replace(&archive, &out, &[]);
    assert_refused_untouched(
        &run,
        &archive,
        &before,
        &out,
        "is a folder, but the archive has a file",
    );
    assert!(out.join("game/data/b.pak").is_dir());

    let (_tmp, archive, out) = setup();
    let before = fs::read(&archive).unwrap();
    fs::remove_dir_all(out.join("game/many")).unwrap();
    fs::write(out.join("game/many"), "a file, not a folder").unwrap();
    let run = replace(&archive, &out, &[]);
    assert_refused_untouched(&run, &archive, &before, &out, "requires a folder");
    assert_eq!(
        fs::read(out.join("game/many")).unwrap(),
        b"a file, not a folder"
    );
    assert_eq!(
        fs::read(out.join("game/readme.txt")).unwrap(),
        old()["game/readme.txt"]
    );
}

/// The folder of replaced files takes after the output, which can ignore case
/// where the folder they are in now doesn't. So two names it would make one
/// are refused before the first moves, while the second isn't left to fail
/// halfway. Pairs meet below `sub`, for `sub` to keep them apart: only the
/// output is told to ignore case.
#[test]
fn names_the_folder_of_replaced_files_would_make_one_are_refused() {
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    for (first, second) in [
        ("sub/Makefile", "sub/makefile"),
        // One is a file where the other needs a folder.
        ("sub/Game", "sub/game/inner.txt"),
        // Only folders differ, so a restore would put one file in the wrong one.
        ("sub/Game/a.txt", "sub/game/b.txt"),
    ] {
        eprintln!("{first} and {second}");
        let tmp = TempDir::new().unwrap();
        let files = Files::from([
            (first.to_string(), b"new first\n".to_vec()),
            (second.to_string(), b"new second\n".to_vec()),
        ]);
        let archive = zip_of(tmp.path(), "case.zip", &files);
        let out = tmp.path().join("out");
        let old = Files::from([
            (first.to_string(), b"old first\n".to_vec()),
            (second.to_string(), b"old second\n".to_vec()),
        ]);
        put(&out, &old);
        let before = fs::read(&archive).unwrap();

        let at = [("HATCHZIP_IGNORE_CASE_AT", out.to_str().unwrap())];
        let run = replace(&archive, &out, &at);
        assert_refused_untouched(&run, &archive, &before, &out, "differ only in case");
        for (name, data) in &old {
            assert_eq!(&fs::read(out.join(name)).unwrap(), data, "{name}");
        }

        assert_ok(&replace(&archive, &out, &[]));
        assert_tree(&out, &files);
    }
}

/// With one of the two in the output, there is only one name to move aside.
#[test]
fn one_name_of_a_case_pair_can_be_replaced_where_the_output_ignores_case() {
    let tmp = TempDir::new().unwrap();
    if !session::case_sensitive(tmp.path()) {
        return;
    }
    let files = Files::from([
        ("sub/Makefile".to_string(), b"upper\n".to_vec()),
        ("sub/makefile".to_string(), b"lower\n".to_vec()),
    ]);
    let archive = zip_of(tmp.path(), "case.zip", &files);
    let out = tmp.path().join("out");
    put(
        &out,
        &Files::from([("sub/Makefile".to_string(), b"old\n".to_vec())]),
    );
    let at = [("HATCHZIP_IGNORE_CASE_AT", out.to_str().unwrap())];
    assert_ok(&replace(&archive, &out, &at));
    assert_tree(&out, &files);
}

#[test]
fn an_archive_naming_the_folder_of_replaced_files_is_refused() {
    for name in [".hatchzip-replaced/x.txt", ".HatchZip-Replaced/x.txt"] {
        let tmp = TempDir::new().unwrap();
        let mut files = files();
        files.insert(name.into(), b"inside".to_vec());
        let archive = zip_of(tmp.path(), "patch.zip", &files);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        put(&out, &old());
        let run = replace(&archive, &out, &[]);
        assert_refused_untouched(
            &run,
            &archive,
            &before,
            &out,
            "uses the name .hatchzip-replaced",
        );
        assert_eq!(
            fs::read(out.join("game/readme.txt")).unwrap(),
            old()["game/readme.txt"]
        );
    }
}

/// A link at a replaced path is moved like a file; what it points to is
/// never read or written. A link on the way to one is refused.
#[cfg(unix)]
#[test]
fn links_are_moved_not_followed() {
    use std::os::unix::fs::symlink;

    let (tmp, archive, out) = setup();
    let outside = tmp.path().join("outside.pak");
    fs::write(&outside, "outside the output").unwrap();
    symlink(&outside, out.join("game/data/b.pak")).unwrap();
    assert_ok(&replace(&archive, &out, &[]));
    assert_tree(&out, &expected());
    assert!(!out.join(ASIDE).exists());
    assert!(
        !fs::symlink_metadata(out.join("game/data/b.pak"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(fs::read(&outside).unwrap(), b"outside the output");

    let (tmp, archive, out) = setup();
    let before = fs::read(&archive).unwrap();
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("f3"), "elsewhere").unwrap();
    fs::remove_dir_all(out.join("game/many")).unwrap();
    symlink(&elsewhere, out.join("game/many")).unwrap();
    let run = replace(&archive, &out, &[]);
    assert_refused_untouched(&run, &archive, &before, &out, "is a link");
    assert_eq!(fs::read(elsewhere.join("f3")).unwrap(), b"elsewhere");
    assert_eq!(
        fs::read(out.join("game/readme.txt")).unwrap(),
        old()["game/readme.txt"]
    );
}

/// A run killed right after the files chosen to keep went back, with a link
/// entry at one of their paths, resumes: the link pass leaves the kept file
/// alone instead of asking for it to move forever.
#[cfg(unix)]
#[test]
fn a_skipped_file_at_a_link_path_resumes() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    let tmp = TempDir::new().unwrap();
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default();
    z.start_file("a.txt", opts).unwrap();
    z.write_all(b"the archive's a\n").unwrap();
    z.add_symlink("d", "a.txt", opts).unwrap();
    let archive = tmp.path().join("linked.zip");
    fs::write(&archive, z.finish().unwrap().into_inner()).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("d"), b"the person's d\n").unwrap();

    let crashed = run(
        &["extract", "--skip-existing", "--keep-free", "0", "--yes"],
        &archive,
        &out,
        &[
            ("HATCHZIP_CRASH_AT", "settle"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed.status.success());
    assert_eq!(fs::read(out.join("d")).unwrap(), b"the person's d\n");

    let resumed = run(
        &["extract", "--skip-existing", "--keep-free", "0", "--yes"],
        &archive,
        &out,
        &[],
    );
    let text = stderr(&resumed);
    assert!(resumed.status.success(), "{text}");
    assert_eq!(fs::read(out.join("d")).unwrap(), b"the person's d\n");
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"the archive's a\n");
    assert_consumed(&archive);
}

fn linked_tar() -> (TempDir, PathBuf, PathBuf) {
    linked_tar_with_extra(false)
}

fn linked_tar_with_extra(extra: bool) -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("links.tar");
    let mut tar = tar::Builder::new(Vec::new());
    let mut file = tar::Header::new_gnu();
    file.set_size(7);
    file.set_mode(0o644);
    if extra {
        tar.append_data(&mut file, "extra", &b"another"[..])
            .unwrap();
    }
    tar.append_data(&mut file, "a", &b"archive"[..]).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    link.set_mode(0o644);
    tar.append_link(&mut link, "b", "a").unwrap();
    fs::write(&archive, tar.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::write(out.join("a"), b"mine").unwrap();

    (tmp, archive, out)
}

// Keep the real archive offsets and tail checksum, but write the policy and
// progress fields as 0.2.1 did, without backup identities or a link marker.
fn legacy_replace_fixture(archive: &Path, out: &Path, mixed: bool) {
    let first = replace(
        archive,
        out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
        ],
    );
    assert!(!first.status.success());
    let path = &side_files(archive)[0];
    let current: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(current["replace"]["moved"], true);
    let mut legacy = serde_json::json!({
        "version": 5, "format": "tar", "parts": current["parts"],
        "tail_start": current["tail_start"], "tail_crc": current["tail_crc"],
        "output": current["output"], "total_size": current["total_size"],
        "committed_len": current["committed_len"], "links": [], "resume": null,
        "replace": {"moved": true}
    });
    if mixed {
        legacy["version"] = 6.into();
        legacy["replace"]["both"] = serde_json::json!(["a"]);
    }
    fs::write(path, serde_json::to_vec(&legacy).unwrap()).unwrap();
}

fn unlinked_tar() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("x.tar");
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    for (name, bytes) in [("extra", b"another"), ("a", b"archive")] {
        let mut header = tar::Header::new_gnu();
        header.set_size(7);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, &bytes[..]).unwrap();
    }
    fs::write(&archive, tar.into_inner().unwrap()).unwrap();
    fs::write(out.join("extra"), b"my extra").unwrap();
    (tmp, archive, out)
}

#[test]
fn legacy_choices_preserve_unlisted_backups() {
    for choice in ["--keep-both", "--skip-existing"] {
        for renamed in [true, false] {
            let (tmp, archive, out) = unlinked_tar();
            let extract = |env: &[(&str, &str)]| {
                run(
                    &["extract", choice, "--keep-free", "0", "--yes"],
                    &archive,
                    &out,
                    env,
                )
            };
            let stopped = extract(&[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-extract"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ]);
            assert!(!stopped.status.success());
            let path = &side_files(&archive)[0];
            let mut journal: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(journal["version"], 6);
            journal
                .as_object_mut()
                .unwrap()
                .remove("links_retired_before_settle");
            fs::write(path, serde_json::to_vec(&journal).unwrap()).unwrap();
            let backup = out.join(ASIDE).join("a");
            if renamed {
                fs::rename(out.join(ASIDE).join("extra"), &backup).unwrap();
            } else {
                fs::write(&backup, b"my extra").unwrap();
            }
            let resumed = extract(&[]);
            assert!(!resumed.status.success(), "{choice}, renamed={renamed}");
            assert!(
                stderr(&resumed).contains("still holds files"),
                "{}",
                stderr(&resumed)
            );
            assert_eq!(fs::read(&backup).unwrap(), b"my extra");
            fs::rename(&backup, tmp.path().join("safe")).unwrap();
            assert_ok(&extract(&[]));
            assert_eq!(fs::read(out.join("a")).unwrap(), b"archive");
            assert_eq!(
                fs::read(out.join("extra")).unwrap(),
                if renamed {
                    &b"another"[..]
                } else {
                    &b"my extra"[..]
                }
            );
            assert_consumed(&archive);
        }
    }
}

#[test]
fn legacy_replace_discards_backups_only_for_plain_replace() {
    for mixed in [false, true] {
        let (tmp, archive, out) = unlinked_tar();
        if mixed {
            fs::write(out.join("a"), b"mine").unwrap();
        }
        legacy_replace_fixture(&archive, &out, mixed);
        if mixed {
            // Upgrading the link marker must not lose the old backup policy.
            let stopped = replace(
                &archive,
                &out,
                &[
                    ("HATCHZIP_CRASH_AT", "after-journal"),
                    ("HATCHZIP_BATCH_ENTRIES", "100"),
                ],
            );
            assert!(!stopped.status.success());
            let journal: serde_json::Value =
                serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
            assert_eq!(journal["done"], true);
            assert_eq!(journal["links_retired_before_settle"], true);
            let stopped = replace(&archive, &out, &[]);
            assert!(!stopped.status.success());
            assert!(stderr(&stopped).contains("still holds files"));
            let backup = out.join(ASIDE).join("extra");
            assert_eq!(fs::read(&backup).unwrap(), b"my extra");
            fs::rename(backup, tmp.path().join("safe")).unwrap();
        }
        assert_ok(&replace(&archive, &out, &[]));
        assert_eq!(fs::read(out.join("extra")).unwrap(), b"another");
        if mixed {
            assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
        }
        assert_eq!(
            fs::read(out.join(if mixed { "a (2)" } else { "a" })).unwrap(),
            b"archive"
        );
        assert!(!out.join(ASIDE).exists());
        assert_consumed(&archive);
    }
}

#[test]
fn legacy_replace_only_leaves_backups_involved_in_hard_links() {
    let (tmp, archive, out) = linked_tar_with_extra(true);
    fs::write(out.join("extra"), b"my extra").unwrap();
    legacy_replace_fixture(&archive, &out, false);
    let stopped = replace(&archive, &out, &[]);
    assert!(!stopped.status.success());
    assert!(
        stderr(&stopped).contains("outside the output folder"),
        "{}",
        stderr(&stopped)
    );
    assert!(!out.join(ASIDE).join("extra").exists());
    fs::rename(out.join(ASIDE).join("a"), tmp.path().join("saved")).unwrap();
    assert_ok(&replace(&archive, &out, &[]));
    assert_eq!(fs::read(tmp.path().join("saved")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("extra")).unwrap(), b"another");
    for name in ["a", "b"] {
        assert_eq!(fs::read(out.join(name)).unwrap(), b"archive");
    }
    assert_consumed(&archive);
}

#[test]
fn settlement_preserves_a_renamed_backup() {
    let (tmp, archive, out) = linked_tar_with_extra(true);
    fs::write(out.join("extra"), b"my extra").unwrap();
    let first = keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "settle")]);
    assert!(!first.status.success());
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    let aside = out.join(ASIDE);
    let saved = aside.join("extra.saved");
    fs::rename(aside.join("extra"), &saved).unwrap();
    let resumed = keep_both(&archive, &out, &[]);
    assert_eq!(fs::read(&saved).unwrap(), b"my extra");
    assert!(!resumed.status.success());
    assert!(stderr(&resumed).contains(ASIDE));
    assert!(stderr(&resumed).contains("outside the output folder"));
    assert!(!stderr(&resumed).contains("where they belong"));
    fs::rename(saved, tmp.path().join("saved")).unwrap();
    assert_ok(&keep_both(&archive, &out, &[]));
    assert_eq!(fs::read(tmp.path().join("saved")).unwrap(), b"my extra");
    assert_eq!(fs::read(out.join("extra")).unwrap(), b"another");
    assert_consumed(&archive);
}

#[test]
fn replace_leaves_a_substituted_backup_alone() {
    let (tmp, archive, out) = linked_tar();
    let first = replace(&archive, &out, &[("HATCHZIP_CRASH_AT", "after-set-aside")]);
    assert!(!first.status.success());
    let backup = out.join(ASIDE).join("a");
    fs::rename(&backup, tmp.path().join("saved")).unwrap();
    fs::write(&backup, b"new").unwrap();
    let resumed = replace(&archive, &out, &[]);
    assert!(!resumed.status.success());
    assert!(stderr(&resumed).contains(ASIDE));
    assert_eq!(fs::read(&backup).unwrap(), b"new");
    fs::remove_file(backup).unwrap();
    assert_ok(&replace(&archive, &out, &[]));
    assert_consumed(&archive);
}

#[test]
fn pending_targets_block_downgrade_during_restore() {
    let (_tmp, archive, out) = linked_tar();
    let first = run(
        &[
            "extract",
            "--keep-archive",
            "--keep-both",
            "--yes",
            "--keep-free",
            "0",
        ],
        &archive,
        &out,
        &[
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_BATCH_ENTRIES", "100"),
        ],
    );
    assert!(!first.status.success());
    let journal = || {
        serde_json::from_slice::<serde_json::Value>(&fs::read(&side_files(&archive)[0]).unwrap())
            .unwrap()
    };
    let before = journal();
    assert_eq!(before["done"], true);
    assert!(
        !run(
            &["restore"],
            &archive,
            &out,
            &[("HATCHZIP_CRASH_AT", "put-back")]
        )
        .status
        .success()
    );
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    assert_eq!(journal()["version"], 22);
    assert_eq!(before["version"], 22);
    assert_ok(&restore(&archive, &out));
}

fn make_legacy_commit(archive: &Path, out: &Path, batch: &str, done: bool) {
    assert!(
        !keep_both(
            archive,
            out,
            &[
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_BATCH_ENTRIES", batch)
            ]
        )
        .status
        .success()
    );
    let path = &side_files(archive)[0];
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(journal["done"].as_bool().unwrap_or(false), done);
    journal["version"] = 6.into();
    for key in [
        "links_retired_before_settle",
        "owned",
        "pending_base_version",
    ] {
        journal.as_object_mut().unwrap().remove(key);
    }
    fs::write(path, serde_json::to_vec(&journal).unwrap()).unwrap();
}

#[test]
fn legacy_commit_accepts_an_unrelated_collision() {
    let (_tmp, archive, out) = linked_tar_with_extra(true);
    fs::rename(out.join("a"), out.join("extra")).unwrap();
    make_legacy_commit(&archive, &out, "100", true);
    assert_ok(&keep_both(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("extra")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
    assert_consumed(&archive);
}

#[test]
fn legacy_partial_run_upgrades_at_the_final_commit() {
    let (_tmp, archive, out) = linked_tar();
    make_legacy_commit(&archive, &out, "1", false);
    assert!(
        !keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "after-journal")])
            .status
            .success()
    );
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
    assert_eq!(journal["done"], true);
    assert_eq!(journal["links_retired_before_settle"], true);
    assert_ok(&keep_both(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
}

#[test]
fn a_missing_original_during_set_aside_does_not_skip_a_hard_link() {
    let (tmp, archive, out) = linked_tar();
    fs::write(out.join("b"), b"old b").unwrap();
    let first = keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "set-aside")]);
    assert!(!first.status.success());
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
    assert_eq!(journal["links_retired_before_settle"], true);
    let remaining = if out.join("a").exists() { "a" } else { "b" };
    fs::rename(out.join(remaining), tmp.path().join("moved")).unwrap();
    assert_ok(&keep_both(&archive, &out, &[]));
    for name in ["a", "b"] {
        let extracted = if name == remaining {
            name.to_owned()
        } else {
            format!("{name} (2)")
        };
        assert_eq!(fs::read(out.join(extracted)).unwrap(), b"archive");
    }
    assert_consumed(&archive);
}

#[test]
fn a_legacy_run_stops_between_the_keep_both_renames() {
    let (_tmp, archive, out) = linked_tar();
    fs::write(out.join("a (2)"), b"occupied").unwrap();
    let first = keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "settle")]);
    assert!(!first.status.success());
    fs::rename(out.join("a"), out.join(ASIDE).join("a")).unwrap();
    legacy_links(&archive);
    assert_legacy_refusal(&archive, &out);
    assert_eq!(fs::read(out.join(ASIDE).join("a")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("a (2)")).unwrap(), b"occupied");
    assert_eq!(fs::read(out.join("a (3)")).unwrap(), b"archive");
    assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
}

#[test]
fn a_legacy_run_refuses_an_unrelated_file_at_the_hard_link() {
    let (_tmp, archive, out) = linked_tar();
    let first = keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "settle")]);
    assert!(!first.status.success());
    legacy_links(&archive);
    fs::remove_file(out.join("b")).unwrap();
    fs::write(out.join("b"), b"unrelated").unwrap();
    assert_legacy_refusal(&archive, &out);
    assert_eq!(fs::read(out.join("b")).unwrap(), b"unrelated");
    assert_eq!(fs::read(out.join("a (2)")).unwrap(), b"archive");
    assert!(side_files(&archive)[0].exists());
}

#[test]
fn a_legacy_resume_never_links_to_the_restored_original() {
    let (_tmp, archive, out) = linked_tar();
    assert!(
        !keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "settle")])
            .status
            .success()
    );
    legacy_links(&archive);
    fs::remove_file(out.join("b")).unwrap();
    assert_legacy_refusal(&archive, &out);
    assert!(!out.join("b").exists());
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("a (2)")).unwrap(), b"archive");
}

fn assert_legacy_refusal(archive: &Path, out: &Path) {
    let [journal, tail] = side_files(archive);
    let before = fs::read(&journal).unwrap();
    for refused in [keep_both(archive, out, &[]), restore(archive, out)] {
        assert!(!refused.status.success());
        let text = stderr(&refused);
        for name in [
            "links.tar.hatchzip",
            "links.tar.hatchzip-tail",
            ASIDE,
            "out/b",
            "rmdir",
            "restore cannot rebuild",
        ] {
            assert!(text.contains(name), "{text}");
        }
        assert_eq!(fs::read(&journal).unwrap(), before);
        assert!(archive.exists() && tail.exists());
    }
}

#[test]
fn a_deleted_link_is_not_replayed_after_settlement() {
    let (_tmp, archive, out) = linked_tar();
    let first = keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "settle")]);
    assert!(!first.status.success());
    fs::remove_file(out.join("b")).unwrap();
    assert_ok(&keep_both(&archive, &out, &[]));
    assert!(!out.join("b").exists());
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("a (2)")).unwrap(), b"archive");
    assert_consumed(&archive);
}

#[test]
fn a_legacy_link_matching_an_unrelated_numbered_file_is_refused() {
    let (_tmp, archive, out) = linked_tar();
    fs::write(out.join("a (2)"), b"occupied").unwrap();
    assert!(
        !keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "settle")])
            .status
            .success()
    );
    legacy_links(&archive);
    fs::remove_file(out.join("b")).unwrap();
    fs::write(out.join("b"), b"occupied").unwrap();
    assert_legacy_refusal(&archive, &out);
    assert_eq!(fs::read(out.join("b")).unwrap(), b"occupied");
    assert_eq!(fs::read(out.join("a (3)")).unwrap(), b"archive");
}

fn stop_kept_run(archive: &Path, out: &Path, point: &str) {
    let first = run(
        &[
            "extract",
            "--keep-archive",
            "--keep-both",
            "--yes",
            "--keep-free",
            "0",
        ],
        archive,
        out,
        &[("HATCHZIP_CRASH_AT", point)],
    );
    assert!(!first.status.success());
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap();
    assert_eq!(journal["links"], serde_json::json!([]));
    assert_eq!(journal["version"], 6);
}

#[test]
fn restore_resumes_after_put_back_with_published_links() {
    for then_extract in [false, true] {
        let (_tmp, archive, out) = linked_tar();
        let before = fs::read(&archive).unwrap();
        stop_kept_run(&archive, &out, "before-settle");
        let interrupted = run(
            &["restore"],
            &archive,
            &out,
            &[("HATCHZIP_CRASH_AT", "put-back")],
        );
        assert!(!interrupted.status.success());
        assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
        if then_extract {
            fs::remove_file(out.join("b")).unwrap();
            assert_ok(&keep_both(&archive, &out, &[]));
            assert!(!out.join("b").exists());
        } else {
            assert_ok(&restore(&archive, &out));
        }
        assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert_no_side_files(&archive);
    }
}

#[test]
fn a_kept_legacy_archive_can_discard_progress_with_restore() {
    let (_tmp, archive, out) = linked_tar();
    let before = fs::read(&archive).unwrap();
    stop_kept_run(&archive, &out, "settle");
    legacy_links(&archive);
    let refused = keep_both(&archive, &out, &[]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("hatchzip restore"),
        "{}",
        stderr(&refused)
    );
    assert_ok(&restore(&archive, &out));
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
    assert_no_side_files(&archive);
    assert!(!out.join(ASIDE).exists());
}

#[test]
fn a_link_already_moved_beside_its_original_is_not_made_twice() {
    let (_tmp, archive, out) = linked_tar();
    fs::write(out.join("b"), b"original b").unwrap();
    let first = keep_both(&archive, &out, &[("HATCHZIP_CRASH_AT", "before-settle")]);
    assert!(!first.status.success());
    fs::rename(out.join("b"), out.join("b (2)")).unwrap();
    assert_ok(&keep_both(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("b")).unwrap(), b"original b");
    assert_eq!(fs::read(out.join("b (2)")).unwrap(), b"archive");
    assert!(!out.join("b (3)").exists());
    assert_consumed(&archive);
}

#[test]
fn keep_both_resumes_after_the_final_commit_before_links() {
    let (_tmp, archive, out) = linked_tar();
    let first = keep_both(
        &archive,
        &out,
        &[
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_BATCH_ENTRIES", "100"),
        ],
    );
    assert!(!first.status.success());
    assert_eq!(fs::read(out.join("a")).unwrap(), b"archive");
    assert!(!out.join("b").exists());
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
    assert_eq!(journal["done"], true);
    assert_eq!(journal["links_retired_before_settle"], true);
    assert_eq!(journal["links"][0]["path"], "b");
    assert_ok(&keep_both(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("a (2)")).unwrap(), b"archive");
    assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(out.join("b")).unwrap().ino(),
            fs::metadata(out.join("a (2)")).unwrap().ino()
        );
    }
    assert!(!out.join(ASIDE).exists());
    assert_consumed(&archive);
}

#[test]
fn a_pending_hard_link_refuses_a_truncated_target() {
    let (_tmp, archive, out) = linked_tar();
    let first = keep_both(
        &archive,
        &out,
        &[
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_BATCH_ENTRIES", "100"),
        ],
    );
    assert!(!first.status.success());
    let target = out.join("a");
    assert_eq!(fs::read(&target).unwrap(), b"archive");
    let journal = fs::read(&side_files(&archive)[0]).unwrap();
    let remaining = fs::read(&archive).unwrap();
    fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_len(0)
        .unwrap();
    let resumed = keep_both(&archive, &out, &[]);
    assert!(!resumed.status.success());
    assert!(stderr(&resumed).contains("not the file this extraction recorded"));

    // A same-length edit preserves the file number too. Set a distinct
    // timestamp explicitly even on disks with coarse write times.
    fs::write(&target, b"changed").unwrap();
    fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
        .unwrap();
    let edited = keep_both(&archive, &out, &[]);
    assert!(!edited.status.success());
    assert!(stderr(&edited).contains("changed since extraction"));
    assert_eq!(fs::read(&archive).unwrap(), remaining);
    assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal);
    assert_eq!(fs::read(out.join(ASIDE).join("a")).unwrap(), b"mine");
    assert!(!out.join("b").exists());
    assert!(!out.join("a (2)").exists());
}

#[test]
fn a_stop_before_the_link_checkpoint_cannot_publish_a_substituted_target() {
    let (_tmp, archive, out) = linked_tar();
    let first = keep_both(
        &archive,
        &out,
        &[
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_BATCH_ENTRIES", "100"),
        ],
    );
    assert!(!first.status.success());
    assert_eq!(fs::read(out.join("a")).unwrap(), b"archive");
    fs::rename(out.join("a"), out.join("saved")).unwrap();
    fs::write(out.join("a"), b"another file").unwrap();
    let before = fs::read(&side_files(&archive)[0]).unwrap();
    for refused in [keep_both(&archive, &out, &[]), restore(&archive, &out)] {
        assert!(!refused.status.success());
        assert!(stderr(&refused).contains("not the file this extraction recorded"));
        assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), before);
    }
    assert!(!out.join("b").exists());
    assert_eq!(fs::read(out.join(ASIDE).join("a")).unwrap(), b"mine");
}

fn legacy_links(archive: &Path) {
    let path = &side_files(archive)[0];
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(journal["links"], serde_json::json!([]));
    journal
        .as_object_mut()
        .unwrap()
        .remove("links_retired_before_settle");
    journal["links"] = serde_json::json!([{"path":"b", "target":"a", "hard":true}]);
    fs::write(path, serde_json::to_vec(&journal).unwrap()).unwrap();
}

#[test]
fn keep_both_reports_a_zip_symlink_to_a_renamed_target() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    for point in ["", "settle"] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("links.zip");
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        z.start_file("a ", opts).unwrap();
        z.write_all(b"archive").unwrap();
        z.add_symlink("b", "a ", opts).unwrap();
        fs::write(&archive, z.finish().unwrap().into_inner()).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("a_"), b"mine").unwrap();
        let args = [
            "extract",
            "--keep-both",
            "--rename-trailing",
            "--yes",
            "--keep-free",
            "0",
        ];
        if !point.is_empty() {
            let first = run(&args, &archive, &out, &[("HATCHZIP_CRASH_AT", point)]);
            assert!(!first.status.success());
        }
        let done = run(&args, &archive, &out, &[]);
        assert_ok(&done);
        let text = String::from_utf8_lossy(&done.stdout);
        if point.is_empty() {
            assert!(
                text.contains("1 symbolic link still points to a path that was renamed"),
                "{text}"
            );
        } else {
            assert!(
                stderr(&done).contains("Check any symbolic links"),
                "{}",
                stderr(&done)
            );
        }
        assert_eq!(fs::read(out.join("a_")).unwrap(), b"mine");
        assert_eq!(fs::read(out.join("a_ (2)")).unwrap(), b"archive");
        assert_consumed(&archive);
    }
}

#[test]
fn a_hard_link_survives_putting_its_target_back() {
    for (choice, point, legacy) in [
        ("--keep-both", "settle", false),
        ("--keep-both", "before-settle", false),
        ("--keep-both", "settle", true),
        ("--skip-existing", "settle", false),
        ("--replace", "settle", false),
    ] {
        let (_tmp, archive, out) = linked_tar();
        let args = ["extract", choice, "--yes", "--keep-free", "0"];
        let first = run(
            &args,
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        if choice == "--replace" {
            // Nothing goes back, so this run never hits the crash point.
            assert_ok(&first);
        } else {
            assert!(!first.status.success());
            let original = if point == "before-settle" {
                out.join(ASIDE).join("a")
            } else {
                out.join("a")
            };
            assert_eq!(fs::read(original).unwrap(), b"mine");
            assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
            let journal: serde_json::Value =
                serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
            assert_eq!(journal["links"], serde_json::json!([]));
            if legacy {
                legacy_links(&archive);
                assert_legacy_refusal(&archive, &out);
                continue;
            }
            assert_ok(&run(&args, &archive, &out, &[]));
            assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
        }
        assert_eq!(fs::read(out.join("b")).unwrap(), b"archive");
        if choice != "--skip-existing" {
            let target = if choice == "--keep-both" {
                "a (2)"
            } else {
                "a"
            };
            assert_eq!(fs::read(out.join(target)).unwrap(), b"archive");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let ino = |name: &str| fs::metadata(out.join(name)).unwrap().ino();
                assert_eq!(ino("b"), ino(target));
            }
        }
        assert!(!out.join(ASIDE).exists());
        assert_consumed(&archive);
    }
}

fn keep_both(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    run(
        &["extract", "--keep-both", "--keep-free", "0", "--yes"],
        archive,
        out,
        env,
    )
}

/// Every file of the archive, with the ones that were in the way under
/// `name (2).ext`, and the person's files under their own names.
fn expected_both() -> Files {
    let old = old();
    let mut all = Files::new();
    for (name, data) in files() {
        if old.contains_key(&name) {
            let path = Path::new(&name);
            let stem = path.file_stem().unwrap().to_str().unwrap();
            let beside = match path.extension() {
                Some(ext) => format!("{stem} (2).{}", ext.to_str().unwrap()),
                None => format!("{stem} (2)"),
            };
            let beside = path.with_file_name(beside);
            all.insert(beside.to_str().unwrap().replace('\\', "/"), data);
        } else {
            all.insert(name, data);
        }
    }
    all.extend(old);
    all
}

#[test]
fn keeping_both_adds_the_archives_copies_beside_existing_files() {
    let (_tmp, archive, out) = setup();
    let run = keep_both(&archive, &out, &[]);
    assert_ok(&run);
    let said = String::from_utf8_lossy(&run.stdout);
    assert!(
        said.contains(
            "3 existing files will be kept, and the archive's copies added beside them under \
             a new name such as name (2).ext"
        ),
        "{said}"
    );
    let expected = expected_both();
    assert_eq!(expected["game/readme (2).txt"], b"new readme\n");
    assert_eq!(expected["game/many/f3 (2)"], b"file 3\n");
    assert_tree(&out, &expected);
    assert!(!out.join(ASIDE).exists());
    assert_consumed(&archive);
}

#[test]
fn keeping_both_takes_the_first_free_number() {
    let (_tmp, archive, out) = setup();
    fs::write(out.join("game/readme (2).txt"), b"taken\n").unwrap();
    assert_ok(&keep_both(&archive, &out, &[]));
    assert_eq!(
        fs::read(out.join("game/readme.txt")).unwrap(),
        b"old readme\n"
    );
    assert_eq!(
        fs::read(out.join("game/readme (2).txt")).unwrap(),
        b"taken\n"
    );
    assert_eq!(
        fs::read(out.join("game/readme (3).txt")).unwrap(),
        b"new readme\n"
    );
    assert_consumed(&archive);
}

/// Killed at both commit points and between the two renames that put each
/// kept file back, a run resumes to the same files.
#[test]
fn a_crashed_keep_both_run_resumes() {
    let points = [
        ("set-aside", 1),
        ("after-extract", 0),
        ("after-extract", 3),
        ("after-journal", 0),
        ("after-journal", 3),
        ("settle", 0),
        ("settle", 1),
    ];
    for (point, after) in points {
        let (_tmp, archive, out) = setup();
        let after_s = after.to_string();
        let crashed = keep_both(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &after_s),
            ],
        );
        assert!(!crashed.status.success(), "{point}#{after} should crash");
        // The journal remembers the choice; the option is not needed again.
        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &expected_both());
        assert!(!out.join(ASIDE).exists(), "{point}#{after}");
        assert_consumed(&archive);
    }
}

#[test]
fn keep_both_cannot_be_combined_with_the_other_choices() {
    let (_tmp, archive, out) = setup();
    let before = fs::read(&archive).unwrap();
    for other in ["--replace", "--skip-existing", "--skip-damaged"] {
        let run = run(
            &["extract", "--keep-both", other, "--yes"],
            &archive,
            &out,
            &[],
        );
        assert!(!run.status.success(), "{other}");
        assert!(
            stderr(&run).contains("cannot be used with"),
            "{}",
            stderr(&run)
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert_no_side_files(&archive);
    }
}

/// Whether `dir` finds a file by a name spelt in another case, as APFS and
/// NTFS do by default.
fn ignores_case(dir: &Path) -> bool {
    let probe = dir.join("case-probe");
    fs::write(&probe, b"").unwrap();
    let found = dir.join("CASE-PROBE").exists();
    fs::remove_file(probe).unwrap();
    found
}

/// The names in `dir`, as they are on disk.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// On a volume that ignores case, the archive's `docs/b.txt` finds the
/// person's `docs/B.TXT`. The refusal names the file that is there, and a
/// file kept by "Skip" or "Keep both" keeps the name it had, also when the
/// run is killed while moving it aside or putting it back and resumed.
#[test]
fn a_kept_file_keeps_its_name_as_it_is_on_disk() {
    let tmp = TempDir::new().unwrap();
    if !ignores_case(tmp.path()) {
        eprintln!("SKIPPED: the temporary folder keeps case apart");
        return;
    }
    let files = Files::from([
        ("docs/b.txt".to_string(), b"the archive's b\n".to_vec()),
        ("docs/c.txt".to_string(), b"the archive's c\n".to_vec()),
    ]);
    let setup = |tmp: &TempDir| {
        let archive = zip_of(tmp.path(), "case.zip", &files);
        let out = tmp.path().join("out");
        put(
            &out,
            &Files::from([("docs/B.TXT".to_string(), b"mine\n".to_vec())]),
        );
        (archive, out)
    };

    let (archive, out) = setup(&tmp);
    let before = fs::read(&archive).unwrap();
    let refused = extract(&archive, &out, &[]);
    assert_refused_untouched(
        &refused,
        &archive,
        &before,
        &out,
        "docs/B.TXT already exists",
    );

    for flag in ["--skip-existing", "--keep-both"] {
        let mut want = vec!["B.TXT", "c.txt"];
        if flag == "--keep-both" {
            want.insert(1, "b (2).txt");
        }
        for (point, after) in [("", 0), ("set-aside", 0), ("settle", 0)] {
            let tmp = TempDir::new().unwrap();
            let (archive, out) = setup(&tmp);
            let args = ["extract", flag, "--keep-free", "0", "--yes"];
            if point.is_empty() {
                assert_ok(&run(&args, &archive, &out, &[]));
            } else {
                let after = after.to_string();
                let crashed = run(
                    &args,
                    &archive,
                    &out,
                    &[
                        ("HATCHZIP_CRASH_AT", point),
                        ("HATCHZIP_CRASH_AFTER", &after),
                    ],
                );
                assert!(!crashed.status.success(), "{flag} {point} should crash");
                assert_ok(&extract(&archive, &out, &[]));
            }
            let docs = out.join("docs");
            assert_eq!(names_in(&docs), want, "{flag} {point}");
            assert_eq!(fs::read(docs.join("B.TXT")).unwrap(), b"mine\n");
            assert_eq!(fs::read(docs.join("c.txt")).unwrap(), b"the archive's c\n");
            if flag == "--keep-both" {
                assert_eq!(
                    fs::read(docs.join("b (2).txt")).unwrap(),
                    b"the archive's b\n"
                );
            }
            assert!(!out.join(ASIDE).exists(), "{flag} {point}");
            assert_consumed(&archive);
        }
    }
}

/// The files of the person's that "Skip" or "Keep both" set aside go back
/// to their paths when the extraction is restored. A file extracted in
/// place is the only copy of its entry once committed, so it stays, beside
/// the person's under `name (2).ext`. Killed while it puts them back, the
/// restore runs again, or the extraction resumes, to the same files.
#[test]
fn restore_puts_back_the_files_kept_aside() {
    for flag in ["--keep-both", "--skip-existing"] {
        for (point, after) in [("", 0), ("put-back", 0), ("put-back", 1)] {
            for then_extract in [false, true] {
                if point.is_empty() && then_extract {
                    continue;
                }
                let at = format!("{flag} {point}#{after} then_extract={then_extract}");
                let (_tmp, archive, out) = setup();
                let crashed = run(
                    &["extract", flag, "--keep-free", "0", "--yes"],
                    &archive,
                    &out,
                    &[
                        ("HATCHZIP_BATCH_ENTRIES", "1"),
                        ("HATCHZIP_CRASH_AT", "after-journal"),
                    ],
                );
                assert!(!crashed.status.success(), "{at}");

                let restored = if point.is_empty() {
                    restore(&archive, &out)
                } else {
                    let after = after.to_string();
                    let crashed = run(
                        &["restore"],
                        &archive,
                        &out,
                        &[
                            ("HATCHZIP_CRASH_AT", point),
                            ("HATCHZIP_CRASH_AFTER", &after),
                        ],
                    );
                    assert!(!crashed.status.success(), "{at}");
                    if then_extract {
                        // The journal still has the choice, so the run
                        // finishes as one that was never restored.
                        assert_ok(&extract(&archive, &out, &[]));
                        let mut want = match flag {
                            "--keep-both" => expected_both(),
                            _ => expected_skipping(),
                        };
                        if flag == "--skip-existing" {
                            // Committed before the restore, which kept it.
                            want.insert("game/readme (2).txt".into(), b"new readme\n".to_vec());
                        }
                        assert_tree(&out, &want);
                        assert!(!out.join(ASIDE).exists(), "{at}");
                        assert_consumed(&archive);
                        continue;
                    }
                    restore(&archive, &out)
                };
                assert_ok(&restored);
                for (name, data) in old() {
                    assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{at}: {name}");
                }
                assert_eq!(
                    fs::read(out.join("game/readme (2).txt")).unwrap(),
                    b"new readme\n",
                    "{at}"
                );
                assert!(!out.join(ASIDE).exists(), "{at}");
                let said = String::from_utf8_lossy(&restored.stdout).replace('\\', "/");
                if point.is_empty() {
                    assert!(said.contains("readme (2).txt"), "{at}: {said}");
                }
                assert!(!said.contains("replaced file"), "{at}: {said}");
                assert_no_side_files(&archive);

                // What the restored archive holds extracts beside them.
                assert_ok(&keep_both(&archive, &out, &[]));
                let mut want = expected_both();
                want.insert("mine.txt".into(), old()["mine.txt"].clone());
                assert_tree(&out, &want);
                assert_consumed(&archive);
            }
        }
    }
}

/// An archive's copy moved aside by a restore takes no name of an entry
/// still in the archive, which a later run extracts there.
#[test]
fn restore_moves_no_copy_to_the_name_of_an_entry_left() {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([
        (
            "docs/b (2).txt".to_string(),
            b"the archive's b (2)\n".to_vec(),
        ),
        // Last, so the first one committed.
        ("docs/b.txt".to_string(), b"the archive's b\n".to_vec()),
    ]);
    let archive = zip_of(tmp.path(), "names.zip", &files);
    let out = tmp.path().join("out");
    put(
        &out,
        &Files::from([("docs/b.txt".to_string(), b"mine\n".to_vec())]),
    );
    let crashed = keep_both(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    assert_ok(&restore(&archive, &out));
    let docs = out.join("docs");
    assert_eq!(names_in(&docs), ["b (3).txt", "b.txt"]);
    assert_eq!(fs::read(docs.join("b.txt")).unwrap(), b"mine\n");
    assert_eq!(
        fs::read(docs.join("b (3).txt")).unwrap(),
        b"the archive's b\n"
    );
    assert!(!out.join(ASIDE).exists());

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        fs::read(docs.join("b (2).txt")).unwrap(),
        b"the archive's b (2)\n"
    );
    assert_consumed(&archive);
}

/// On a volume that ignores case, a restore puts the person's `B.TXT` back
/// under that name, over the archive's `b.txt` or beside it, whether the
/// archive was kept or extracted in place, also when killed while doing so
/// and run again.
#[test]
fn restore_gives_a_kept_file_back_its_own_name() {
    let tmp = TempDir::new().unwrap();
    if !ignores_case(tmp.path()) {
        eprintln!("SKIPPED: the temporary folder keeps case apart");
        return;
    }
    let files = Files::from([
        ("docs/a.txt".to_string(), b"the archive's a\n".to_vec()),
        // Last, so the first one committed.
        ("docs/b.txt".to_string(), b"the archive's b\n".to_vec()),
    ]);
    for flag in ["--keep-both", "--skip-existing"] {
        for kept in [false, true] {
            for (point, after) in [("", 0), ("put-back", 0), ("put-back", 1)] {
                let at = format!("{flag} kept={kept} {point}#{after}");
                let tmp = TempDir::new().unwrap();
                let archive = zip_of(tmp.path(), "case.zip", &files);
                let before = fs::read(&archive).unwrap();
                let out = tmp.path().join("out");
                put(
                    &out,
                    &Files::from([("docs/B.TXT".to_string(), b"mine\n".to_vec())]),
                );
                let mut args = vec!["extract", flag, "--keep-free", "0", "--yes"];
                if kept {
                    args.push("--keep-archive");
                }
                let crashed = run(
                    &args,
                    &archive,
                    &out,
                    &[
                        ("HATCHZIP_BATCH_ENTRIES", "1"),
                        ("HATCHZIP_CRASH_AT", "after-journal"),
                    ],
                );
                assert!(!crashed.status.success(), "{at}");
                if !point.is_empty() {
                    let after = after.to_string();
                    let crashed = run(
                        &["restore"],
                        &archive,
                        &out,
                        &[
                            ("HATCHZIP_CRASH_AT", point),
                            ("HATCHZIP_CRASH_AFTER", &after),
                        ],
                    );
                    assert!(!crashed.status.success(), "{at}");
                }
                assert_ok(&restore(&archive, &out));
                let docs = out.join("docs");
                let want: &[&str] = match kept {
                    // The archive holds the copy that was extracted.
                    true => &["B.TXT"],
                    false => &["B.TXT", "b (2).txt"],
                };
                assert_eq!(names_in(&docs), want, "{at}");
                assert_eq!(fs::read(docs.join("B.TXT")).unwrap(), b"mine\n", "{at}");
                if !kept {
                    assert_eq!(
                        fs::read(docs.join("b (2).txt")).unwrap(),
                        b"the archive's b\n",
                        "{at}"
                    );
                } else {
                    assert_eq!(fs::read(&archive).unwrap(), before, "{at}");
                }
                assert!(!out.join(ASIDE).exists(), "{at}");
                assert_no_side_files(&archive);
            }
        }
    }
}

#[test]
fn merge_restore_preserves_both_versions_in_place_and_the_original_when_kept() {
    for keep in [true, false] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("photo.jpg"), b"first").unwrap();
        let a = zip_of(
            dir,
            "a.zip",
            &Files::from([
                ("a.txt".into(), b"left".to_vec()),
                ("photo.jpg".into(), b"later".to_vec()),
            ]),
        );
        let b = zip_of(
            dir,
            "b.zip",
            &Files::from([("b.txt".into(), b"next".to_vec())]),
        );
        let before = common::snapshot(&a);
        let untouched = common::snapshot(&b);
        let mut args = vec![
            "extract",
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-both",
            "--keep-free",
            "0",
            "--yes",
        ];
        if keep {
            args.push("--keep-archive");
        }
        let crashed = hatchzip(
            &args,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
            ],
        );
        assert!(!crashed.status.success());
        assert_eq!(fs::read(out.join("photo.jpg")).unwrap(), b"later");
        let journal: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("a.zip.hatchzip")).unwrap()).unwrap();
        assert_eq!(journal["version"], 21);
        assert_ok(&restore(&a, &out));
        assert_eq!(fs::read(out.join("photo.jpg")).unwrap(), b"first");
        if keep {
            assert_unchanged(&before);
            assert!(!out.join("photo (2).jpg").exists());
        } else {
            assert_eq!(fs::read(out.join("photo (2).jpg")).unwrap(), b"later");
        }
        assert_unchanged(&untouched);
        assert!(!out.join(ASIDE).exists());
        assert_no_side_files(&a);
    }
}

#[test]
fn merged_case_variants_keep_the_original_spelling() {
    for same in [true, false] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        if !ignores_case(dir) {
            return;
        }
        let out = dir.join("out");
        let zip = |name, path: &str, bytes: &[u8]| {
            zip_of(dir, name, &Files::from([(path.into(), bytes.to_vec())]))
        };
        let a = zip("a.zip", "Photo.jpg", b"first");
        let b = zip("b.zip", "photo.JPG", if same { b"first" } else { b"later" });
        assert_ok(&hatchzip(
            &[
                "extract",
                a.to_str().unwrap(),
                b.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
                "--keep-both",
                "--keep-free",
                "0",
                "--yes",
            ],
            &[],
        ));
        let album: Vec<_> = names_in(&out)
            .into_iter()
            .filter(|n| out.join(n).is_file())
            .collect();
        assert_eq!(fs::read(out.join("Photo.jpg")).unwrap(), b"first");
        if same {
            assert_eq!(album, ["Photo.jpg"]);
        } else {
            assert_eq!(album, ["Photo.jpg", "photo (2).JPG"]);
            assert_eq!(fs::read(out.join("photo (2).JPG")).unwrap(), b"later");
        }
        assert_consumed(&a);
        assert_consumed(&b);
    }
}

fn changed_skip(point: &str, edit: &str) {
    let (tmp, archive, out) = unlinked_tar();
    if edit == "legacy" {
        // With no records every occupied Skip path needs manual recovery.
        fs::remove_file(out.join("extra")).unwrap();
    }
    fs::write(out.join("a"), b"mine").unwrap();
    let crash = skip(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(aborted(&crash), "{}", stderr(&crash));
    let progress = &side_files(&archive)[0];
    let mut journal: serde_json::Value =
        serde_json::from_slice(&fs::read(progress).unwrap()).unwrap();
    assert_eq!(journal["version"], 24);
    assert_eq!(journal["base_version"], 6);
    if edit == "legacy" {
        journal["version"] = journal
            .as_object_mut()
            .unwrap()
            .remove("base_version")
            .unwrap();
        journal.as_object_mut().unwrap().remove("skip_outputs");
        fs::write(progress, serde_json::to_vec(&journal).unwrap()).unwrap();
    }
    let name = ["a", "extra"]
        .into_iter()
        .find(|n| out.join(ASIDE).join(n).exists())
        .unwrap();
    let path = out.join(name);
    let saved = out.join(ASIDE).join(name);
    let original = fs::read(&saved).unwrap();
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    if edit == "recreate" {
        fs::remove_file(&path).unwrap();
    }
    let bytes = if edit == "truncate" {
        &b"x"[..]
    } else {
        b"changed"
    };
    fs::write(&path, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    for _ in 0..2 {
        let resumed = skip(&archive, &out, &[]);
        assert_eq!(fs::read(&path).unwrap(), bytes, "{edit} after {point}");
        assert_eq!(fs::read(&saved).unwrap(), original);
        let message = stderr(&resumed);
        assert!(
            !resumed.status.success()
                && message.contains(&format!("{ASIDE}/{name}"))
                && message.contains(&format!("out/{name}")),
            "{message}"
        );
    }
    fs::rename(&path, tmp.path().join("rescued")).unwrap();
    assert_ok(&skip(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("a")).unwrap(), b"mine");
    let extra = if edit == "legacy" {
        &b"another"[..]
    } else {
        b"my extra"
    };
    assert_eq!(fs::read(out.join("extra")).unwrap(), extra);
    assert_consumed(&archive);
}

#[test]
fn skip_checks_edits_during_settlement() {
    for edit in ["same size", "truncate", "recreate"] {
        changed_skip("settle", edit);
    }
}

#[test]
fn skip_checks_edits_before_settlement() {
    // The first batch is already committed when the second one starts.
    changed_skip("after-journal", "same size");
    for edit in ["same size", "truncate", "recreate", "legacy"] {
        changed_skip("before-settle", edit);
    }
}

#[test]
fn skip_checks_edits_after_repeated_settlement_crashes() {
    let (_tmp, archive, out) = setup();
    fs::write(out.join("game/many/f4"), b"four").unwrap();
    for after in ["1", "0"] {
        let crash = skip(
            &archive,
            &out,
            &[
                ("HATCHZIP_CRASH_AT", "settle"),
                ("HATCHZIP_CRASH_AFTER", after),
            ],
        );
        assert!(aborted(&crash));
    }
    let name = files()
        .into_keys()
        .find(|n| out.join(ASIDE).join(n).is_file())
        .unwrap();
    let path = out.join(&name);
    fs::write(&path, b"changed").unwrap();
    let resumed = skip(&archive, &out, &[]);
    assert_eq!(fs::read(&path).unwrap(), b"changed");
    assert!(!resumed.status.success());
    assert!(out.join(ASIDE).join(name).is_file());
}
