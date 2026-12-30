//! `--parts`: a split archive whose parts are in different folders, given
//! one by one. Every part is freed where it is, a resume goes on with the
//! parts where the run found them, and a part that can't be found stops the
//! run before anything is touched.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

fn files() -> Files {
    let mut files = Files::new();
    for i in 0..6 {
        files.insert(format!("game/data/block{i}.pak"), noise(60_000, i + 1));
    }
    files.insert("game/readme.txt".into(), b"read me\n".repeat(500));
    files.insert("game/empty.txt".into(), Vec::new());
    files
}

/// Makes a set in `a` and `b` under the folder given, and returns its first
/// part and every part.
type Build = fn(&Path) -> (PathBuf, Vec<PathBuf>);

/// `a/game.7z.001` and `.002` and `b/game.7z.003` and `.004`, with three
/// solid blocks across them. Returns the first part and every part.
fn sevenz_across(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let (a, b) = (root.join("a"), root.join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let archive = sevenz_of(&a, "game.7z", &files(), true);
    let first = split_up(&archive, 4);
    let mut parts = vec![first.clone(), a.join("game.7z.002")];
    for n in ["game.7z.003", "game.7z.004"] {
        fs::rename(a.join(n), b.join(n)).unwrap();
        parts.push(b.join(n));
    }
    (first, parts)
}

/// A native split ZIP with its `.z01` in `a` and every later segment, the
/// `.zip` included, in `b`.
fn split_zip_across(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let (a, b) = (root.join("a"), root.join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let split = Split {
        size: 100_000,
        ..Split::default()
    };
    let first = split_zip_of(&a, &files(), &split);
    let all = split_zip_parts(&first);
    assert!(all.len() >= 4, "{all:?}");
    let mut parts = vec![first.clone()];
    for p in &all[1..] {
        let moved = b.join(p.file_name().unwrap());
        fs::rename(p, &moved).unwrap();
        parts.push(moved);
    }
    (first, parts)
}

/// A ZIP cut into `a/game.zip.001` and `.002` and `b/game.zip.003` and
/// `.004`. Its first entry starts at the first byte, so a run empties the
/// first part before it removes it.
fn numbered_zip_across(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let (a, b) = (root.join("a"), root.join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let first = split_up(&zip_of(&a, "game.zip", &files()), 4);
    let mut parts = vec![first.clone(), a.join("game.zip.002")];
    for n in ["game.zip.003", "game.zip.004"] {
        fs::rename(a.join(n), b.join(n)).unwrap();
        parts.push(b.join(n));
    }
    (first, parts)
}

fn run(args: &[&Path], out: &Path, env: &[(&str, &str)]) -> Output {
    let mut argv = vec!["extract", "--parts", "--keep-free", "0", "--yes"];
    let out = out.to_str().unwrap();
    argv.extend(["-o", out]);
    let paths: Vec<&str> = args.iter().map(|p| p.to_str().unwrap()).collect();
    argv.extend(paths);
    hatchzip(&argv, env)
}

fn assert_all_gone(first: &Path, parts: &[PathBuf]) {
    for p in parts {
        assert!(!p.exists(), "{} should be gone", p.display());
    }
    assert_no_side_files(first);
}

#[test]
fn a_7z_set_split_across_folders_is_extracted_and_every_part_freed() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    let out = tmp.path().join("out");
    // The later part first: the order does not matter, and `.004` is
    // found next to the `.003` given.
    let done = run(&[&parts[2], &first], &out, &[]);
    assert_ok(&done);
    assert_tree(&out, &files());
    assert_all_gone(&first, &parts);
}

#[test]
fn a_split_zip_across_folders_is_extracted_and_every_part_freed() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = split_zip_across(tmp.path());
    let out = tmp.path().join("out");
    let args = [
        "check",
        "--parts",
        "--keep-archive",
        "--keep-free",
        "0",
        first.to_str().unwrap(),
        parts[1].to_str().unwrap(),
    ];
    let preview = hatchzip(&args, &[]);
    assert_ok(&preview);
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("in-place unavailable"));
    let mut json = args.to_vec();
    json.push("--json");
    let preview = hatchzip(&json, &[]);
    assert_ok(&preview);
    let doc: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    let plan = &doc["archives"][0]["space_plan"];
    assert!(plan["in_place_refusal_reason"].is_null());
    assert!(plan["fit"]["in_place_refusal_reason"].is_null());
    let done = run(&[&first, &parts[1]], &out, &[]);
    assert_ok(&done);
    assert_tree(&out, &files());
    assert_all_gone(&first, &parts);
    assert!(!tmp.path().join("a/game.zip.hatchzip").exists());
}

