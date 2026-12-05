//! `--skip-damaged`: archives that were whole when they were made, damaged
//! here at chosen offsets, then extracted with and without the flag.
//!
//! Without it a damaged entry stops the run where it is. With it, what
//! decoded of the entry is saved as `<name>.damaged`, never under its own
//! name, every other entry comes out byte for byte, the run lists what it
//! went past and exits with status 6.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

/// The status of a run that went past damaged entries.
const SKIPPED: i32 = 6;

const STORED: &str = "game/data/stored.bin";
const DEFLATED: &str = "game/data/deflated.bin";
const BZIPPED: &str = "game/data/bzipped.txt";

/// Everything a run printed, with `/` between the parts of a path on every
/// system, as the archives name their entries.
fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .replace('\\', "/")
}

fn extract_with(archive: &Path, out: &Path, more: &[&str], env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    args.extend(more);
    hatchzip(&args, env)
}

fn skip(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    extract_with(archive, out, &["--skip-damaged"], env)
}

fn damaged_file(out: &Path, name: &str) -> PathBuf {
    out.join(format!("{name}.damaged"))
}

/// Every file under `out`, relative, with `/` separators.
fn tree(out: &Path) -> Vec<String> {
    fn walk(dir: &Path, all: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, all);
            } else {
                all.push(p);
            }
        }
    }
    let mut all = Vec::new();
    if out.exists() {
        walk(out, &mut all);
    }
    let mut names: Vec<String> = all
        .iter()
        .map(|p| {
            p.strip_prefix(out)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    names.sort();
    names
}

/// Checks a finished run: every entry of `files` not in `damaged` is there
/// byte for byte, each damaged one exists only as `<name>.damaged` holding
/// exactly the bytes given (or not at all, for `None`), and nothing else
/// is in `out`.
fn assert_saved(out: &Path, files: &Files, damaged: &[(&str, Option<&[u8]>)]) {
    let mut expected = Vec::new();
    for (name, data) in files {
        match damaged.iter().find(|(d, _)| d == name) {
            None => {
                let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert!(got == *data, "{name} differs from the archive");
                expected.push(name.clone());
            }
            Some((_, saved)) => {
                assert!(
                    !out.join(name).exists(),
                    "{name} is damaged and must not exist under its own name"
                );
                match saved {
                    Some(bytes) => {
                        let got = fs::read(damaged_file(out, name))
                            .unwrap_or_else(|e| panic!("{name}.damaged: {e}"));
                        assert!(
                            got == *bytes,
                            "{name}.damaged holds {} bytes, expected {}",
                            got.len(),
                            bytes.len()
                        );
                        expected.push(format!("{name}.damaged"));
                    }
                    None => assert!(!damaged_file(out, name).exists()),
                }
            }
        }
    }
    expected.sort();
    assert_eq!(tree(out), expected, "what is in the output folder");
}

fn zip_files() -> Files {
    zip_files_of(200_000, 400_000)
}

/// With a stored and a deflated entry of the sizes given.
fn zip_files_of(stored: usize, deflated: usize) -> Files {
    let mut files = Files::new();
    files.insert("game/a-first.txt".into(), b"first\n".repeat(300));
    files.insert(STORED.into(), noise(stored, 3));
    files.insert(DEFLATED.into(), noise(deflated, 4));
    files.insert(BZIPPED.into(), b"compressible text\n".repeat(4000));
    files.insert("game/empty.txt".into(), Vec::new());
    for i in 0..12 {
        files.insert(
            format!("game/many/file{i:02}.txt"),
            format!("file number {i}\n").repeat(50).into(),
        );
    }
    files.insert("game/z-last.txt".into(), b"last\n".repeat(300));
    files
}

fn method_of(name: &str) -> CompressionMethod {
    match name {
        STORED => CompressionMethod::Stored,
        BZIPPED => CompressionMethod::Bzip2,
        _ => CompressionMethod::Deflated,
    }
}

fn zip_bytes(files: &Files) -> Vec<u8> {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in files {
        let opts = SimpleFileOptions::default().compression_method(method_of(name));
        w.start_file(name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// Where an entry's data lies in the archive: its start and length.
fn data_of(zip: &[u8], name: &str) -> (usize, usize) {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
    let entry = archive.by_name(name).unwrap();
    (
        entry.data_start().unwrap() as usize,
        entry.compressed_size() as usize,
    )
}

/// Flips one byte in the middle of the stored entry: every byte of it still
/// decodes, and the checksum no longer matches. Returns what it now holds.
fn damage_stored(zip: &mut [u8], files: &Files) -> Vec<u8> {
    let (start, len) = data_of(zip, STORED);
    assert_eq!(len, files[STORED].len());
    zip[start + len / 2] ^= 0x55;
    zip[start..start + len].to_vec()
}

/// Breaks the deflate stream of the deflated entry at a block boundary, so
/// decoding stops there with everything before it intact. Deflate keeps
/// noise in stored blocks, each led by its length and the complement of it;
/// the complement of one is damaged. Returns how much output lies before it.
fn damage_deflated(zip: &mut [u8], files: &Files) -> usize {
    let (start, len) = data_of(zip, DEFLATED);
    let (mut at, mut before) = (start, 0usize);
    loop {
        assert_eq!(zip[at] & 0x06, 0, "noise deflates into stored blocks");
        let block = usize::from(u16::from_le_bytes([zip[at + 1], zip[at + 2]]));
        if before + block > files[DEFLATED].len() / 2 {
            break;
        }
        before += block;
        at += 5 + block;
        assert!(at < start + len);
    }
    assert!(before > 0, "the damage lies after at least one block");
    zip[at + 3] ^= 0xFF;
    before
}

struct Case {
    /// Holds the folder for as long as the case lives.
    _tmp: TempDir,
    archive: PathBuf,
    out: PathBuf,
    files: Files,
    /// The stored entry as the damaged archive holds it.
    stored: Vec<u8>,
    /// Where in the deflated entry's output the damage lies.
    deflated: usize,
}

impl Case {
    /// How much of the deflated entry was saved. Everything before the
    /// damaged block decodes; a decoder hands over what it has in pieces,
    /// so the last of them before the failure may not have come out.
    fn deflated_saved(&self) -> usize {
        let saved = fs::metadata(damaged_file(&self.out, DEFLATED))
            .unwrap()
            .len() as usize;
        // A streamed entry is read a megabyte at a time.
        assert!(
            saved <= self.deflated && saved + (1 << 20) >= self.deflated,
            "{saved} bytes saved with the damage at {}",
            self.deflated
        );
        saved
    }

    fn damaged(&self) -> Vec<(&str, Option<&[u8]>)> {
        vec![
            (STORED, Some(&self.stored[..])),
            (
                DEFLATED,
                Some(&self.files[DEFLATED][..self.deflated_saved()]),
            ),
        ]
    }
}

/// A ZIP with one stored and one deflated entry damaged, among entries
/// that are fine before, between and after them.
fn damaged_zip() -> Case {
    damaged_zip_of(zip_files())
}

fn damaged_zip_of(files: Files) -> Case {
    let tmp = TempDir::new().unwrap();
    let mut zip = zip_bytes(&files);
    let stored = damage_stored(&mut zip, &files);
    let deflated = damage_deflated(&mut zip, &files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    Case {
        _tmp: tmp,
        archive,
        out,
        files,
        stored,
        deflated,
    }
}

fn assert_summary(run: &Output, case: &Case) {
    let said = text(run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(
        said.contains("2 entries are damaged in the archive and were not extracted whole"),
        "{said}"
    );
    let stored = case.stored.len();
    assert!(
        said.contains(&format!(
            "{STORED}: all {stored} bytes saved as {STORED}.damaged"
        )),
        "{said}"
    );
    assert!(said.contains("does not match its checksum"), "{said}");
    let (saved, size) = (case.deflated_saved(), case.files[DEFLATED].len());
    assert!(
        said.contains(&format!(
            "{DEFLATED}: {saved} of {size} bytes saved as {DEFLATED}.damaged"
        )),
        "{said}"
    );
}

/// Without the flag a damaged entry stops the run, as it always has: the
/// entries after it in the archive are out, the entry and everything before
/// it are still in the archive, nothing of it is on disk, and a rerun stops
/// at the same place. The message now says what the choices are.
#[test]
fn damage_stops_the_run_without_the_flag() {
    let case = damaged_zip();
    let one_at_a_time = [("HATCHZIP_BATCH_ENTRIES", "1")];
    for _ in 0..2 {
        let run = extract(&case.archive, &case.out, &one_at_a_time);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(1), "{said}");
        assert!(said.contains(STORED), "{said}");
        assert!(said.contains("--skip-damaged"), "{said}");
        assert!(said.contains("hatchzip restore"), "{said}");
        assert!(!case.out.join(STORED).exists());
        assert!(!damaged_file(&case.out, STORED).exists());
        // The run goes from the end of the archive, so it stopped at the
        // stored entry with the deflated one, which comes before it, not
        // reached. Both are still in the archive.
        let (stored_at, _) = data_of(&zip_bytes(&case.files), STORED);
        assert!(fs::metadata(&case.archive).unwrap().len() > stored_at as u64);
        for p in side_files(&case.archive) {
            assert!(p.exists(), "{} holds the progress", p.display());
        }
        // Everything after it came out whole.
        for (name, data) in case.files.iter().filter(|(n, _)| n.as_str() > STORED) {
            assert_eq!(&fs::read(case.out.join(name)).unwrap(), data, "{name}");
        }
        assert!(!tree(&case.out).iter().any(|n| n.ends_with(".damaged")));
    }

    // Restore gives back an archive with the damaged entries still in it.
    assert_ok(&hatchzip(&["restore", case.archive.to_str().unwrap()], &[]));
    let listed = text(&hatchzip(&["list", case.archive.to_str().unwrap()], &[]));
    assert!(
        listed.contains(STORED) && listed.contains(DEFLATED),
        "{listed}"
    );
}

/// With the flag the run completes: every undamaged entry byte for byte,
/// each damaged one only as `.damaged` with exactly what decoded, the
/// archive consumed, the list of what was passed, and status 6.
#[test]
fn damaged_entries_are_saved_and_the_run_goes_on() {
    let case = damaged_zip();
    let run = skip(&case.archive, &case.out, &[]);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
    let said = text(&run);
    assert!(said.contains("removed from the archive"), "{said}");
}

/// The same with one entry per batch, and with the flag given to a run
/// that had stopped at the damage without it.
#[test]
fn a_stopped_run_goes_on_once_the_flag_is_given() {
    let case = damaged_zip();
    let one_at_a_time = [("HATCHZIP_BATCH_ENTRIES", "1")];
    let run = extract(&case.archive, &case.out, &one_at_a_time);
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));

    let run = skip(&case.archive, &case.out, &one_at_a_time);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
}

/// Outside a terminal the flag is confirmed with `--yes` like the removal
/// of the archive itself, on a fresh run and on one already under way.
#[test]
fn the_flag_is_confirmed_like_the_removal_of_the_archive() {
    let case = damaged_zip();
    let before = fs::read(&case.archive).unwrap();
    let (a, o) = (case.archive.to_str().unwrap(), case.out.to_str().unwrap());
    let args = ["extract", a, "-o", o, "--keep-free", "0", "--skip-damaged"];
    let run = hatchzip(&args, &[]);
    assert_eq!(run.status.code(), Some(1));
    let said = text(&run);
    assert!(
        said.contains("--yes") && said.contains("--skip-damaged"),
        "{said}"
    );
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert!(!case.out.exists());

    // A run that stopped at damage, then asked to go past it without --yes.
    let stopped = extract(&case.archive, &case.out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert_eq!(stopped.status.code(), Some(1));
    let left = fs::read(&case.archive).unwrap();
    let files_before = tree(&case.out);
    let run = hatchzip(&args, &[]);
    assert_eq!(run.status.code(), Some(1));
    assert!(
        text(&run).contains("pass --yes to confirm"),
        "{}",
        text(&run)
    );
    assert_eq!(fs::read(&case.archive).unwrap(), left);
    assert_eq!(tree(&case.out), files_before);
}

/// The same archive cut into volumes, with the damage inside them: each
/// volume is deleted as the run passes it, the damaged entries' with it.
#[test]
fn a_split_set_goes_past_damage_volume_by_volume() {
    let case = damaged_zip();
    let bytes = fs::read(&case.archive).unwrap();
    fs::remove_file(&case.archive).unwrap();
    let volumes = split(&bytes, &case.archive, 5);
    let run = skip(&volumes[2], &case.out, &[("HATCHZIP_BATCH_ENTRIES", "3")]);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    for v in &volumes {
        assert!(!v.exists(), "{} should be gone", v.display());
    }
    assert_no_side_files(&volumes[0]);
}

/// With the archive kept nothing is cut, so the flag takes nothing away:
/// the archive is byte for byte what it was, and the output is the same.
#[test]
fn a_kept_archive_stays_byte_identical() {
    let case = damaged_zip();
    let before = fs::read(&case.archive).unwrap();
    let (a, o) = (case.archive.to_str().unwrap(), case.out.to_str().unwrap());
    // No --yes: keeping the archive needs no confirmation, with the flag too.
    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--keep-archive",
            "--skip-damaged",
        ],
        &[],
    );
    assert_summary(&run, &case);
    assert!(
        text(&run).contains("The archive was kept"),
        "{}",
        text(&run)
    );
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert_no_side_files(&case.archive);
}

/// Killed around the commit of every batch, the ones with a damaged entry
/// among them, then resumed: the same output, and the last run still lists
/// every damaged entry, also those whose batch an earlier run committed.
#[test]
fn a_crash_around_a_damaged_batch_resumes_to_the_same_result() {
    let entries = zip_files().len() as u32;
    for point in ["after-extract", "after-journal"] {
        for after in 0..entries {
            let case = damaged_zip();
            let after = after.to_string();
            let crashed = skip(
                &case.archive,
                &case.out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ],
            );
            assert!(
                !crashed.status.success() && crashed.status.code() != Some(SKIPPED),
                "{point}#{after} should have crashed: {}",
                text(&crashed)
            );
            let run = skip(&case.archive, &case.out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
            assert_summary(&run, &case);
            assert_saved(&case.out, &case.files, &case.damaged());
            assert_consumed(&case.archive);
        }
    }
}

/// The same crashes, with all entries in one batch.
#[test]
fn a_crash_in_one_large_batch_resumes_to_the_same_result() {
    for point in ["after-extract", "after-journal"] {
        let case = damaged_zip();
        let crashed = skip(&case.archive, &case.out, &[("HATCHZIP_CRASH_AT", point)]);
        assert!(!crashed.status.success(), "{}", text(&crashed));
        assert_ne!(crashed.status.code(), Some(SKIPPED));
        let run = skip(&case.archive, &case.out, &[]);
        assert_summary(&run, &case);
        assert_saved(&case.out, &case.files, &case.damaged());
        assert_consumed(&case.archive);
    }
}

/// A run that was allowed to go past damage, killed after its first damaged
/// entry was committed, then resumed without the flag: it stops at the next
/// one, as any run without the flag does, and still reports the earlier one
/// once the flag completes it.
#[test]
fn a_resume_without_the_flag_stops_at_damage_again() {
    let case = damaged_zip();
    let files: Vec<&String> = case.files.keys().collect();
    // Batches go from the last entry down, one entry each: this many
    // commits take the run just past the stored entry.
    let past_stored = files.iter().rev().position(|n| *n == STORED).unwrap() + 1;
    let crashed = skip(
        &case.archive,
        &case.out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", &(past_stored - 1).to_string()),
        ],
    );
    assert!(!crashed.status.success());
    assert_eq!(
        fs::read(damaged_file(&case.out, STORED)).unwrap(),
        case.stored
    );

    // check says what the journal holds, in text and in JSON.
    let checked = hatchzip(&["check", case.archive.to_str().unwrap()], &[]);
    assert!(
        text(&checked).contains("1 entry so far damaged and not extracted whole"),
        "{}",
        text(&checked)
    );
    let json = hatchzip(&["check", case.archive.to_str().unwrap(), "--json"], &[]);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let damaged = &doc["archives"][0]["damaged_entries"];
    assert_eq!(damaged.as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(damaged[0]["path"], STORED);
    assert_eq!(damaged[0]["saved_path"], format!("{STORED}.damaged"));
    assert_eq!(damaged[0]["size_bytes"], 200_000);
    assert_eq!(damaged[0]["saved_bytes"], 200_000);
    assert_eq!(doc["archives"][0]["state"], "resuming");
    assert_eq!(damaged[0]["reason"], "checksum");

    let one_at_a_time = [("HATCHZIP_BATCH_ENTRIES", "1")];
    let run = extract(&case.archive, &case.out, &one_at_a_time);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains(DEFLATED) && said.contains("--skip-damaged"),
        "{said}"
    );
    assert!(!damaged_file(&case.out, DEFLATED).exists());
    assert!(case.archive.exists());

    let run = skip(&case.archive, &case.out, &one_at_a_time);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
}

/// A fresh archive's JSON has no damaged entries to report.
#[test]
fn check_json_has_no_damaged_entries_for_a_fresh_archive() {
    let case = damaged_zip();
    let json = hatchzip(&["check", case.archive.to_str().unwrap(), "--json"], &[]);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(doc["archives"][0]["damaged_entries"].is_null(), "{doc}");
}

/// Restore after a run that went past damage: the entries left become an
/// archive again, the damaged entry the run committed is not among them
/// and stays as its `.damaged` file, and restore says so. One the run had
/// saved but not committed is still in the archive, so its `.damaged` file
/// goes like any uncommitted output.
#[test]
fn restore_gives_back_what_is_left_and_says_what_is_not() {
    let files = zip_files();
    let names: Vec<&String> = files.keys().collect();
    let past_stored = names.iter().rev().position(|n| *n == STORED).unwrap() + 1;
    for (point, committed) in [("after-journal", true), ("after-extract", false)] {
        let case = damaged_zip();
        let crashed = skip(
            &case.archive,
            &case.out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &(past_stored - 1).to_string()),
            ],
        );
        assert!(!crashed.status.success());
        assert!(damaged_file(&case.out, STORED).exists(), "{point}");

        let restored = hatchzip(&["restore", case.archive.to_str().unwrap()], &[]);
        let said = text(&restored);
        assert_ok(&restored);
        assert_no_side_files(&case.archive);
        let listed = text(&hatchzip(&["list", case.archive.to_str().unwrap()], &[]));
        assert!(listed.contains(DEFLATED), "{listed}");
        if committed {
            assert!(said.contains("went past 1 damaged entry"), "{said}");
            assert!(said.contains(&format!("{STORED}.damaged")), "{said}");
            assert!(!listed.contains(STORED), "{listed}");
            assert_eq!(
                fs::read(damaged_file(&case.out, STORED)).unwrap(),
                case.stored
            );
        } else {
            assert!(!said.contains("damaged"), "{said}");
            assert!(listed.contains(STORED), "{listed}");
            assert!(!damaged_file(&case.out, STORED).exists());
        }
        // What was restored extracts again, to the same end.
        let run = skip(&case.archive, &case.out, &[]);
        assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
        assert_saved(&case.out, &case.files, &case.damaged());
    }
}

