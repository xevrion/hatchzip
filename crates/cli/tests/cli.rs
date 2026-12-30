//! The command line contract: exit codes scripts can rely on, quiet output,
//! listing, and the generated completions and man page.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;
use zip::write::{SimpleFileOptions, ZipWriter};

fn small_zip(dir: &Path) -> (PathBuf, Files) {
    let files = sample_files();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (name, data) in &files {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    let path = dir.join("game.zip");
    fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    (path, files)
}

fn orphaned_zip(dir: &Path) -> PathBuf {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));

    zip.start_file("only.txt", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"orphan fixture\n").unwrap();

    let archive = dir.join("orphan.zip");
    fs::write(&archive, zip.finish().unwrap().into_inner()).unwrap();

    let out = dir.join("out");

    let crashed = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );

    assert!(
        !crashed.status.success(),
        "expected a crash after the final journal commit"
    );

    let journal_path = side_files(&archive)[0].clone();
    assert!(journal_path.exists());

    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(journal_path).unwrap()).unwrap();

    assert_eq!(journal["done"], true);

    archive
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn not_enough_space_exits_with_3() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());
    let a = archive.to_str().unwrap();

    let check = hatchzip(&["check", a, "--keep-free", "900TB"], &[]);
    assert_eq!(check.status.code(), Some(3));
    let run = hatchzip(&["extract", a, "--keep-free", "900TB", "-y"], &[]);
    assert_eq!(run.status.code(), Some(3));
    assert!(archive.exists());
}

#[test]
fn fit_preview_names_the_mode_and_shortfall() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());
    let path = archive.to_str().unwrap();
    let run = hatchzip(&["check", path, "--keep-free", "0"], &[]);
    assert_ok(&run);
    let text = stdout(&run);
    for label in [
        "Does this fit?",
        "Fits in place",
        "freed on destination",
        "reserved",
    ] {
        assert!(text.contains(label), "{text}");
    }
    let run = hatchzip(&["check", path, "--keep-free", "900TB"], &[]);
    assert_eq!(run.status.code(), Some(3));
    assert!(stdout(&run).contains("Does not fit ("));
    fs::hard_link(&archive, tmp.path().join("other")).unwrap();
    let run = hatchzip(&["check", path, "--keep-free", "0"], &[]);
    assert_eq!(run.status.code(), Some(1));
    assert!(stdout(&run).contains("Fits with a copy"));
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("game/data")).unwrap();
    fs::write(out.join("game/data/big.pak"), b"existing").unwrap();
    let collision = hatchzip(
        &["extract", path, "--yes", "-o", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(collision.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&collision.stderr).contains("hard link"));
    assert_eq!(
        fs::read(out.join("game/data/big.pak")).unwrap(),
        b"existing"
    );
    let run = hatchzip(&["check", path, "--keep-free", "0", "--json"], &[]);
    assert_eq!(run.status.code(), Some(1));
    let doc: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    let plan = &doc["archives"][0]["space_plan"];
    let fit = &plan["fit"];
    assert_eq!(fit["verdict"], "fits_with_copy");
    assert_eq!(fit["freed_bytes"], 0);
    assert_eq!(fit["peak_bytes"], plan["archive_kept_needed_bytes"]);
    assert!(
        fit["in_place_refusal_reason"]
            .as_str()
            .unwrap()
            .contains("hard link")
    );
    assert!(plan["fits_in_place"].is_null());
}

#[test]
fn check_json_reports_space_plan() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];
    let plan = &result["space_plan"];

    assert_eq!(result["state"], "fresh");
    assert!(result["error"].is_null());

    assert!(plan["needed_bytes"].as_u64().is_some());
    assert!(plan["available_bytes"].as_u64().is_some());
    assert_eq!(plan["reserved_bytes"], 0);

    let fit = &plan["fit"];
    assert_eq!(fit["verdict"], "fits_in_place");
    assert_eq!(fit["shortfall_bytes"], 0);
    assert!(fit["available_after_bytes"].is_u64());
    assert_eq!(fit["peak_bytes"], plan["needed_bytes"]);
    assert_eq!(
        fit["output_bytes"],
        result["remaining_uncompressed_size_bytes"]
    );
    assert_eq!(fit["freed_bytes"], result["archive_size_bytes"]);
    assert!(plan["fits_in_place"].is_boolean());
    assert!(plan["fits_with_archive_kept"].is_boolean());
    assert!(plan["in_place_refusal_reason"].is_null());
}

#[test]
fn check_json_reports_insufficient_space_with_exit_code_3() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "900TB",
        ],
        &[],
    );

    assert_eq!(run.status.code(), Some(3));

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];
    let plan = &result["space_plan"];

    assert!(result["error"].is_null());
    assert_eq!(plan["reserved_bytes"], 900_000_000_000_000_u64);
    let fit = &plan["fit"];
    assert_eq!(fit["verdict"], "does_not_fit");
    assert_eq!(
        fit.get("available_after_bytes"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        fit["shortfall_bytes"],
        plan["needed_bytes"].as_u64().unwrap() + plan["reserved_bytes"].as_u64().unwrap()
            - plan["available_bytes"].as_u64().unwrap()
    );
    assert_eq!(plan["fits_in_place"], false);
    assert_eq!(plan["fits_with_archive_kept"], false);
}

