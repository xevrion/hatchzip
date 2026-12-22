//! The JSON that `list --json` and `check --json` print has exactly the
//! fields the README's "Machine-readable output (JSON)" section documents:
//! every documented field is there, and nothing else is. The field lists are
//! read from the README itself, so a field added to one side and not the
//! other fails here.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use serde_json::Value;
use tempfile::TempDir;

type Keys = BTreeSet<String>;

const HEADING: &str = "### Machine-readable output (JSON)";

/// What the README documents, field by field.
struct Documented {
    top_level: Keys,
    list_archive: Keys,
    entry: Keys,
    check_archive: Keys,
    space_plan: Keys,
    solid_block: Keys,
}

fn section() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
    let readme = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let start = readme
        .find(HEADING)
        .unwrap_or_else(|| panic!("README has no {HEADING:?} section"));
    let rest = &readme[start + HEADING.len()..];
    let end = rest.find("\n### ").unwrap_or(rest.len());
    rest[..end].to_string()
}

/// The first-column field names of the first table after the line that
/// contains `marker`.
fn table_after(section: &str, marker: &str) -> Keys {
    let mut lines = section.lines().skip_while(|l| !l.contains(marker));
    assert!(
        lines.next().is_some(),
        "README JSON section has no line containing {marker:?}"
    );
    let rows: Vec<&str> = lines
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .collect();
    assert!(rows.len() > 2, "no table after {marker:?}");
    // The header and the `|---|` line come first.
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

/// The section names this field in backticks, in prose or a table.
fn mentioned(section: &str, field: &str) -> bool {
    section.contains(&format!("`{field}`"))
}

fn keys(v: &Value) -> Keys {
    v.as_object()
        .unwrap_or_else(|| panic!("not an object: {v}"))
        .keys()
        .cloned()
        .collect()
}

fn documented() -> Documented {
    let s = section();

    let example = s
        .split("```json\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("README JSON section has no ```json example");
    let example: Value = serde_json::from_str(example).expect("README JSON example parses");
    let example_archive = &example["archives"][0];
    let example_entry = &example_archive["entries"][0];

    let metadata = table_after(&s, "The archive metadata fields are");
    let entry = table_after(&s, "`list --json` adds an `entries` array");
    let space_plan = table_after(&s, "`check --json` adds a `space_plan` object");
    let solid_block = table_after(&s, "`check --json` also has a `solid_blocks` list");

    // Fields the README documents in prose rather than in a table.
    for field in [
        "error",
        "entries",
        "space_plan",
        "solid_blocks",
        "damaged_entries",
    ] {
        assert!(mentioned(&s, field), "README no longer names `{field}`");
    }
    let with = |extra: &[&str]| -> Keys {
        let mut k = metadata.clone();
        k.extend(extra.iter().map(|s| s.to_string()));
        k
    };
    let list_archive = with(&["entries", "error"]);
    let check_archive = with(&["space_plan", "solid_blocks", "damaged_entries", "error"]);

    // The example is part of the documentation too: it must agree with the
    // tables, or the README contradicts itself.
    assert_eq!(
        keys(example_archive),
        list_archive,
        "the README's list example and its tables disagree"
    );
    assert_eq!(
        keys(example_entry),
        entry,
        "the README's entry example and its table disagree"
    );

    Documented {
        top_level: keys(&example),
        list_archive,
        entry,
        check_archive,
        space_plan,
        solid_block,
    }
}

fn small_files() -> Files {
    let mut files = Files::new();
    files.insert("game/readme.txt".into(), b"hello\n".to_vec());
    files.insert("game/data/blob.bin".into(), noise(20_000, 7));
    files.insert("game/empty.txt".into(), Vec::new());
    files
}

fn archives(dir: &Path) -> Vec<PathBuf> {
    let files = small_files();
    vec![
        zip_of(dir, "game.zip", &files),
        sevenz_of(dir, "game.7z", &files, true),
        targz_of(dir, "game.tar.gz", &files),
    ]
}

fn run_json(args: &[&str]) -> Value {
    let run = hatchzip(args, &[]);
    serde_json::from_slice(&run.stdout).unwrap_or_else(|e| {
        panic!(
            "{args:?}: invalid JSON: {e}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        )
    })
}

fn assert_keys(what: &str, got: &Value, want: &Keys) {
    let got = keys(got);
    let missing: Vec<_> = want.difference(&got).collect();
    let extra: Vec<_> = got.difference(want).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{what}: documented but missing {missing:?}, present but undocumented {extra:?}"
    );
}

#[test]
fn list_json_has_the_documented_fields() {
    let doc = documented();
    let tmp = TempDir::new().unwrap();
    for archive in archives(tmp.path()) {
        let a = archive.to_str().unwrap();
        let out = run_json(&["list", a, "--json"]);
        assert_keys(&format!("list {a}"), &out, &doc.top_level);
        let result = &out["archives"][0];
        assert!(result["error"].is_null(), "list {a}: {}", result["error"]);
        assert_keys(&format!("list {a} archive"), result, &doc.list_archive);
        let entries = result["entries"].as_array().unwrap();
        assert!(!entries.is_empty(), "list {a}: no entries");
        for entry in entries {
            assert_keys(&format!("list {a} entry"), entry, &doc.entry);
        }
    }
}

#[test]
fn check_json_has_the_documented_fields() {
    let doc = documented();
    let tmp = TempDir::new().unwrap();
    for archive in archives(tmp.path()) {
        let a = archive.to_str().unwrap();
        // Fits, then refused in place: the refusal still prints a full plan.
        for keep_free in ["0", "900TB"] {
            let out = run_json(&["check", a, "--json", "--keep-free", keep_free]);
            let what = format!("check {a} --keep-free {keep_free}");
            assert_keys(&what, &out, &doc.top_level);
            let result = &out["archives"][0];
            assert!(result["error"].is_null(), "{what}: {}", result["error"]);
            assert_keys(&format!("{what} archive"), result, &doc.check_archive);
            assert_keys(
                &format!("{what} space_plan"),
                &result["space_plan"],
                &doc.space_plan,
            );
            // Blocks are listed only from 512 MiB of output, more than a
            // test archive holds, so the per-block fields are checked only
            // when one shows up.
            for block in result["solid_blocks"].as_array().unwrap() {
                assert_keys(&format!("{what} solid block"), block, &doc.solid_block);
            }
        }
    }
}

/// An archive that cannot be read keeps the same fields, with `null` where
/// nothing is known, as the README says.
#[test]
fn unreadable_archive_keeps_the_documented_fields() {
    let doc = documented();
    let tmp = TempDir::new().unwrap();
    let bad = tmp.path().join("broken.zip");
    fs::write(&bad, b"not an archive").unwrap();
    let b = bad.to_str().unwrap();

    let list = run_json(&["list", b, "--json"]);
    let result = &list["archives"][0];
    assert!(result["error"].is_string(), "list {b}: expected an error");
    assert_keys("list of a broken archive", result, &doc.list_archive);

    let check = run_json(&["check", b, "--json", "--keep-free", "0"]);
    let result = &check["archives"][0];
    assert!(result["error"].is_string(), "check {b}: expected an error");
    assert_keys("check of a broken archive", result, &doc.check_archive);
}

#[test]
fn cleanup_json_has_exactly_the_documented_fields() {
    let documented = table_after(&section(), "`cleanup --json` reports");
    let tmp = TempDir::new().unwrap();
    zip_of(tmp.path(), "a.zip", &sample_files());
    let out = hatchzip(&["cleanup", tmp.path().to_str().unwrap(), "--json"], &[]);
    assert_ok(&out);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["version"], 1);
    assert_eq!(keys(&v["archives"][0]), documented);
}
