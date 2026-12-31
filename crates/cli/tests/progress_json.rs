//! `extract --progress-json` sends exactly the events and fields that
//! docs/embedding.md documents, in the order it gives. The field lists are
//! read from that page, so a field added to the stream and not the page, or
//! the other way round, fails here. Launchers parse this stream, so it must
//! not change under them.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Output;

use common::*;
use serde_json::Value;
use tempfile::TempDir;

type Keys = BTreeSet<String>;

fn page() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/embedding.md");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The first-column `field` names of the first table after `marker`. A cell
/// may name several fields, as `` `a`, `b` ``.
fn table_after(text: &str, marker: &str) -> Keys {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("docs/embedding.md has no {marker:?}"));
    let rows: Vec<&str> = text[start..]
        .lines()
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .collect();
    assert!(rows.len() > 2, "no table after {marker:?}");
    rows[2..]
        .iter()
        .map(|row| {
            let cell = row.split('|').nth(1).unwrap().trim();
            cell.strip_prefix('`')
                .and_then(|c| c.strip_suffix('`'))
                .unwrap_or_else(|| panic!("first cell is not a `field`: {row}"))
                .to_string()
        })
        .collect()
}

/// Every event type the page documents, with its fields, `schema` and
/// `event` included.
fn documented() -> BTreeMap<String, Keys> {
    let text = page();
    let common = table_after(&text, "Every object has:");
    assert_eq!(
        common,
        ["event", "schema"].iter().map(|s| s.to_string()).collect()
    );
    text.lines()
        .filter_map(|l| l.strip_prefix("#### `")?.strip_suffix('`'))
        .map(|name| {
            let mut keys = table_after(&text, &format!("#### `{name}`"));
            keys.extend(common.iter().cloned());
            (name.to_string(), keys)
        })
        .collect()
}

/// Every line of standard output, each of which must be one JSON object of
/// schema 1 with exactly the fields documented for its event.
fn events(out: &Output) -> Vec<Value> {
    let doc = documented();
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.ends_with('\n'),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
        .lines()
        .map(|line| {
            let v: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("not JSON ({e}): {line}\nstderr:\n{stderr}"));
            assert_eq!(v["schema"], 1, "{line}");
            let name = v["event"].as_str().unwrap_or_else(|| panic!("{line}"));
            let want = doc
                .get(name)
                .unwrap_or_else(|| panic!("event {name:?} is not documented: {line}"));
            let got: Keys = v.as_object().unwrap().keys().cloned().collect();
            assert_eq!(&got, want, "fields of {name}: {line}");
            v
        })
        .collect()
}

/// The event names in order, with each run of `extracting` as one.
fn sequence(events: &[Value]) -> Vec<&str> {
    let mut names: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    names.dedup_by(|a, b| *a == "extracting" && *b == "extracting");
    names
}

fn small_files() -> Files {
    let mut files = Files::new();
    files.insert("game/readme.txt".into(), b"hello\n".to_vec());
    files.insert("game/data/blob.bin".into(), noise(20_000, 7));
    files.insert("game/empty.txt".into(), Vec::new());
    files
}

fn total(files: &Files) -> u64 {
    files.values().map(|f| f.len() as u64).sum()
}

#[test]
fn documents_every_event() {
    let doc = documented();
    let names: Vec<&str> = doc.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "checking",
            "done",
            "error",
            "exit",
            "extracting",
            "planned",
            "waiting_for_space",
            "warning"
        ]
    );
}