/// The first part of a `.zip.001` set is emptied before it is removed, and
/// an empty first part is still the run's own.
#[test]
fn a_numbered_zip_across_folders_is_extracted_and_every_part_freed() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = numbered_zip_across(tmp.path());
    let out = tmp.path().join("out");
    assert_ok(&run(&[&first, &parts[2]], &out, &[]));
    assert_tree(&out, &files());
    assert_all_gone(&first, &parts);
}

/// Killed after each commit at both crash points, then the same command
/// again: the output is whole and every part in both folders is gone.
#[test]
fn a_set_across_folders_resumes_after_a_crash_at_any_point() {
    let builds: [Build; 3] = [sevenz_across, split_zip_across, numbered_zip_across];
    for build in builds {
        for point in ["after-extract", "after-journal"] {
            for after in ["0", "1", "2"] {
                let tmp = TempDir::new().unwrap();
                let (first, parts) = build(tmp.path());
                let out = tmp.path().join("out");
                let given = [&first, &parts[parts.len() - 1]];
                let crashed = run(
                    &given.map(PathBuf::as_path),
                    &out,
                    &[
                        ("HATCHZIP_BATCH_ENTRIES", "1"),
                        ("HATCHZIP_CRASH_AT", point),
                        ("HATCHZIP_CRASH_AFTER", after),
                    ],
                );
                assert!(
                    !crashed.status.success(),
                    "{point}#{after} should have crashed"
                );
                for p in side_files(&first) {
                    assert!(p.exists(), "{point}#{after}: {} is missing", p.display());
                }
                assert_ok(&run(&given.map(PathBuf::as_path), &out, &[]));
                assert_tree(&out, &files());
                assert_all_gone(&first, &parts);
            }
        }
    }
}

/// Killed after every commit of a `.zip.001` set, the last one too, which
/// leaves its first part empty: the resume still frees every part.
#[test]
fn a_numbered_zip_across_folders_resumes_after_its_last_commit() {
    let mut finished = false;
    for after in 0.. {
        let tmp = TempDir::new().unwrap();
        let (first, parts) = numbered_zip_across(tmp.path());
        let out = tmp.path().join("out");
        let given = [first.as_path(), parts[2].as_path()];
        let after = after.to_string();
        let crashed = run(
            &given,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-extract"),
                ("HATCHZIP_CRASH_AFTER", &after),
            ],
        );
        finished = crashed.status.success();
        if !finished {
            assert_ok(&run(&given, &out, &[]));
        }
        assert_tree(&out, &files());
        assert_all_gone(&first, &parts);
        if finished {
            break;
        }
    }
    assert!(finished);
}

/// A run stopped half way is resumed with the parts it recorded, so the
/// command needs no `--parts` the second time.
#[test]
fn a_resume_needs_only_the_first_part() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    let out = tmp.path().join("out");
    // Killed while extracting the second batch of each run, so the first
    // batch was committed and the archive cut behind it. Each run resumes
    // the one before, until a whole part has been passed; how many units
    // that takes is the 7z writer's business.
    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-extract"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];
    let mut freed = 0;
    for _ in 0..10 {
        let crashed = run(&[&first, &parts[2]], &out, &crash);
        assert!(!crashed.status.success());
        // Each part is freed where it is as soon as the extraction has
        // passed it: every part wholly past what the journal still needs
        // is gone.
        let journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&side_files(&first)[0]).unwrap()).unwrap();
        let committed = journal["committed_len"].as_u64().unwrap();
        let mut start = 0;
        freed = 0;
        for part in journal["parts"].as_array().unwrap() {
            let path = PathBuf::from(part[0].as_str().unwrap());
            if start >= committed {
                assert!(!path.exists(), "{} should be freed", path.display());
                freed += 1;
            }
            start += part[1].as_u64().unwrap();
        }
        if freed > 0 {
            break;
        }
    }
    assert!(freed > 0, "no part was freed in ten commits");
    assert_ok(&extract(&first, &out, &[]));
    assert_tree(&out, &files());
    assert_all_gone(&first, &parts);
}