#[test]
fn damage_exits_with_4() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = small_zip(tmp.path());
    let mut bytes = fs::read(&archive).unwrap();
    let needle = &files["game/data/big.pak"][5000..5032];
    let at = bytes.windows(32).position(|w| w == needle).unwrap();
    bytes[at] ^= 0xFF;
    fs::write(&archive, &bytes).unwrap();
    let a = archive.to_str().unwrap();

    assert_eq!(hatchzip(&["test", a], &[]).status.code(), Some(4));
    let run = hatchzip(&["x", a, "--keep-free", "0", "--verify-first", "-y"], &[]);
    assert_eq!(run.status.code(), Some(4));
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

#[test]
fn a_tar_cut_inside_a_header_exits_with_4() {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([("a.txt".to_string(), vec![b'a'; 100])]);
    // The folder's header, then 100 bytes into the file's.
    let bytes = tar_bytes_of(&files)[..512 + 100].to_vec();
    let archive = tmp.path().join("cut.tar");
    fs::write(&archive, &bytes).unwrap();
    let a = archive.to_str().unwrap();

    let test = hatchzip(&["test", a], &[]);
    let said = String::from_utf8_lossy(&test.stderr);
    assert_eq!(test.status.code(), Some(4), "{said}");
    assert!(said.contains("ends inside an entry's header"), "{said}");
    let run = hatchzip(&["x", a, "--keep-free", "0", "-y"], &[]);
    assert_eq!(
        run.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

#[test]
fn a_folder_is_refused_and_pointed_to_pack() {
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("src");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("a.txt"), b"keep me").unwrap();
    let f = folder.to_str().unwrap();

    for args in [
        &["list", f][..],
        &["check", f],
        &["test", f],
        &["extract", f, "--keep-free", "0", "-y"],
    ] {
        let run = hatchzip(args, &[]);
        let said = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(1), "{args:?}: {said}");
        assert!(said.contains(f), "{args:?}: {said}");
        assert!(
            said.contains("is a folder, not an archive"),
            "{args:?}: {said}"
        );
        assert!(said.contains("hatchzip pack"), "{args:?}: {said}");
        // Nothing was added, removed or changed, and no output folder made.
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["src"], "{args:?}");
        let inside: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(inside, ["a.txt"], "{args:?}");
        assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"keep me");
    }
}

#[test]
fn quiet_prints_nothing_on_success() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = small_zip(tmp.path());
    let out = tmp.path().join("out");
    let run = hatchzip(
        &[
            "-q",
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "-y",
        ],
        &[],
    );
    assert_ok(&run);
    assert_eq!(stdout(&run), "");
    assert_tree(&out, &files);
}

#[test]
fn refusing_to_run_unattended_without_yes_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());
    let before = fs::read(&archive).unwrap();
    let run = hatchzip(
        &["extract", archive.to_str().unwrap(), "--keep-free", "0"],
        &[],
    );
    assert_eq!(run.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run.stderr).contains("--yes"));
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(!side_files(&archive)[0].exists());
}

#[test]
fn list_shows_every_entry_without_touching_anything() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = small_zip(tmp.path());
    let before = fs::read(&archive).unwrap();
    let run = hatchzip(&["list", archive.to_str().unwrap()], &[]);
    assert_ok(&run);
    // Paths are listed with the platform's own separator.
    let text = stdout(&run).replace('\\', "/");
    for name in files.keys() {
        assert!(
            text.contains(name.as_str()),
            "{name} missing from the listing"
        );
    }
    assert!(text.contains(&format!("{EMPTY_DIR}/")));
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// A ZIP with one entry whose name holds a newline and a tab.
fn zip_with_a_newline_in_a_name(dir: &Path) -> PathBuf {
    let mut files = Files::new();
    files.insert("a\nfake.txt\tend".into(), b"x".to_vec());
    zip_of(dir, "nl.zip", &files)
}

/// A newline in an entry name is shown escaped, so the entry stays on one
/// line and can't pass for a second entry.
#[cfg(unix)]
#[test]
fn list_keeps_each_entry_on_one_line() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_with_a_newline_in_a_name(tmp.path());
    let run = hatchzip(&["list", archive.to_str().unwrap()], &[]);
    assert_ok(&run);
    let text = stdout(&run);
    assert!(text.contains("a\\nfake.txt\\tend"), "{text}");
    assert!(!text.lines().any(|l| l.starts_with("fake.txt")), "{text}");
}

/// Windows allows neither character in a name, so the archive is refused
/// before anything is listed, and left as it was.
#[cfg(windows)]
#[test]
fn list_refuses_a_name_windows_does_not_allow() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_with_a_newline_in_a_name(tmp.path());
    let before = fs::read(&archive).unwrap();
    let run = hatchzip(&["list", archive.to_str().unwrap()], &[]);
    assert!(!run.status.success(), "{}", stdout(&run));
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(err.contains("Windows does not allow"), "{err}");
    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[test]