#[test]
fn refused_in_place_previews_a_copy_without_starting_it() {
    let tmp = TempDir::new().unwrap();
    let zip = zip_of(tmp.path(), "game.zip", &small_files());
    let before = fs::read(&zip).unwrap();
    fs::hard_link(&zip, tmp.path().join("alias")).unwrap();
    let run = hatchzip(
        &[
            "extract",
            zip.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--progress-json",
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(1));
    let events = events(&run);
    assert_eq!(sequence(&events), ["planned", "error", "exit"]);
    let fit = &events[0]["fit"];
    assert_eq!(fit["freed_bytes"], 0);
    assert_eq!(fit["verdict"], "fits_with_copy");
    assert!(
        fit["in_place_refusal_reason"]
            .as_str()
            .unwrap()
            .contains("hard link")
    );
    assert_eq!(fs::read(zip).unwrap(), before);
    assert!(!tmp.path().join("game").exists());
}

#[test]
fn in_place_extraction() {
    let tmp = TempDir::new().unwrap();
    let files = small_files();
    let zip = zip_of(tmp.path(), "game.zip", &files);
    let size = fs::metadata(&zip).unwrap().len();
    let out_dir = tmp.path().join("out");
    let run = hatchzip(
        &[
            "extract",
            zip.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--progress-json",
        ],
        &[],
    );
    assert_ok(&run);
    let events = events(&run);
    assert_eq!(
        sequence(&events),
        ["planned", "extracting", "done", "exit"],
        "{events:#?}"
    );

    let planned = &events[0];
    assert_eq!(planned["archive"], zip.to_str().unwrap());
    assert_eq!(planned["state"], "fresh");
    assert_eq!(planned["format"], "zip");
    assert_eq!(planned["fit"]["output_bytes"], total(&files));
    assert!(planned["fit"]["available_after_bytes"].is_u64());
    assert_eq!(planned["fit"]["freed_bytes"], size);
    assert_eq!(planned["fit"]["verdict"], "fits_in_place");
    assert_eq!(planned["total_bytes"], total(&files));
    assert_eq!(planned["remaining_bytes"], total(&files));
    assert_eq!(planned["reserved_bytes"], 0);
    assert_eq!(planned["archive_kept"], false);
    assert_eq!(planned["fits"], true);
    assert_eq!(planned["needed_bytes"], planned["in_place_needed_bytes"]);
    assert!(planned["archive_kept_needed_bytes"].as_u64().unwrap() >= total(&files));

    let extracting: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "extracting")
        .collect();
    assert!(extracting.len() >= 2, "{extracting:#?}");
    let first = extracting[0];
    assert_eq!(first["activity"], "preparing");
    assert_eq!(first["bytes_done"], 0);
    assert_eq!(first["archive_bytes_left"], size);
    assert_eq!(first["archive_bytes_freed"], 0);
    let mut done = 0;
    for e in &extracting {
        assert_eq!(e["total_bytes"], total(&files));
        let now = e["bytes_done"].as_u64().unwrap();
        assert!(now >= done, "bytes_done went back: {extracting:#?}");
        done = now;
        let left = e["archive_bytes_left"].as_u64().unwrap();
        assert_eq!(e["archive_bytes_freed"].as_u64().unwrap() + left, size);
    }
    let last = extracting.last().unwrap();
    assert!(last["activity"].is_null());
    assert_eq!(last["bytes_done"], total(&files));
    assert_eq!(last["archive_bytes_left"], 0);
    assert_eq!(last["archive_bytes_freed"], size);

    let done = &events[events.len() - 2];
    assert_eq!(done["archive"], zip.to_str().unwrap());
    assert_eq!(done["output"], out_dir.to_str().unwrap());
    assert_eq!(done["archive_kept"], false);
    assert_eq!(done["damaged_entries"], 0);

    let exit = events.last().unwrap();
    assert_eq!(exit["exit_code"], 0);
    assert_eq!(exit["kind"], "success");

    assert!(!zip.exists());
    for (name, data) in &files {
        assert_eq!(&fs::read(out_dir.join(name)).unwrap(), data, "{name}");
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_slow_write_reports_activity_between_commits() {
    let tmp = TempDir::new().unwrap();
    let mut files = Files::new();
    files.insert("data.bin".into(), noise(1024 * 1024, 7));
    let zip = zip_of(tmp.path(), "slow.zip", &files);
    let out = tmp.path().join("out");
    let run = hatchzip(
        &[
            "extract",
            zip.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--progress-json",
        ],
        &[("HATCHZIP_SLOW_DISK", "1000")],
    );
    assert_ok(&run);
    let samples = events(&run);
    assert!(
        samples.iter().any(|e| e["event"] == "extracting"
            && e["activity"] == "decoding_and_writing"
            && e["archive_bytes_freed"] == 0),
        "{samples:#?}"
    );
    assert_eq!(fs::read(out.join("data.bin")).unwrap(), files["data.bin"]);
}

#[test]
fn kept_archive_frees_nothing() {
    let tmp = TempDir::new().unwrap();
    let files = small_files();
    let zip = zip_of(tmp.path(), "game.zip", &files);
    let before = fs::read(&zip).unwrap();
    let run = hatchzip(
        &[
            "extract",
            zip.to_str().unwrap(),
            "--keep-archive",
            "--keep-free",
            "0",
            "--yes",
            "--progress-json",
        ],
        &[],
    );
    assert_ok(&run);
    let events = events(&run);
    assert_eq!(events[0]["archive_kept"], true);
    for e in events.iter().filter(|e| e["event"] == "extracting") {
        assert_eq!(e["archive_bytes_freed"], 0, "{e}");
        assert_eq!(e["archive_bytes_left"], before.len() as u64, "{e}");
    }
    let done = &events[events.len() - 2];
    assert_eq!(done["event"], "done");
    assert_eq!(done["archive_kept"], true);
    assert_eq!(fs::read(&zip).unwrap(), before);
}

#[test]
fn a_refused_archive_without_room_for_a_copy_reports_no_space() {
    let tmp = TempDir::new().unwrap();
    let zip = zip_of(tmp.path(), "game.zip", &small_files());
    fs::hard_link(&zip, tmp.path().join("alias")).unwrap();
    let run = hatchzip(
        &[
            "extract",
            zip.to_str().unwrap(),
            "--keep-free",
            "900TB",
            "--yes",
            "--progress-json",
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(3));
    let events = events(&run);
    assert_eq!(sequence(&events), ["planned", "error", "exit"]);
    assert_eq!(events[0]["fits"], false);
    let fit = &events[0]["fit"];
    assert!(fit["in_place_refusal_reason"].is_string());
    assert_eq!(fit.get("available_after_bytes"), Some(&Value::Null));
    for event in &events[1..] {
        assert_eq!(event["kind"], "no_space");
        assert_eq!(event["exit_code"], 3);
    }
    assert!(zip.exists());
}

#[test]
fn not_enough_space() {
    let tmp = TempDir::new().unwrap();
    let zip = zip_of(tmp.path(), "game.zip", &small_files());
    let before = fs::read(&zip).unwrap();
    let run = hatchzip(
        &[
            "extract",
            zip.to_str().unwrap(),
            "--keep-free",
            "900TB",
            "--yes",
            "--progress-json",
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(3));
    let events = events(&run);
    assert_eq!(
        sequence(&events),
        ["planned", "error", "exit"],
        "{events:#?}"
    );
    assert_eq!(events[0]["fits"], false);
    let error = &events[1];
    assert_eq!(error["archive"], zip.to_str().unwrap());
    assert_eq!(error["exit_code"], 3);
    assert_eq!(error["kind"], "no_space");
    assert_eq!(error["progress_saved"], false);
    assert!(error["message"].is_string(), "{error}");
    assert_eq!(events[2]["exit_code"], 3);
    assert_eq!(events[2]["kind"], "no_space");
    assert_eq!(fs::read(&zip).unwrap(), before);
}

/// A damaged archive ends with `damaged`, and the human text stays off
/// standard output.
#[test]
fn damaged_archive() {
    let tmp = TempDir::new().unwrap();
    let bad = tmp.path().join("broken.zip");
    fs::write(&bad, b"not an archive").unwrap();
    let run = hatchzip(
        &["extract", bad.to_str().unwrap(), "--yes", "--progress-json"],
        &[],
    );
    let code = run.status.code().unwrap();
    assert_ne!(code, 0);
    let events = events(&run);
    assert_eq!(sequence(&events), ["error", "exit"], "{events:#?}");
    assert_eq!(events[0]["exit_code"], code);
    assert_eq!(events[1]["exit_code"], code);
    assert!(events[0]["message"].is_string());
}

#[test]
fn requires_yes() {
    let tmp = TempDir::new().unwrap();
    let zip = zip_of(tmp.path(), "game.zip", &small_files());
    let run = hatchzip(&["extract", zip.to_str().unwrap(), "--progress-json"], &[]);
    assert_eq!(run.status.code(), Some(2));
    assert!(zip.exists());
}
