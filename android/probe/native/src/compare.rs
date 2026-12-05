//! Compares two result files, usually one from before a reboot and one from
//! after: did the same checks pass, and did the things an extractor would
//! remember a file or a filesystem by stay the same.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use crate::json::{self, Line};

type Row = BTreeMap<String, String>;

/// Belongs to the filesystem, so it is comparable whatever file the check
/// happened to use.
const FILESYSTEM: &[&str] = &[
    "st_dev",
    "fsid",
    "fs_type",
    "fs_name",
    "mount_point",
    "mount_fs",
    "mount_source",
    "mount_device",
];

/// Belongs to one file, so it only means something when both runs looked at
/// the same file (a line marked `persistent`).
const FILE: &[&str] = &["st_ino", "proc_path"];

/// Different after every boot by design; reported so the reader can see the
/// reboot happened.
const BOOT: &[&str] = &["boot_id"];

fn load(path: &Path) -> io::Result<BTreeMap<String, Row>> {
    let mut rows = BTreeMap::new();
    for line in std::fs::read_to_string(path)?.lines() {
        let Some(row) = json::parse(line) else {
            continue;
        };
        let (Some(label), Some(suite), Some(check)) =
            (row.get("label"), row.get("suite"), row.get("check"))
        else {
            continue;
        };
        if suite == "compare" {
            continue;
        }
        // A check that ran twice in one file: the later line is the answer.
        rows.insert(format!("{label}\t{suite}\t{check}"), row);
    }
    Ok(rows)
}

pub fn run(out: &mut dyn Write, before: &Path, after: &Path) -> io::Result<()> {
    let old = load(before)?;
    let new = load(after)?;
    let mut compared = 0u64;
    let mut changed = 0u64;
    let mut emit = |line: Line| writeln!(out, "{}", line.finish());

    for (key, a) in &old {
        let mut parts = key.split('\t');
        let (label, suite, check) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let name = format!("{suite}.{check}");
        let Some(b) = new.get(key) else {
            emit(
                Line::new(label, "compare", &name)
                    .flag("same", false)
                    .str("only_in", "before"),
            )?;
            changed += 1;
            continue;
        };
        // A check one of the runs did not make has nothing to compare.
        let skipped = |row: &Row| row.get("skipped").is_some_and(|value| value == "true");
        if skipped(a) || skipped(b) {
            continue;
        }
        let persistent = |row: &Row| row.get("persistent").is_some_and(|value| value == "true");
        let both_persistent = persistent(a) && persistent(b);
        let mut fields: Vec<&str> = vec!["ok", "errno"];
        fields.extend(FILESYSTEM);
        fields.extend(BOOT);
        if both_persistent {
            fields.extend(FILE);
        }
        for field in fields {
            let (Some(x), Some(y)) = (a.get(field), b.get(field)) else {
                continue;
            };
            compared += 1;
            let same = x == y;
            changed += u64::from(!same);
            // Unchanged results are the bulk; only identity is worth a line
            // when nothing moved.
            if same && matches!(field, "ok" | "errno") {
                continue;
            }
            emit(
                Line::new(label, "compare", &name)
                    .str("field", field)
                    .flag("same", same)
                    .str("before", x)
                    .str("after", y),
            )?;
        }
    }
    for key in new.keys().filter(|key| !old.contains_key(*key)) {
        let mut parts = key.split('\t');
        let (label, suite, check) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let name = format!("{suite}.{check}");
        emit(
            Line::new(label, "compare", &name)
                .flag("same", false)
                .str("only_in", "after"),
        )?;
        changed += 1;
    }
    emit(
        Line::new("", "compare", "summary")
            .num("checks_before", old.len() as u64)
            .num("checks_after", new.len() as u64)
            .num("fields_compared", compared)
            .num("differences", changed),
    )
}