/// Restore of a crashed run turns the entries left into a set again where
/// its parts are, and that set extracts. The entries extracted before the
/// crash stay where they were written.
#[test]
fn restore_rebuilds_a_set_across_folders() {
    let builds: [Build; 2] = [sevenz_across, split_zip_across];
    for build in builds {
        let tmp = TempDir::new().unwrap();
        let (first, parts) = build(tmp.path());
        let out = tmp.path().join("out");
        let given = [first.as_path(), parts[2].as_path()];
        let crashed = run(
            &given,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ],
        );
        assert!(!crashed.status.success());
        assert_ok(&hatchzip(&["restore", first.to_str().unwrap()], &[]));
        assert_no_side_files(&first);
        let again = tmp.path().join("again");
        assert_ok(&run(&given, &again, &[]));
        let mut from_restored = 0;
        for (name, data) in files() {
            let (before, after) = (out.join(&name), again.join(&name));
            assert!(
                before.exists() != after.exists(),
                "{name} should be in exactly one of the two outputs"
            );
            if after.exists() {
                from_restored += 1;
            }
            let got = fs::read(if after.exists() { after } else { before }).unwrap();
            assert!(got == data, "{name} differs");
        }
        assert!(from_restored > 0, "the restored set held nothing");
    }
}

/// Every part as it is now, wherever it is.
fn snapshot_of(parts: &[PathBuf]) -> Vec<(PathBuf, Vec<u8>)> {
    parts
        .iter()
        .filter(|p| p.exists())
        .map(|p| (p.clone(), fs::read(p).unwrap()))
        .collect()
}

fn assert_refused(run: &Output, says: &str) {
    let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    assert!(!run.status.success(), "should have failed");
    assert!(stderr.contains(says), "{stderr}");
    assert!(stderr.contains("Nothing was modified"), "{stderr}");
}

#[test]
fn a_missing_part_stops_the_run_before_anything_is_touched() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    // `.003` is nowhere the run looks, but `.004` after it is given.
    fs::rename(&parts[2], tmp.path().join("game.7z.003")).unwrap();
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    for args in [vec!["extract", "--yes"], vec!["check"]] {
        let mut argv = args;
        argv.extend(["--parts", "-o", out.to_str().unwrap()]);
        argv.extend([first.to_str().unwrap(), parts[3].to_str().unwrap()]);
        assert_refused(&hatchzip(&argv, &[]), "game.7z.003 is missing");
    }
    assert_unchanged(&before);
    assert_no_side_files(&first);
    assert!(!out.exists());
}

/// A part missing from the middle of a numbered set in one folder is named,
/// with exit 1, rather than reported as a set cut short (7z, tar) or one
/// with no index to salvage (ZIP, exit 4).
#[test]
fn a_part_missing_from_the_middle_is_named() {
    let tmp = TempDir::new().unwrap();
    type Make = fn(&Path) -> PathBuf;
    let sets: [(Make, usize, &str); 3] = [
        (
            |d| sevenz_of(d, "game.7z", &files(), true),
            9,
            "game.7z.005",
        ),
        (|d| zip_of(d, "game.zip", &files()), 5, "game.zip.003"),
        (|d| tar_of(d, "game.tar", &files()), 5, "game.tar.003"),
    ];
    for (i, (make, parts, gone)) in sets.into_iter().enumerate() {
        let dir = tmp.path().join(i.to_string());
        fs::create_dir_all(&dir).unwrap();
        let first = split_up(&make(&dir), parts);
        let before: Vec<_> = snapshot(&first)
            .into_iter()
            .filter(|(p, _)| !p.ends_with(gone))
            .collect();
        assert_eq!(before.len(), parts - 1);
        fs::remove_file(dir.join(gone)).unwrap();
        let out = dir.join("out");
        for args in [vec!["extract", "--yes"], vec!["check"]] {
            let mut argv = args;
            argv.extend(["-o", out.to_str().unwrap(), first.to_str().unwrap()]);
            let run = hatchzip(&argv, &[]);
            assert_refused(&run, &format!("{gone} is missing"));
            assert_eq!(run.status.code(), Some(1));
            assert!(!String::from_utf8_lossy(&run.stderr).contains("salvage"));
        }
        assert_unchanged(&before);
        assert_no_side_files(&first);
        assert!(!out.exists());
    }
}