/// `--verify-first` finds the damage before anything is cut. With the flag
/// it is listed before the run starts, which then goes past it. Damage the
/// run would stop at is refused there, with the archive untouched.
#[test]
fn verify_first_lists_the_damage_and_goes_on() {
    let case = damaged_zip();
    let run = extract_with(
        &case.archive,
        &case.out,
        &["--verify-first", "--skip-damaged"],
        &[],
    );
    let said = text(&run);
    assert!(said.contains("Damage found before extracting"), "{said}");
    assert!(said.contains("2 entries or blocks do not verify"), "{said}");
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);

    // Without the flag it stops the run, as before.
    let case = damaged_zip();
    let before = fs::read(&case.archive).unwrap();
    let run = extract_with(&case.archive, &case.out, &["--verify-first"], &[]);
    assert_eq!(run.status.code(), Some(4), "{}", text(&run));
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert!(!case.out.exists());
    assert_no_side_files(&case.archive);
}

/// An entry in a method whose decoder can refuse valid data is never taken
/// for damaged: the run stops at it with the flag as without, and verifying
/// with the flag refuses the archive while it is whole.
#[test]
fn a_method_that_fails_for_other_reasons_is_never_skipped() {
    let tmp = TempDir::new().unwrap();
    let files = zip_files();
    let mut zip = zip_bytes(&files);
    let (start, len) = data_of(&zip, BZIPPED);
    for b in &mut zip[start + len / 2..start + len / 2 + 8] {
        *b ^= 0xA5;
    }
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");

    let run = extract_with(&archive, &out, &["--verify-first", "--skip-damaged"], &[]);
    assert_eq!(run.status.code(), Some(4), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), zip);
    assert!(!out.exists());

    let run = skip(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(said.contains(BZIPPED), "{said}");
    assert!(!out.join(BZIPPED).exists() && !damaged_file(&out, BZIPPED).exists());
    // It is still in the archive, for a program that can read it.
    assert!(fs::metadata(&archive).unwrap().len() > start as u64);
}