fn list_json_reports_archive_metadata_and_entries() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());
    let before = fs::read(&archive).unwrap();

    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);
    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON: {e}\nstdout:\n{}",
            String::from_utf8_lossy(&run.stdout)
        )
    });

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];

    assert_eq!(
        result["archive_path"],
        archive.to_string_lossy().to_string()
    );
    assert_eq!(result["state"], "fresh");
    assert!(result["format"].as_str().is_some());
    assert!(result["archive_size_bytes"].as_u64().is_some());
    assert!(
        result["remaining_uncompressed_size_bytes"]
            .as_u64()
            .is_some()
    );
    assert!(result["error"].is_null());
    assert!(result.get("archive_name").is_none());

    let entries = result["entries"].as_array().unwrap();

    assert_eq!(result["entry_count"].as_u64(), Some(entries.len() as u64));

    assert!(entries.iter().any(|entry| entry["kind"] == "directory"));
    assert!(entries.iter().any(|entry| entry["kind"] == "file"));

    for entry in entries {
        for field in [
            "path",
            "kind",
            "size_bytes",
            "mode",
            "modified_at",
            "encrypted",
            "hard_link_target",
        ] {
            assert!(entry.get(field).is_some(), "missing field: {field}");
        }

        assert!(entry["path"].as_str().is_some());
        assert!(entry["size_bytes"].as_u64().is_some());
        assert!(entry["encrypted"].is_boolean());
    }

    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[test]
fn list_json_emits_one_document_for_multiple_archives() {
    let tmp = TempDir::new().unwrap();

    let first_dir = tmp.path().join("first");
    let second_dir = tmp.path().join("second");

    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&second_dir).unwrap();

    let (first, _) = small_zip(&first_dir);
    let (second, _) = small_zip(&second_dir);

    let run = hatchzip(
        &[
            "list",
            first.to_str().unwrap(),
            second.to_str().unwrap(),
            "--json",
        ],
        &[],
    );

    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();

    assert_eq!(archives.len(), 2);

    assert_eq!(
        archives[0]["archive_path"],
        first.to_string_lossy().to_string()
    );

    assert_eq!(
        archives[1]["archive_path"],
        second.to_string_lossy().to_string()
    );

    for archive in archives {
        assert!(archive["error"].is_null());
        assert!(archive["entries"].is_array());
    }
}

#[test]
fn list_json_keeps_results_when_one_archive_is_unreadable() {
    let tmp = TempDir::new().unwrap();

    let (valid, _) = small_zip(tmp.path());
    let missing = tmp.path().join("missing.zip");

    let run = hatchzip(
        &[
            "list",
            valid.to_str().unwrap(),
            missing.to_str().unwrap(),
            "--json",
        ],
        &[],
    );

    assert_eq!(run.status.code(), Some(1));

    assert!(!run.stderr.is_empty());

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();

    assert_eq!(archives.len(), 2);

    assert!(archives[0]["error"].is_null());
    assert!(archives[0]["entries"].is_array());

    assert!(archives[1]["error"].is_string());
    assert!(archives[1]["entries"].is_null());

    assert_eq!(
        archives[1]["archive_path"],
        missing.to_string_lossy().to_string()
    );
}

#[test]
fn check_json_reports_orphaned_archive() {
    let tmp = TempDir::new().unwrap();
    let archive = orphaned_zip(tmp.path());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let result = &document["archives"][0];

    assert_eq!(result["state"], "resuming");
    assert!(result["format"].as_str().is_some());
    assert!(result["archive_size_bytes"].is_null());
    assert_eq!(result["entry_count"], 0);
    assert_eq!(result["remaining_uncompressed_size_bytes"], 0);
    assert!(result["space_plan"].is_null());
    assert!(result["error"].is_null());
}

#[test]
fn list_json_reports_orphaned_archive_error() {
    let tmp = TempDir::new().unwrap();
    let archive = orphaned_zip(tmp.path());

    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);

    assert_eq!(run.status.code(), Some(1));
    assert!(!run.stderr.is_empty());

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let result = &document["archives"][0];

    assert_eq!(result["state"], "resuming");
    assert_eq!(result["remaining_uncompressed_size_bytes"], 0);

    let entries = result["entries"].as_array().unwrap();

    assert!(entries.is_empty());
    assert_eq!(
        entries.len() as u64,
        result["entry_count"].as_u64().unwrap()
    );

    let error = result["error"].as_str().unwrap();
    assert!(error.contains("no entries remain"), "{error}");
}

#[test]
fn list_json_reports_only_remaining_entries_when_resuming() {
    let tmp = TempDir::new().unwrap();
    let (archive, _) = small_zip(tmp.path());
    let out = tmp.path().join("out");

    let crashed = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );

    assert!(
        !crashed.status.success(),
        "expected the extraction to crash"
    );
    assert!(
        side_files(&archive)[0].exists(),
        "resume journal should exist"
    );

    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);
    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];
    let entries = result["entries"].as_array().unwrap();

    assert_eq!(result["state"], "resuming");
    assert!(result["archive_size_bytes"].is_null());
    assert!(
        result["remaining_uncompressed_size_bytes"]
            .as_u64()
            .is_some()
    );
    assert_eq!(result["entry_count"].as_u64(), Some(entries.len() as u64));
    assert!(result["error"].is_null());
}

/// Six files of incompressible data, so each format's cut lands between them.
fn six_files() -> Files {
    (1..=6u64)
        .map(|i| (format!("f{i}.bin"), noise(400_000, i)))
        .collect()
}