/// A numbered set's names don't say how many parts it has, so a list that
/// stops short is found only when the archive does not read whole.
#[test]
fn a_list_that_stops_short_names_the_next_part() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    assert_refused(
        &run(&[&first, &parts[1]], &out, &[]),
        "game.7z.003 was not found",
    );
    assert_unchanged(&before);
    assert_no_side_files(&first);
    assert!(!out.exists());
}

/// With `--parts` the folder of every part given is searched, so a leftover
/// `.005` in one of them, past where the set ends, would be found too. It is
/// refused and left alone, like every part of the set.
#[test]
fn a_stray_file_past_the_end_in_a_folder_searched_is_refused() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    let stray = tmp.path().join("b/game.7z.005");
    fs::write(&stray, b"stale-data").unwrap();
    let mut all = parts.clone();
    all.push(stray.clone());
    let before = snapshot_of(&all);
    let out = tmp.path().join("out");
    for args in [vec!["extract", "--yes"], vec!["check"]] {
        let mut argv = args;
        argv.extend(["--parts", "-o", out.to_str().unwrap()]);
        argv.extend([first.to_str().unwrap(), parts[2].to_str().unwrap()]);
        let refused = hatchzip(&argv, &[]);
        assert_refused(&refused, "game.7z.005 is named as a part of");
        // The set is whole without it, so there is no advice to give the
        // part after it.
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(!stderr.contains("game.7z.006"), "{stderr}");
        assert!(!stderr.contains("was not found"), "{stderr}");
    }
    assert_unchanged(&before);
    assert_no_side_files(&first);
    assert!(!out.exists());

    fs::remove_file(&stray).unwrap();
    assert_ok(&run(&[&first, &parts[2]], &out, &[]));
    assert_tree(&out, &files());
    assert_all_gone(&first, &parts);
}

#[test]
fn a_split_zip_without_its_last_segment_is_refused() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = split_zip_across(tmp.path());
    let last = parts.last().unwrap();
    fs::rename(last, tmp.path().join("game.zip")).unwrap();
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    assert_refused(&run(&[&first, &parts[1]], &out, &[]), "game.zip is missing");
    assert_unchanged(&before);
    assert_no_side_files(&first);
    assert!(!out.exists());
}

#[test]
fn two_files_for_one_part_are_refused() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    fs::copy(&parts[2], tmp.path().join("a/game.7z.003")).unwrap();
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    assert_refused(
        &run(&[&first, &parts[2]], &out, &[]),
        "are both named as one volume",
    );
    assert_unchanged(&before);
    assert!(!out.exists());
}

#[test]
fn the_first_part_must_be_given() {
    let tmp = TempDir::new().unwrap();
    let (first, parts) = sevenz_across(tmp.path());
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    assert_refused(&run(&[&parts[1], &parts[2]], &out, &[]), "first part");
    assert_unchanged(&before);
    assert_no_side_files(&first);
}

#[test]
fn a_compressed_tar_across_folders_is_refused() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let first = split_up(&targz_of(&a, "game.tar.gz", &files()), 3);
    fs::rename(a.join("game.tar.gz.003"), b.join("game.tar.gz.003")).unwrap();
    let parts = [
        first.clone(),
        a.join("game.tar.gz.002"),
        b.join("game.tar.gz.003"),
    ];
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    assert_refused(&run(&[&first, &parts[2]], &out, &[]), "compressed tar");
    assert_unchanged(&before);
    assert_no_side_files(&first);
}

/// A plain tar has no checksum of its data, so a part of another archive of
/// the same name and size would be extracted, cut and deleted as its own:
/// its parts are refused from several folders too.
#[test]
fn a_plain_tar_across_folders_is_refused() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let first = split_up(&tar_of(&a, "game.tar", &files()), 3);
    fs::rename(a.join("game.tar.003"), b.join("game.tar.003")).unwrap();
    let parts = [
        first.clone(),
        a.join("game.tar.002"),
        b.join("game.tar.003"),
    ];
    let before = snapshot_of(&parts);
    let out = tmp.path().join("out");
    assert_refused(
        &run(&[&first, &parts[2]], &out, &[]),
        "is a tar archive, which has no checksums",
    );
    assert_unchanged(&before);
    assert_no_side_files(&first);
    assert!(!out.exists());
}