/// Nothing is ever replaced: a file at the name a damaged entry would be
/// saved under, or an entry of that name, refuses the flag before anything
/// is touched.
#[test]
fn a_taken_damaged_name_refuses_the_flag() {
    let case = damaged_zip();
    let before = fs::read(&case.archive).unwrap();
    let theirs = damaged_file(&case.out, "game/z-last.txt");
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    fs::write(&theirs, b"someone else's").unwrap();
    let run = skip(&case.archive, &case.out, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("already exists") && said.contains("Nothing was modified"),
        "{said}"
    );
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert_eq!(fs::read(&theirs).unwrap(), b"someone else's");
    assert_eq!(tree(&case.out), ["game/z-last.txt.damaged"]);
    assert_no_side_files(&case.archive);

    // The same for a run already under way that is given the flag.
    let case = damaged_zip();
    let stopped = extract(&case.archive, &case.out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert_eq!(stopped.status.code(), Some(1));
    let theirs = damaged_file(&case.out, DEFLATED);
    fs::write(&theirs, b"someone else's").unwrap();
    let left = fs::read(&case.archive).unwrap();
    let run = skip(&case.archive, &case.out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    assert_eq!(fs::read(&theirs).unwrap(), b"someone else's");
    assert_eq!(fs::read(&case.archive).unwrap(), left);

    // An archive that holds the name itself.
    let tmp = TempDir::new().unwrap();
    let mut files = zip_files();
    files.insert(
        format!("{STORED}.DAMAGED"),
        b"an entry of that name".to_vec(),
    );
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let run = skip(&archive, &out, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("cannot be saved in this extraction"),
        "{said}"
    );
    assert_eq!(fs::read(&archive).unwrap(), zip);
    assert!(!out.exists());
    // Without the flag it extracts like any archive.
    assert_ok(&extract(&archive, &out, &[]));
}

/// Where the flag has nothing sound to do it is refused, with the archive
/// untouched: an extraction that replaces files, a compressed tar, an
/// encrypted archive.
#[test]
fn the_flag_is_refused_where_it_cannot_be_sound() {
    // Replacing existing files.
    let case = damaged_zip();
    let before = fs::read(&case.archive).unwrap();
    let existing = case.out.join("game/z-last.txt");
    fs::create_dir_all(existing.parent().unwrap()).unwrap();
    fs::write(&existing, b"already here").unwrap();
    let run = extract_with(
        &case.archive,
        &case.out,
        &["--replace", "--skip-damaged"],
        &[],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(said.contains("replaces existing files"), "{said}");
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert_eq!(fs::read(&existing).unwrap(), b"already here");
    assert_no_side_files(&case.archive);
    // With nothing to replace, --replace changes nothing about it.
    fs::remove_file(&existing).unwrap();
    let run = extract_with(
        &case.archive,
        &case.out,
        &["--replace", "--skip-damaged"],
        &[],
    );
    assert_summary(&run, &case);

    // A compressed tar.
    let tmp = TempDir::new().unwrap();
    let archive = targz_of(tmp.path(), "game.tar.gz", &sample_files());
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let run = skip(&archive, &out, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("compressed tar") && said.contains("Nothing was modified"),
        "{said}"
    );
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(!out.exists());
    assert_no_side_files(&archive);
}

/// A wrong password is a wrong password, flag or not, and with the right
/// one the flag is refused: in an encrypted entry the two cannot be told
/// apart.
#[test]
fn a_wrong_password_is_never_damage() {
    use zip::AesMode;

    let tmp = TempDir::new().unwrap();
    let files = zip_files();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in &files {
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .with_aes_encryption(AesMode::Aes256, "secret");
        w.start_file(name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    let zip = w.finish().unwrap().into_inner();
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");

    let run = extract_with(
        &archive,
        &out,
        &["--skip-damaged", "--password", "wrong"],
        &[],
    );
    assert_eq!(run.status.code(), Some(5), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), zip);
    assert!(!out.exists());

    let run = extract_with(
        &archive,
        &out,
        &["--skip-damaged", "--password", "secret"],
        &[],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("encrypted") && said.contains("Nothing was modified"),
        "{said}"
    );
    assert_eq!(fs::read(&archive).unwrap(), zip);
    assert!(!out.exists());
    assert_no_side_files(&archive);

    assert_ok(&extract_with(
        &archive,
        &out,
        &["--password", "secret"],
        &[],
    ));
    assert_tree_of(&out, &files);
}

fn assert_tree_of(out: &Path, files: &Files) {
    assert_saved(out, files, &[]);
}

/// A tar has no checksums, so nothing in it is ever found damaged: the flag
/// is accepted and the extraction is the usual one.
#[test]
fn a_tar_extracts_as_usual_with_the_flag() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = tar_of(tmp.path(), "game.tar", &files);
    let out = tmp.path().join("out");
    assert_ok(&skip(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Large entries are extracted while their own archive bytes are freed, so
/// by the time the damage is met part of the entry is nowhere but in its
/// part file. `HATCHZIP_STREAM_STEP` makes both damaged entries take that
/// path, with several resume points before the damage.
const STEP: &str = "2097152";

fn streamed_zip() -> Case {
    damaged_zip_of(zip_files_of(9_000_000, 11_000_000))
}

#[test]
fn a_streamed_entry_is_saved_as_far_as_it_decoded() {
    let streamed = [("HATCHZIP_STREAM_STEP", STEP)];

    // Without the flag it stops, and stops again at the same place.
    let case = streamed_zip();
    for _ in 0..2 {
        let run = extract(&case.archive, &case.out, &streamed);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(1), "{said}");
        assert!(said.contains("--skip-damaged"), "{said}");
        assert!(!case.out.join(STORED).exists());
        assert!(!tree(&case.out).iter().any(|n| n.ends_with(".damaged")));
    }
    // The flag then takes it from the resume point the journal holds.
    let run = skip(&case.archive, &case.out, &streamed);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);

    let case = streamed_zip();
    let run = skip(&case.archive, &case.out, &streamed);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
}

/// Killed at every step of a resume point inside the damaged entries and
/// around their commits, then resumed: the same result, the same list.
#[test]
fn a_crash_inside_a_streamed_damaged_entry_resumes_to_the_same_result() {
    let points = [
        ("stream-after-sync", &[0, 1, 3, 5][..]),
        ("stream-after-journal", &[0, 2, 4, 5][..]),
        ("stream-after-punch", &[0, 1, 4, 5][..]),
        ("after-extract", &[0, 1, 2, 3, 4][..]),
        ("after-journal", &[0, 1, 2, 3, 4][..]),
    ];
    for (point, afters) in points {
        for after in afters {
            let case = streamed_zip();
            let after = after.to_string();
            let crashed = skip(
                &case.archive,
                &case.out,
                &[
                    ("HATCHZIP_STREAM_STEP", STEP),
                    ("HATCHZIP_BATCH_ENTRIES", "4"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ],
            );
            assert!(
                !crashed.status.success() && crashed.status.code() != Some(SKIPPED),
                "{point}#{after} should have crashed: {}",
                text(&crashed)
            );
            let run = skip(&case.archive, &case.out, &[("HATCHZIP_STREAM_STEP", STEP)]);
            assert!(
                run.status.code() == Some(SKIPPED),
                "{point}#{after}: {}",
                text(&run)
            );
            assert_summary(&run, &case);
            assert_saved(&case.out, &case.files, &case.damaged());
            assert_consumed(&case.archive);
        }
    }
}

/// Where each block's packed data lies in a 7z archive: start and length.
fn sevenz_blocks(archive: &Path) -> Vec<(usize, usize)> {
    use sevenz_rust2::{Archive, Password};

    let mut file = fs::File::open(archive).unwrap();
    let a = Archive::read(&mut file, &Password::empty()).unwrap();
    let base = 32 + a.pack_pos() as usize;
    let offsets = a.stream_map.pack_stream_offsets();
    a.stream_map
        .block_first_pack_stream_index()
        .iter()
        .map(|&first| {
            (
                base + offsets[first] as usize,
                a.pack_sizes()[first] as usize,
            )
        })
        .collect()
}

const BIG: &str = "game/data/big.pak";

/// A 7z with one file to a block: the damaged file is saved, every other
/// one comes out whole. Killed around every commit as well.
#[test]
fn a_damaged_7z_file_is_saved_and_the_rest_come_out() {
    let build = |dir: &Path| {
        let files = sample_files();
        let archive = sevenz_of(dir, "game.7z", &files, false);
        // The largest block is the 3 MB file. Its data does not compress,
        // so a flipped byte of it is a flipped byte of the file.
        let (start, len) = *sevenz_blocks(&archive)
            .iter()
            .max_by_key(|(_, len)| *len)
            .unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        bytes[start + len / 2] ^= 0x55;
        fs::write(&archive, bytes).unwrap();
        (archive, files)
    };
    let check = |run: &Output, out: &Path, files: &Files, archive: &Path| {
        let said = text(run);
        assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
        assert!(
            said.contains("1 entry is damaged in the archive and was not extracted whole"),
            "{said}"
        );
        let saved = fs::read(damaged_file(out, BIG)).unwrap();
        let original = &files[BIG];
        assert_eq!(saved.len(), original.len());
        let differ = saved.iter().zip(original).filter(|(a, b)| a != b).count();
        assert_eq!(differ, 1, "one byte of the file was flipped");
        assert!(said.contains(&format!("{BIG}: all 3000000 bytes saved as {BIG}.damaged")));
        // Empty files and folders have no data, and come out as always.
        assert!(out.join(EMPTY_DIR).is_dir());
        assert_saved(out, files, &[(BIG, Some(&saved))]);
        assert_consumed(archive);
    };

    let tmp = TempDir::new().unwrap();
    let (archive, files) = build(tmp.path());
    let out = tmp.path().join("out");
    let stopped = extract(&archive, &out, &[]);
    let said = text(&stopped);
    assert_eq!(stopped.status.code(), Some(1), "{said}");
    assert!(
        said.contains(BIG) && said.contains("--skip-damaged"),
        "{said}"
    );
    assert!(!out.join(BIG).exists() && !damaged_file(&out, BIG).exists());
    let run = skip(&archive, &out, &[]);
    check(&run, &out, &files, &archive);

    for point in ["after-extract", "after-journal"] {
        for after in [0, 1, 3, 20, 40] {
            let tmp = TempDir::new().unwrap();
            let (archive, files) = build(tmp.path());
            let out = tmp.path().join("out");
            let crashed = skip(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after.to_string()),
                ],
            );
            assert!(!crashed.status.success(), "{point}#{after}");
            assert_ne!(crashed.status.code(), Some(SKIPPED), "{point}#{after}");
            let run = skip(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
            check(&run, &out, &files, &archive);
        }
    }
}

/// A solid 7z block decodes only in order. The files before the damage come
/// out whole, the one it is in is saved as far as it decoded, and the files
/// after it in that block are lost with it and listed so. The other blocks
/// are untouched by it.
#[test]
fn a_damaged_solid_block_loses_what_follows_the_damage() {
    let build = |dir: &Path| {
        let files = sample_files();
        let archive = sevenz_of(dir, "game.7z", &files, true);
        let (start, len) = *sevenz_blocks(&archive)
            .iter()
            .max_by_key(|(_, len)| *len)
            .unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        bytes[start + len / 2] ^= 0x55;
        fs::write(&archive, bytes).unwrap();
        (archive, files)
    };
    // `sevenz_of` puts the files into three blocks in name order, and the
    // large file is in the one that is damaged.
    let all: Vec<String> = sample_files()
        .iter()
        .filter(|(_, data)| !data.is_empty())
        .map(|(name, _)| name.clone())
        .collect();
    let per_block = sample_files().len().div_ceil(3);
    let names: Vec<String> = sample_files().keys().cloned().collect();
    let block: Vec<&String> = names
        .chunks(per_block)
        .find(|c| c.iter().any(|n| n == BIG))
        .unwrap()
        .iter()
        .filter(|n| all.contains(n))
        .collect();
    let at = block.iter().position(|n| *n == BIG).unwrap();
    let (before, after) = (&block[..at], &block[at + 1..]);
    assert!(!before.is_empty() && !after.is_empty());

    let check = |run: &Output, out: &Path, files: &Files, archive: &Path| {
        let said = text(run);
        assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
        // The damage lies halfway into the block, in the large file, whose
        // beginning decoded before it.
        let saved = fs::read(damaged_file(out, BIG)).unwrap();
        let original = &files[BIG];
        assert!(saved.len() > 1_000_000 && saved.len() <= original.len());
        assert_eq!(&saved[..1_000_000], &original[..1_000_000]);
        assert!(saved != *original);
        let mut damaged: Vec<(&str, Option<&[u8]>)> = vec![(BIG, Some(&saved))];
        for name in after {
            damaged.push((name.as_str(), None));
            assert!(
                said.contains(&format!("{name}: nothing saved of")),
                "{name}: {said}"
            );
        }
        assert!(said.contains("follows a damaged entry in the same solid block"));
        assert!(
            said.contains(&format!("{} entries are damaged", after.len() + 1)),
            "{said}"
        );
        assert_saved(out, files, &damaged);
        assert_consumed(archive);
    };

    let tmp = TempDir::new().unwrap();
    let (archive, files) = build(tmp.path());
    let out = tmp.path().join("out");
    let stopped = extract(&archive, &out, &[]);
    assert_eq!(stopped.status.code(), Some(1), "{}", text(&stopped));
    assert!(text(&stopped).contains("--skip-damaged"));
    let run = skip(&archive, &out, &[]);
    check(&run, &out, &files, &archive);

    for point in ["after-extract", "after-journal"] {
        for after in 0..4 {
            let tmp = TempDir::new().unwrap();
            let (archive, files) = build(tmp.path());
            let out = tmp.path().join("out");
            let crashed = skip(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after.to_string()),
                ],
            );
            assert!(!crashed.status.success(), "{point}#{after}");
            assert_ne!(crashed.status.code(), Some(SKIPPED), "{point}#{after}");
            let run = skip(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
            check(&run, &out, &files, &archive);
        }
    }

    // Kept, the archive is byte for byte what it was.
    let tmp = TempDir::new().unwrap();
    let (archive, files) = build(tmp.path());
    let out = tmp.path().join("out");
    let before_bytes = fs::read(&archive).unwrap();
    let run = extract_with(&archive, &out, &["--keep-archive", "--skip-damaged"], &[]);
    assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), before_bytes);
    for name in before {
        assert_eq!(
            &fs::read(out.join(name.as_str())).unwrap(),
            &files[name.as_str()]
        );
    }
    assert!(damaged_file(&out, BIG).exists());
}

/// `--only` extracts a selection while the archive is kept. In a solid
/// block, an entry left out that is damaged still takes the selected ones
/// after it with it; the ones before it come out.
#[test]
fn a_selection_loses_what_follows_damage_in_its_block() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = sevenz_of(tmp.path(), "game.7z", &files, true);
    let (start, len) = *sevenz_blocks(&archive)
        .iter()
        .max_by_key(|(_, len)| *len)
        .unwrap();
    let mut bytes = fs::read(&archive).unwrap();
    bytes[start + len / 2] ^= 0x55;
    fs::write(&archive, &bytes).unwrap();
    let out = tmp.path().join("out");
    // One before the damaged file in its block, one after it, one in
    // another block. The damaged file itself is not selected.
    let (ahead, behind, apart) = (
        "game/config/settings.ini",
        "game/data/small.pak",
        "game/many/file39.txt",
    );
    let run = extract_with(
        &archive,
        &out,
        &[
            "--skip-damaged",
            "--only",
            ahead,
            "--only",
            behind,
            "--only",
            apart,
        ],
        &[],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(
        said.contains(&format!("{behind}: nothing saved of")),
        "{said}"
    );
    assert!(!said.contains(&format!("{BIG}:")), "{said}");
    assert_eq!(fs::read(out.join(ahead)).unwrap(), files[ahead]);
    assert_eq!(fs::read(out.join(apart)).unwrap(), files[apart]);
    assert_eq!(tree(&out), [ahead, apart]);
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

/// A local header that no longer reads as one is damage to the archive's
/// structure, not to an entry's data: it is refused when the archive is
/// opened, flag or not, with nothing touched.
#[test]
fn an_unreadable_local_header_is_refused_before_anything_is_touched() {
    let tmp = TempDir::new().unwrap();
    let files = zip_files();
    let mut zip = zip_bytes(&files);
    let name = "game/many/file05.txt";
    let (data, _) = data_of(&zip, name);
    // The local header lies right before the data: 30 bytes, then the name.
    let header = data - name.len() - 30;
    assert_eq!(&zip[header..header + 4], b"PK\x03\x04");
    zip[header..header + 4].copy_from_slice(b"XXXX");
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");

    for flags in [&[][..], &["--skip-damaged"][..]] {
        let run = extract_with(&archive, &out, flags, &[]);
        assert_eq!(run.status.code(), Some(1), "{}", text(&run));
        assert_eq!(fs::read(&archive).unwrap(), zip);
        assert!(!out.exists());
        assert_no_side_files(&archive);
    }
}

/// A drive or a cable that returns a wrong byte for one read fails a
/// checksum exactly as damage does. An entry is taken for damaged only if it
/// fails again when it is read again, so such a misread costs nothing: the
/// run stops with nothing saved as damaged, and the archive, which is whole,
/// extracts in full afterwards.
#[test]
fn an_entry_that_decodes_when_read_again_is_not_damaged() {
    let tmp = TempDir::new().unwrap();
    let files = zip_files();
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let (start, len) = data_of(&zip, STORED);
    let misread = (start + len / 2).to_string();

    let run = skip(&archive, &out, &[("HATCHZIP_MISREAD_ONCE", &misread)]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("decoded without a fault when it was read again")
            && said.contains("Nothing was saved as damaged"),
        "{said}"
    );
    assert!(!tree(&out).iter().any(|n| n.ends_with(".damaged")));
    assert!(!out.join(STORED).exists());
    // Nothing of the batch was committed, so the archive is as it was.
    assert_eq!(fs::read(&archive).unwrap(), zip);

    let run = skip(&archive, &out, &[]);
    assert_ok(&run);
    assert_saved(&out, &files, &[]);
    assert_consumed(&archive);
}

/// The same for an entry streamed while its archive bytes are freed: it is
/// decoded again from its last resume point, and when that goes well it is
/// extracted like any other, in the same run.
#[test]
fn a_streamed_entry_that_decodes_when_read_again_is_extracted() {
    let tmp = TempDir::new().unwrap();
    let files = zip_files_of(9_000_000, 11_000_000);
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    // Near the end of the deflated entry, past its last resume point, and
    // far from the end of the archive, which is read when it is opened.
    let (start, len) = data_of(&zip, DEFLATED);
    let misread = (start + len - 200_000).to_string();

    let run = skip(
        &archive,
        &out,
        &[
            ("HATCHZIP_STREAM_STEP", STEP),
            ("HATCHZIP_MISREAD_ONCE", &misread),
        ],
    );
    assert_ok(&run);
    assert_saved(&out, &files, &[]);
    assert_consumed(&archive);

    // Without the flag the misread stops the run, as it always has, and the
    // next run, which reads the byte as it is, completes.
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("again");
    let env = [
        ("HATCHZIP_STREAM_STEP", STEP),
        ("HATCHZIP_MISREAD_ONCE", &*misread),
    ];
    let run = extract(&archive, &out, &env);
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    assert!(text(&run).contains(DEFLATED), "{}", text(&run));
    assert_ok(&extract(&archive, &out, &[("HATCHZIP_STREAM_STEP", STEP)]));
    assert_saved(&out, &files, &[]);
}