/// Kills an extraction of `archive` part way, then returns what `list` and
/// `check` print about what is left of it.
fn after_crash(archive: &Path, env: &[(&str, &str)]) -> (String, String) {
    let out = archive.parent().unwrap().join("out");
    let crashed = extract(archive, &out, env);
    assert!(
        !crashed.status.success(),
        "expected the extraction to crash"
    );
    let list = hatchzip(&["list", archive.to_str().unwrap()], &[]);
    assert_ok(&list);
    let check = hatchzip(
        &["check", archive.to_str().unwrap(), "--keep-free", "0"],
        &[],
    );
    assert_ok(&check);
    let text = |o: &std::process::Output| String::from_utf8_lossy(&o.stdout).into_owned();
    (text(&list), text(&check))
}

/// The header of `check` and the footer of `list` count the same remaining
/// entries and size, and `list` says the rest is in the output. Both offer
/// `restore` only when it really works, which `restore` itself then shows.
fn assert_partly_extracted(archive: &Path, list: &str, check: &str, restorable: bool) {
    for text in [list, check] {
        assert!(text.contains("Run `hatchzip extract` to finish"), "{text}");
        assert_eq!(
            text.contains("or `hatchzip restore` to stop."),
            restorable,
            "{text}"
        );
        assert_eq!(
            text.contains("It can no longer be restored"),
            !restorable,
            "{text}"
        );
    }
    let restore = hatchzip(&["restore", archive.to_str().unwrap()], &[]);
    assert_eq!(
        restore.status.success(),
        restorable,
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );

    let rows: Vec<&str> = list
        .lines()
        .skip(1)
        .take_while(|l| l.starts_with(' '))
        .collect();
    let footer = list.lines().nth(rows.len() + 1).unwrap();
    let remaining = format!("{} entries remaining, ", rows.len());
    assert!(footer.starts_with(&remaining), "footer: {footer}\n{list}");
    assert!(
        list.contains("partly extracted: the other entries are already in"),
        "{list}"
    );

    let resuming = check
        .lines()
        .find_map(|l| l.trim().strip_prefix("resuming: "))
        .unwrap();
    let left = resuming.split(" of ").next().unwrap();
    let header = check.lines().next().unwrap();
    assert!(
        header.ends_with(&format!(
            ", {left} uncompressed in {} entries remaining",
            rows.len()
        )),
        "header: {header}\n{check}"
    );
    assert!(
        footer.contains(&format!(", {left} uncompressed, ")),
        "footer: {footer}\n{check}"
    );
}

#[test]
fn list_and_check_say_a_zip_is_partly_extracted() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of_stored(tmp.path(), "p.zip", &six_files());
    let (list, check) = after_crash(
        &archive,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert_partly_extracted(&archive, &list, &check, true);
    // Three 400 KB files were extracted and cut off the end of the archive.
    assert!(
        list.contains("1.2 MB uncompressed, 1.6 MB zip archive (2.4 MB originally)"),
        "{list}"
    );
    assert!(
        check.contains("1.6 MB zip (2.4 MB originally), 1.2 MB uncompressed in "),
        "{check}"
    );
}

#[test]
fn list_and_check_say_a_tar_gz_is_partly_extracted() {
    let tmp = TempDir::new().unwrap();
    let archive = targz_of(tmp.path(), "p.tar.gz", &six_files());
    let (list, check) = after_crash(
        &archive,
        &[
            ("HATCHZIP_STREAM_STEP", "524288"),
            ("HATCHZIP_CRASH_AT", "stream-after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    // Part of the compressed stream is released, so it can only be finished.
    assert_partly_extracted(&archive, &list, &check, false);
}

/// The engine works on `\\?\` paths on Windows; what is printed names the
/// archive and the output folder the way people write them.
#[cfg(windows)]
#[test]
fn paths_are_printed_without_the_verbatim_prefix() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of_stored(tmp.path(), "p.zip", &six_files());
    let (list, check) = after_crash(
        &archive,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    let resumed = extract(&archive, &archive.parent().unwrap().join("out"), &[]);
    assert_ok(&resumed);
    let resumed = format!(
        "{}{}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(list.contains("partly extracted"), "{list}");
    for text in [&list, &check, &resumed] {
        assert!(!text.contains(r"\\?\"), "{text}");
    }
}

#[test]
fn check_json_reports_resumed_in_place_plan() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = small_zip(tmp.path());
    let out = tmp.path().join("out");

    let crashed = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );

    assert!(!crashed.status.success());
    assert!(side_files(&archive)[0].exists());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert!(
        matches!(run.status.code(), Some(0) | Some(3)),
        "unexpected exit code: {:?}\nstderr: {}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    let result = &document["archives"][0];
    let plan = &result["space_plan"];

    assert_eq!(result["state"], "resuming");
    assert!(result["archive_size_bytes"].is_null());
    assert!(result["error"].is_null());
    let total: u64 = files.values().map(|file| file.len() as u64).sum();
    assert_eq!(plan["fit"]["output_bytes"], total);

    assert!(plan["fits_in_place"].is_boolean());
    assert!(plan["fits_with_archive_kept"].is_null());
    assert!(plan["in_place_refusal_reason"].is_null());
}

#[test]
fn check_json_reports_resumed_keep_archive_plan() {
    let tmp = TempDir::new().unwrap();
    let (archive, files) = small_zip(tmp.path());
    let out = tmp.path().join("out");

    let crashed = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--keep-archive",
            "--yes",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );

    assert!(!crashed.status.success());
    assert!(side_files(&archive)[0].exists());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert!(
        matches!(run.status.code(), Some(0) | Some(3)),
        "unexpected exit code: {:?}\nstderr: {}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    let result = &document["archives"][0];
    let plan = &result["space_plan"];

    assert_eq!(result["state"], "resuming");
    assert!(result["archive_size_bytes"].is_null());
    assert!(result["error"].is_null());
    let total: u64 = files.values().map(|file| file.len() as u64).sum();
    assert_eq!(plan["fit"]["output_bytes"], total);

    assert_eq!(plan["fit"]["freed_bytes"], 0);
    assert!(plan["fits_in_place"].is_null());
    assert!(plan["fits_with_archive_kept"].is_boolean());
    assert!(plan["in_place_refusal_reason"].is_null());
}

#[test]
fn check_json_emits_one_document_for_multiple_archives() {
    let tmp = TempDir::new().unwrap();

    let first_dir = tmp.path().join("first");
    let second_dir = tmp.path().join("second");

    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&second_dir).unwrap();

    let (first, _) = small_zip(&first_dir);
    let (second, _) = small_zip(&second_dir);

    let run = hatchzip(
        &[
            "check",
            first.to_str().unwrap(),
            second.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 2);

    assert_eq!(
        archives[0]["archive_path"],
        first.to_string_lossy().to_string()
    );
    assert_eq!(
        archives[1]["archive_path"],
        second.to_string_lossy().to_string()
    );

    for archive in archives {
        assert!(archive["error"].is_null());
        assert!(archive["space_plan"].is_object());
    }
}

#[test]
fn check_json_keeps_results_when_one_archive_is_unreadable() {
    let tmp = TempDir::new().unwrap();

    let (valid, _) = small_zip(tmp.path());
    let missing = tmp.path().join("missing.zip");

    let run = hatchzip(
        &[
            "check",
            valid.to_str().unwrap(),
            missing.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert_eq!(run.status.code(), Some(1));
    assert!(!run.stderr.is_empty());

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 2);

    assert!(archives[0]["error"].is_null());
    assert!(archives[0]["space_plan"].is_object());

    assert!(archives[1]["error"].is_string());
    assert!(archives[1]["space_plan"].is_null());

    assert_eq!(
        archives[1]["archive_path"],
        missing.to_string_lossy().to_string()
    );
}

/// A 7z archive made by the real 7-Zip (`crates/core/src/archive/fixtures/7z`),
/// copied so the file in the repository is never the one opened.
fn sevenz_fixture(dir: &Path, name: &str) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/src/archive/fixtures/7z")
        .join(name);
    let archive = dir.join(name);
    fs::copy(from, &archive).unwrap();
    archive
}

/// The fixtures are far below the size from which a block counts as large,
/// so the tests lower it the way the streaming tests do.
const SMALL_BLOCKS: (&str, &str) = ("HATCHZIP_STREAM_STEP", "4096");

fn check_json(archive: &Path, args: &[&str], env: &[(&str, &str)]) -> serde_json::Value {
    let mut all = vec![
        "check",
        archive.to_str().unwrap(),
        "--json",
        "--keep-free",
        "0",
    ];
    all.extend_from_slice(args);
    let run = hatchzip(&all, env);
    assert_ok(&run);
    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    document["archives"][0].clone()
}

#[test]
fn check_json_reports_restart_points_of_large_7z_blocks() {
    let tmp = TempDir::new().unwrap();
    let block = |points: serde_json::Value, spacing: serde_json::Value, why: serde_json::Value| {
        // Only a BCJ2 block's spacing is an estimate, and none is given
        // without a spacing.
        let estimated = match spacing {
            serde_json::Value::Null => serde_json::Value::Null,
            _ => false.into(),
        };
        serde_json::json!({
            "restart_points": points,
            "max_restart_spacing_bytes": spacing,
            "max_restart_spacing_estimated": estimated,
            "no_restart_points_reason": why,
        })
    };
    let null = serde_json::Value::Null;
    for (name, method, expected) in [
        (
            "resets.7z",
            "LZMA2",
            block(2.into(), 1_048_576.into(), null.clone()),
        ),
        (
            "dense.7z",
            "LZMA2",
            block(4.into(), 131_072.into(), null.clone()),
        ),
        (
            "one-piece.7z",
            "LZMA2",
            block(0.into(), null.clone(), "no_dictionary_resets".into()),
        ),
        (
            "lzma.7z",
            "LZMA",
            block(null.clone(), null.clone(), "lzma".into()),
        ),
        // A filter in front of LZMA2 is searched like LZMA2 alone; this
        // one was written on one thread, in one piece.
        (
            "filter.7z",
            "BCJ_X86 LZMA2",
            block(0.into(), null.clone(), "no_dictionary_resets".into()),
        ),
        // 7-Zip's BCJ2 chain is searched in its MAIN stream.
        (
            "bcj2.7z",
            "BCJ2 LZMA2 LZMA LZMA",
            block(0.into(), null.clone(), "no_dictionary_resets".into()),
        ),
        (
            "ppmd.7z",
            "PPMD",
            block(null.clone(), null.clone(), "other_method".into()),
        ),
        (
            "encrypted.7z",
            "LZMA2 AES256_SHA256",
            block(null.clone(), null.clone(), "encrypted".into()),
        ),
    ] {
        let archive = sevenz_fixture(tmp.path(), name);
        let before = snapshot(&archive);
        let result = check_json(&archive, &["--password", "fixture"], &[SMALL_BLOCKS]);

        // The fields that were there before are untouched.
        assert_eq!(result["state"], "fresh", "{name}");
        assert_eq!(result["format"], "7z");
        assert!(result["error"].is_null());
        assert!(result["space_plan"]["fits_in_place"].is_boolean());

        let blocks = result["solid_blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 1, "{name}");
        let mut found = blocks[0].clone();
        let fields = found.as_object_mut().unwrap();
        assert_eq!(fields.remove("method").unwrap(), method, "{name}");
        let packed = fields
            .remove("packed_size_bytes")
            .unwrap()
            .as_u64()
            .unwrap();
        let unpacked = fields.remove("uncompressed_size_bytes").unwrap();
        assert!(packed > 0 && packed < before[0].1.len() as u64, "{name}");
        assert!(unpacked.as_u64().unwrap() > packed, "{name}");
        // A block that was searched was searched to its end: these are far
        // too small for the time limit.
        let searched = !expected["restart_points"].is_null();
        let complete = fields.remove("restart_points_complete").unwrap();
        let covered = fields.remove("searched_uncompressed_size_bytes").unwrap();
        if searched {
            assert_eq!(complete, true, "{name}");
            assert_eq!(covered, unpacked, "{name}");
        } else {
            assert!(complete.is_null() && covered.is_null(), "{name}");
        }
        assert_eq!(found, expected, "{name}");

        // Checking reads: the archive is as it was, with nothing beside it.
        assert_unchanged(&before);
        assert_no_side_files(&archive);
    }
}

/// A block is only looked at from the size at which freeing space inside
/// it could matter, and only a 7z archive has such blocks.
#[test]
fn check_json_lists_no_blocks_for_small_or_other_archives() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_fixture(tmp.path(), "resets.7z");
    assert_eq!(
        check_json(&archive, &[], &[])["solid_blocks"],
        serde_json::json!([])
    );

    let (zip, _) = small_zip(tmp.path());
    let result = check_json(&zip, &[], &[SMALL_BLOCKS]);
    assert_eq!(result["solid_blocks"], serde_json::json!([]));

    let missing = tmp.path().join("missing.7z");
    let run = hatchzip(&["check", missing.to_str().unwrap(), "--json"], &[]);
    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert!(document["archives"][0]["solid_blocks"].is_null());
}

/// A half-extracted archive still has its blocks where they were, and the
/// saved index to find them by.
#[test]
fn check_json_reports_restart_points_when_resuming() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_fixture(tmp.path(), "resets.7z");
    let out = tmp.path().join("out");
    // The folders are the batch done before the block; stop once they are
    // journaled.
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    assert!(side_files(&archive)[0].exists());

    let result = check_json(&archive, &[], &[SMALL_BLOCKS]);
    assert_eq!(result["state"], "resuming");
    assert_eq!(result["solid_blocks"][0]["restart_points"], 2);
    assert_eq!(
        result["solid_blocks"][0]["max_restart_spacing_bytes"],
        1_048_576
    );
}

/// Several large blocks come in the order they have in the archive, and the
/// text sums them up in one line.
#[test]
fn check_sums_up_several_large_blocks() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), true);
    // Even the two blocks of a few short text files count as large here.
    let tiny = ("HATCHZIP_STREAM_STEP", "64");

    let result = check_json(&archive, &[], &[tiny]);
    let blocks = result["solid_blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    // The block with the 3 MB file was written before the other two.
    assert!(blocks[0]["packed_size_bytes"].as_u64().unwrap() > 3_000_000);
    assert!(blocks[1]["packed_size_bytes"].as_u64().unwrap() < 10_000);
    let with_points = blocks
        .iter()
        .filter(|b| b["restart_points"].as_u64().is_some_and(|n| n > 0))
        .count();

    let run = hatchzip(
        &["check", archive.to_str().unwrap(), "--keep-free", "0"],
        &[tiny],
    );
    assert_ok(&run);
    let said = stdout(&run);
    let expected = format!("restart points were found in {with_points} of 3 large solid blocks");
    assert!(said.contains(&expected), "{said}");
    assert!(
        said.contains("released only after it is fully extracted"),
        "{said}"
    );
}

/// The one line `check` adds says what the block is like, and that only a
/// block with restart points can free space before it is fully extracted.
#[test]
fn check_notes_restart_points_without_promising_anything() {
    let tmp = TempDir::new().unwrap();
    let check = |name: &str, args: &[&str], env: &[(&str, &str)]| {
        let archive = sevenz_fixture(tmp.path(), name);
        let mut all = vec!["check", archive.to_str().unwrap(), "--keep-free", "0"];
        all.extend_from_slice(args);
        let run = hatchzip(&all, env);
        assert_ok(&run);
        stdout(&run)
    };
    let whole = "released only after it is fully extracted";

    let with = check("resets.7z", &[], &[SMALL_BLOCKS]);
    assert!(
        with.contains("has 2 restart points, at most 1.0 MB of output apart"),
        "{with}"
    );
    assert!(with.contains(whole), "{with}");

    let without = check("one-piece.7z", &[], &[SMALL_BLOCKS]);
    assert!(without.contains("has no restart points"), "{without}");
    assert!(without.contains(whole), "{without}");

    let unsearched = check("ppmd.7z", &[], &[SMALL_BLOCKS]);
    assert!(
        unsearched.contains("was not searched for restart points"),
        "{unsearched}"
    );

    // Nothing is said about a small block, a kept archive, or under --quiet.
    for (args, env) in [
        (&[][..], &[][..]),
        (&["--keep-archive"][..], &[SMALL_BLOCKS][..]),
        (&["--quiet"][..], &[SMALL_BLOCKS][..]),
    ] {
        let said = check("resets.7z", args, env);
        assert!(!said.contains("restart"), "{args:?}: {said}");
    }
}

/// Ends the search for restart points after this many reads of 256 KiB, as
/// the time limit does on a block too large or too slow to read in time.
fn reads(allowed: &str) -> [(&str, &str); 2] {
    [SMALL_BLOCKS, ("HATCHZIP_RESTART_READS", allowed)]
}

/// A search that stops part way reports the part as a part, in the JSON and
/// in the text: a count that is a lower bound, how far it got, no spacing,
/// and never "no restart points" for a block it did not finish.
#[test]
fn check_reports_a_search_that_stopped_early_as_partial() {
    let tmp = TempDir::new().unwrap();
    let text = |archive: &Path, env: &[(&str, &str)]| {
        let run = hatchzip(
            &["check", archive.to_str().unwrap(), "--keep-free", "0"],
            env,
        );
        assert_ok(&run);
        stdout(&run)
    };
    let whole = "released only after it is fully extracted";

    // resets.7z: 275,717 packed bytes, restart points at 1 MiB and 2 MiB of
    // 2,240,025 bytes of output. One read ends 13,573 bytes short of it.
    let archive = sevenz_fixture(tmp.path(), "resets.7z");
    let before = snapshot(&archive);
    let complete = check_json(&archive, &[], &reads("2"));
    let complete = &complete["solid_blocks"][0];
    assert_eq!(complete["restart_points"], 2);
    assert_eq!(complete["restart_points_complete"], true);
    assert_eq!(complete["max_restart_spacing_bytes"], 1_048_576);

    let result = check_json(&archive, &[], &reads("1"));
    assert!(result["error"].is_null());
    // Only the listing's search limit differs between the two checks.
    let plan = &check_json(&archive, &[], &[SMALL_BLOCKS])["space_plan"];
    for same in ["needed_bytes", "fits_in_place", "fits_with_archive_kept"] {
        assert_eq!(result["space_plan"][same], plan[same], "{same}");
    }
    let part = &result["solid_blocks"][0];
    assert_eq!(part["restart_points_complete"], false);
    let found = part["restart_points"].as_u64().unwrap();
    let covered = part["searched_uncompressed_size_bytes"].as_u64().unwrap();
    assert!((1..=2).contains(&found), "{part}");
    assert!(covered > found << 20 && covered < 2_240_025, "{part}");
    assert!(part["max_restart_spacing_bytes"].is_null(), "{part}");
    assert!(part["no_restart_points_reason"].is_null(), "{part}");
    for same in ["packed_size_bytes", "uncompressed_size_bytes", "method"] {
        assert_eq!(part[same], complete[same]);
    }

    let said = text(&archive, &reads("1"));
    let expected = format!(
        "has at least {found} restart point{}: the search stopped at its time limit, {} of \
         output into the block",
        if found == 1 { "" } else { "s" },
        hatchzip_core::human(covered)
    );
    assert!(said.contains(&expected), "{said}");
    assert!(said.contains(whole), "{said}");
    assert!(!said.contains("apart"), "{said}");

    // Stopped before anything was read.
    let none = check_json(&archive, &[], &reads("0"));
    let none = &none["solid_blocks"][0];
    assert_eq!(none["restart_points"], 0);
    assert_eq!(none["restart_points_complete"], false);
    assert_eq!(none["searched_uncompressed_size_bytes"], 0);
    assert!(none["max_restart_spacing_bytes"].is_null());
    assert_eq!(none["no_restart_points_reason"], "time_limit");
    let said = text(&archive, &reads("0"));
    assert!(
        said.contains("was not searched for restart points: the search had reached its time limit"),
        "{said}"
    );
    assert!(!said.contains("has no restart points"), "{said}");
    assert_unchanged(&before);
    assert_no_side_files(&archive);

    // one-piece.7z has no restart point anywhere, which a search that is
    // cut short cannot know: it says how far it looked.
    let archive = sevenz_fixture(tmp.path(), "one-piece.7z");
    assert_eq!(
        check_json(&archive, &[], &[SMALL_BLOCKS])["solid_blocks"][0]["no_restart_points_reason"],
        "no_dictionary_resets"
    );
    let cut = check_json(&archive, &[], &reads("0"));
    assert_eq!(
        cut["solid_blocks"][0]["no_restart_points_reason"],
        "time_limit"
    );
    assert_eq!(cut["solid_blocks"][0]["restart_points_complete"], false);

    // A block that is not searched says why, whatever the time left.
    let archive = sevenz_fixture(tmp.path(), "lzma.7z");
    let lzma = check_json(&archive, &[], &reads("0"));
    assert_eq!(lzma["solid_blocks"][0]["no_restart_points_reason"], "lzma");
    assert!(lzma["solid_blocks"][0]["restart_points_complete"].is_null());
}

/// With the clock that ships and no knob: a block this small is searched
/// whole in far less than the second allowed, but a test must hold on a
/// machine that stalls, so it takes either answer and checks that the
/// answer is true to itself.
#[test]
fn check_with_the_time_limit_gives_a_whole_answer_or_says_it_is_not() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_fixture(tmp.path(), "resets.7z");
    // An empty value is no number, which leaves the knob off.
    let result = check_json(&archive, &[], &reads(""));
    let block = &result["solid_blocks"][0];
    if block["restart_points_complete"] == true {
        assert_eq!(block["restart_points"], 2, "{block}");
        assert_eq!(block["max_restart_spacing_bytes"], 1_048_576, "{block}");
        assert_eq!(block["searched_uncompressed_size_bytes"], 2_240_025);
    } else {
        assert_eq!(block["restart_points_complete"], false, "{block}");
        assert!(block["restart_points"].as_u64().unwrap() <= 2, "{block}");
        assert!(block["max_restart_spacing_bytes"].is_null(), "{block}");
        let covered = &block["searched_uncompressed_size_bytes"];
        assert!(covered.as_u64().unwrap() < 2_240_025, "{block}");
    }
}

/// Several blocks with the search cut short: the text counts the blocks it
/// did not finish and claims no spacing for the archive.
#[test]
fn check_sums_up_blocks_searched_in_part() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_of(tmp.path(), "game.7z", &sample_files(), true);
    let env = [
        ("HATCHZIP_STREAM_STEP", "64"),
        ("HATCHZIP_RESTART_READS", "1"),
    ];

    // The 3 MB block comes before the other two and takes more than a read.
    let result = check_json(&archive, &[], &env);
    let blocks = result["solid_blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    for block in blocks {
        assert_eq!(block["restart_points_complete"], false, "{block}");
        assert!(block["max_restart_spacing_bytes"].is_null(), "{block}");
    }
    assert!(
        blocks[0]["searched_uncompressed_size_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(blocks[1]["searched_uncompressed_size_bytes"], 0);
    assert_eq!(blocks[2]["no_restart_points_reason"], "time_limit");
    let with_points = blocks
        .iter()
        .filter(|b| b["restart_points"].as_u64().is_some_and(|n| n > 0))
        .count();

    let run = hatchzip(
        &["check", archive.to_str().unwrap(), "--keep-free", "0"],
        &env,
    );
    assert_ok(&run);
    let said = stdout(&run);
    let expected = format!(
        "restart points were found in {with_points} of 3 large solid blocks; the search stopped \
         at its time limit before the end of 3 blocks."
    );
    assert!(said.contains(&expected), "{said}");
    assert!(!said.contains("apart"), "{said}");
}

/// A kept archive is never released, so its blocks are not searched: the
/// text has no note and the JSON has no list, the same in both.
#[test]
fn check_does_not_search_a_kept_archive() {
    let tmp = TempDir::new().unwrap();
    let archive = sevenz_fixture(tmp.path(), "resets.7z");
    let kept = check_json(&archive, &["--keep-archive"], &[SMALL_BLOCKS]);
    assert!(kept["solid_blocks"].is_null(), "{kept}");
    assert!(kept["error"].is_null());
    assert!(kept["space_plan"]["fits_with_archive_kept"].is_boolean());
    assert!(check_json(&archive, &[], &[SMALL_BLOCKS])["solid_blocks"].is_array());

    // An extraction prints the same plan and has nothing to say of them
    // either, kept or not.
    for keep in [&["--keep-archive"][..], &[][..]] {
        let dir = TempDir::new().unwrap();
        let archive = sevenz_fixture(dir.path(), "resets.7z");
        let mut args = vec![
            "extract",
            archive.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ];
        args.extend_from_slice(keep);
        let run = hatchzip(&args, &[SMALL_BLOCKS]);
        assert_ok(&run);
        let said = stdout(&run) + &String::from_utf8_lossy(&run.stderr);
        assert!(said.contains("required"), "{said}");
        assert!(!said.contains("restart"), "{keep:?}: {said}");
    }
}

#[test]
fn completions_exist_for_every_shell() {
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let run = hatchzip(&["completions", shell], &[]);
        assert_ok(&run);
        let script = stdout(&run);
        assert!(
            script.contains("extract") && script.contains("keep-free"),
            "{shell} script looks wrong"
        );
    }
}

#[test]
fn man_page_renders() {
    let run = hatchzip(&["man"], &[]);
    assert_ok(&run);
    let page = stdout(&run);
    assert!(page.starts_with(".ie") || page.contains(".TH"), "not roff");
    assert!(page.contains("hatchzip") && page.contains("Exit status"));
}

#[test]
fn help_and_version_work() {
    assert_ok(&hatchzip(&["--version"], &[]));
    let help = hatchzip(&["--help"], &[]);
    assert_ok(&help);
    assert!(stdout(&help).contains("Examples:"));
    assert_eq!(hatchzip(&["extract"], &[]).status.code(), Some(2));
}
