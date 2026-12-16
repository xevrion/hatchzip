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
use serde_json::{Value, json};
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

/// The status of a run that went past damaged entries.
const SKIPPED: i32 = 6;

/// The list such a run leaves in the output folder.
const LIST: &str = "hatchzip-damaged-entries.txt";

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

/// A folder for a test's archive, in the build folder rather than the
/// system's temporary one. Going past damage needs the second decoding to
/// read past the system's cache, which HatchZip refuses to count on where a
/// developer's or a container's `/tmp` is an overlay or FUSE mount; the
/// build folder is on the disk the checkout is on.
fn scratch() -> TempDir {
    TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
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
/// exactly the bytes given (or not at all, for `None`), the list of them is
/// there if there are any and names each with what was saved, and nothing
/// else is in `out`.
fn assert_saved(out: &Path, files: &Files, damaged: &[(&str, Option<&[u8]>)]) {
    let mut lists = Vec::new();
    if !damaged.is_empty() {
        let list = fs::read_to_string(out.join(LIST))
            .unwrap()
            .replace('\\', "/");
        for (name, saved) in damaged {
            let line = match saved {
                Some(bytes) if !bytes.is_empty() => {
                    format!("bytes saved as {name}.damaged (")
                }
                _ => format!("{name}: nothing saved of {} bytes (", files[*name].len()),
            };
            assert!(list.contains(&line), "{line} is not in the list:\n{list}");
            assert!(list.contains(&format!("\n{name}: ")), "{list}");
        }
        assert_eq!(list.lines().skip(4).count(), damaged.len(), "{list}");
        lists.push(LIST);
    }
    assert_files(out, files, damaged, &lists);
}

/// [`assert_saved`] without looking into the list: `also` names what else
/// is in `out`.
fn assert_files(out: &Path, files: &Files, damaged: &[(&str, Option<&[u8]>)], also: &[&str]) {
    let mut expected: Vec<String> = also.iter().map(|n| n.to_string()).collect();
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

#[test]
fn large_deflated_worker_resumes_with_and_without_skip_damaged() {
    let mut files = Files::new();
    files.insert(DEFLATED.into(), noise(1_200_000, 4));
    let zip = zip_bytes(&files);
    assert!(data_of(&zip, DEFLATED).1 >= 512 * 1024);
    for flags in [&[][..], &["--skip-damaged"][..]] {
        for crash in [false, true] {
            let tmp = scratch();
            let archive = tmp.path().join("game.zip");
            let out = tmp.path().join("out");
            fs::write(&archive, &zip).unwrap();
            if crash {
                let run = extract_with(
                    &archive,
                    &out,
                    flags,
                    &[("HATCHZIP_CRASH_AT", "after-extract")],
                );
                assert!(aborted(&run), "{}", text(&run));
            }
            assert_ok(&extract_with(&archive, &out, flags, &[]));
            assert_saved(&out, &files, &[]);
            assert_consumed(&archive);
        }
    }
}

fn zip_files() -> Files {
    zip_files_of(200_000, 400_000)
}

/// With a stored and a deflated entry of the sizes given.
fn zip_files_of(stored: usize, deflated: usize) -> Files {
    let mut files = Files::new();
    files.insert("game/a-start.txt".into(), b"start\n".repeat(300));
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
    // Raw, so an encrypted entry needs no password.
    let index = archive.index_for_name(name).unwrap();
    let entry = archive.by_index_raw(index).unwrap();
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
    let tmp = scratch();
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
        // One failed decoding is not called damage: the message says what
        // a second one at the same entry would show.
        assert!(
            said.contains("if it stops at this entry again, the entry is damaged in the archive"),
            "{said}"
        );
        assert!(!said.contains("This entry is damaged"), "{said}");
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

/// A batch that fills the disk, or whose journal the disk cannot hold, is
/// taken back with the `.damaged` files it saved and the damage it found,
/// and the entries go one at a time to the same result (#424).
#[test]
fn a_damaged_batch_taken_back_for_space_ends_the_same() {
    for knob in ["HATCHZIP_FULL_ABOVE", "HATCHZIP_JOURNAL_FULL_ABOVE"] {
        let case = damaged_zip();
        let run = skip(&case.archive, &case.out, &[(knob, "1")]);
        assert_summary(&run, &case);
        assert_saved(&case.out, &case.files, &case.damaged());
        assert_consumed(&case.archive);
    }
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
    // A ZIP has no solid blocks, so nothing is said of them.
    assert!(!said.contains("solid block"), "{said}");
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert!(!case.out.exists());

    // An archive with solid blocks: what is asked for includes that the
    // files after data that cannot be decoded are lost with nothing saved.
    let tmp = scratch();
    let archive = damaged_fixture(tmp.path(), "solid-lzma2.7z", at::LZMA2_D, at::NO_CHUNK);
    let out = tmp.path().join("out");
    let solid_before = fs::read(&archive).unwrap();
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let solid_args = ["extract", a, "-o", o, "--keep-free", "0", "--skip-damaged"];
    let run = hatchzip(&solid_args, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("pass --yes to confirm")
            && said.contains(
                "In a solid block the files after data that cannot be decoded are lost with \
                 nothing saved"
            ),
        "{said}"
    );
    assert_eq!(fs::read(&archive).unwrap(), solid_before);
    let stopped = extract(&archive, &out, &[]);
    assert_eq!(stopped.status.code(), Some(1));
    let run = hatchzip(&solid_args, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("pass --yes to confirm")
            && said.contains(
                "in a solid block the files after data that cannot be decoded are lost with \
                 nothing saved"
            ),
        "{said}"
    );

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

/// A run that was allowed to go past damage, killed once a damaged entry
/// was committed, then resumed without the flag: it stops at the next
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
    // Decoded a second time whole, not from a resume point.
    assert_eq!(damaged[0]["reread_from_byte"], 0);

    let refused = hatchzip(
        &[
            "check",
            case.archive.to_str().unwrap(),
            "--json",
            "--keep-archive",
        ],
        &[],
    );
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    let doc: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let result = doc.get("archives").unwrap().get(0).unwrap();
    assert_eq!(result.get("state"), Some(&json!("resuming")), "{doc}");
    let error = result.get("error").and_then(Value::as_str).unwrap();
    assert!(error.contains("it cannot be kept"), "{doc}");
    assert_eq!(result.get("space_plan"), Some(&Value::Null), "{doc}");
    let damaged = result
        .get("damaged_entries")
        .and_then(Value::as_array)
        .expect("damage list");
    assert_eq!(damaged.len(), 1, "{doc}");
    assert_eq!(damaged[0].get("path"), Some(&json!(STORED)), "{doc}");
    assert_eq!(
        damaged[0].get("saved_bytes"),
        Some(&json!(200_000)),
        "{doc}"
    );
    assert_eq!(damaged[0].get("reason"), Some(&json!("checksum")), "{doc}");

    let one_at_a_time = [("HATCHZIP_BATCH_ENTRIES", "1")];
    let run = extract(&case.archive, &case.out, &one_at_a_time);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains(DEFLATED) && said.contains("--skip-damaged"),
        "{said}"
    );
    assert!(
        said.contains("An earlier run of this extraction went past 1 damaged entry"),
        "{said}"
    );
    assert!(!damaged_file(&case.out, DEFLATED).exists());
    assert!(case.archive.exists());

    let run = skip(&case.archive, &case.out, &one_at_a_time);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
}

#[test]
fn check_json_reports_empty_damage_list_when_resume_planning_fails() {
    let tmp = scratch();
    let archive = zip_of(tmp.path(), "clean.zip", &zip_files());
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success(), "{}", text(&crashed));
    assert!(side_files(&archive)[0].exists());

    // The journal can still be read, but its destination is now a file.
    fs::rename(&out, tmp.path().join("moved-out")).unwrap();
    fs::write(&out, b"not a folder").unwrap();
    let refused = hatchzip(&["check", archive.to_str().unwrap(), "--json"], &[]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    let doc: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let result = doc.get("archives").unwrap().get(0).unwrap();
    assert_eq!(result.get("state"), Some(&json!("resuming")), "{doc}");
    let error = result.get("error").and_then(Value::as_str).unwrap();
    assert!(error.contains("is a file, not a folder"), "{doc}");
    assert_eq!(result.get("space_plan"), Some(&Value::Null), "{doc}");
    assert_eq!(result.get("damaged_entries"), Some(&json!([])), "{doc}");
}

/// A fresh archive's JSON has no damaged entries to report.
#[test]
fn check_json_has_no_damaged_entries_for_a_fresh_archive() {
    let case = damaged_zip();
    let json = hatchzip(&["check", case.archive.to_str().unwrap(), "--json"], &[]);
    let doc: Value = serde_json::from_slice(&json.stdout).unwrap();
    let result = doc.get("archives").unwrap().get(0).unwrap();
    assert_eq!(result.get("state"), Some(&json!("fresh")), "{doc}");
    assert_eq!(result.get("damaged_entries"), Some(&Value::Null), "{doc}");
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
        let list = case.out.join(LIST);
        if committed {
            assert!(said.contains("went past 1 damaged entry"), "{said}");
            assert!(said.contains("It is not in the restored archive"), "{said}");
            assert!(said.contains(&format!("{STORED}.damaged")), "{said}");
            assert!(!listed.contains(STORED), "{listed}");
            assert_eq!(
                fs::read(damaged_file(&case.out, STORED)).unwrap(),
                case.stored
            );
            // The journal that recorded it is gone, so the list is left.
            let listed = fs::read_to_string(&list).unwrap().replace('\\', "/");
            assert!(listed.contains(&format!("\n{STORED}: all ")), "{listed}");
            assert!(said.contains(LIST), "{said}");
        } else {
            assert!(!said.contains("damaged"), "{said}");
            assert!(listed.contains(STORED), "{listed}");
            assert!(!damaged_file(&case.out, STORED).exists());
            assert!(!list.exists());
        }
        // What was restored extracts again, to the same end.
        let list_before = fs::read(&list).ok();
        let run = skip(&case.archive, &case.out, &[]);
        assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
        if committed {
            // The stored entry is no longer in the restored archive, so this
            // extraction lists the other one only, and under another name:
            // the list that is there is never replaced.
            assert_eq!(fs::read(&list).ok(), list_before);
            let second = case.out.join("hatchzip-damaged-entries-2.txt");
            let listed = fs::read_to_string(&second).unwrap().replace('\\', "/");
            assert!(listed.contains(&format!("\n{DEFLATED}: ")), "{listed}");
            assert!(!listed.contains(STORED), "{listed}");
            assert!(text(&run).contains("hatchzip-damaged-entries-2.txt"));
            let lists = [LIST, "hatchzip-damaged-entries-2.txt"];
            assert_files(&case.out, &case.files, &case.damaged(), &lists);
        } else {
            assert_saved(&case.out, &case.files, &case.damaged());
        }
    }
}

/// Restoring an extraction that keeps the archive discards its progress
/// and leaves the archive as it always was, so the damaged entries the run
/// went past are still in it, and the message says that and not that they
/// are missing from it.
#[test]
fn restore_of_a_kept_archive_says_it_still_holds_the_damaged_entries() {
    let case = damaged_zip();
    let before = fs::read(&case.archive).unwrap();
    let names: Vec<&String> = case.files.keys().collect();
    let past_stored = names.iter().rev().position(|n| *n == STORED).unwrap() + 1;
    let crashed = extract_with(
        &case.archive,
        &case.out,
        &["--keep-archive", "--skip-damaged"],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", &(past_stored - 1).to_string()),
        ],
    );
    assert!(!crashed.status.success());
    assert!(damaged_file(&case.out, STORED).exists());

    let restored = hatchzip(&["restore", case.archive.to_str().unwrap()], &[]);
    let said = text(&restored);
    assert_ok(&restored);
    assert!(said.contains("went past 1 damaged entry"), "{said}");
    assert!(
        said.contains("The archive was kept and still holds it as it was"),
        "{said}"
    );
    assert!(!said.contains("not in the restored archive"), "{said}");
    assert_eq!(fs::read(&case.archive).unwrap(), before);
    assert_no_side_files(&case.archive);
    assert_eq!(
        fs::read(damaged_file(&case.out, STORED)).unwrap(),
        case.stored
    );
    let list = fs::read_to_string(case.out.join(LIST)).unwrap();
    assert!(
        list.contains("The archive was kept and still holds every one of them"),
        "{list}"
    );
}

/// `--verify-first` finds the damage before anything is cut. With the flag
/// it is listed before the run starts, which then goes past it. Damage the
/// run would stop at is refused there, with the archive untouched.
#[test]
fn verify_lists_the_damage_and_goes_on() {
    let case = damaged_zip();
    let run = extract_with(
        &case.archive,
        &case.out,
        &["--verify-first", "--skip-damaged"],
        &[],
    );
    let said = text(&run);
    assert!(said.contains("Damage found before extracting"), "{said}");
    assert!(said.contains("2 entries do not verify"), "{said}");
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
    let tmp = scratch();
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
    let tmp = scratch();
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

    // An archive that holds the name of the list, in any case.
    let tmp = scratch();
    let mut files = zip_files();
    files.insert("Hatchzip-Damaged-Entries.txt".into(), b"an entry".to_vec());
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let run = skip(&archive, &out, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains(LIST) && said.contains("cannot be saved in this extraction"),
        "{said}"
    );
    assert_eq!(fs::read(&archive).unwrap(), zip);
    assert!(!out.exists());
    assert_no_side_files(&archive);
    assert_ok(&extract(&archive, &out, &[]));
}

/// A file that is already at the name of the list is never replaced: the
/// list goes under the next free name with a number, and the summary says
/// which.
#[test]
fn the_list_never_replaces_a_file() {
    let case = damaged_zip();
    fs::create_dir_all(&case.out).unwrap();
    fs::write(case.out.join(LIST), b"someone else's notes").unwrap();
    let run = skip(&case.archive, &case.out, &[]);
    assert_summary(&run, &case);
    assert_eq!(
        fs::read(case.out.join(LIST)).unwrap(),
        b"someone else's notes"
    );
    let second = "hatchzip-damaged-entries-2.txt";
    let list = fs::read_to_string(case.out.join(second))
        .unwrap()
        .replace('\\', "/");
    assert!(list.contains(&format!("\n{STORED}: all ")), "{list}");
    assert!(list.contains(&format!("\n{DEFLATED}: ")), "{list}");
    assert!(
        list.contains("removed from the archive with the rest"),
        "{list}"
    );
    assert!(text(&run).contains(second), "{}", text(&run));
    assert_files(&case.out, &case.files, &case.damaged(), &[LIST, second]);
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
    // The two are never given together, whether or not anything is there
    // to replace.
    for with in ["--replace", "--skip-existing"] {
        let run = extract_with(&case.archive, &case.out, &[with, "--skip-damaged"], &[]);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(2), "{said}");
        assert!(
            said.contains("cannot be used with") && said.contains("--skip-damaged"),
            "{said}"
        );
        assert_eq!(fs::read(&case.archive).unwrap(), before);
        assert_eq!(fs::read(&existing).unwrap(), b"already here");
        assert_no_side_files(&case.archive);
    }
    // Nor is the flag taken by a run that was started replacing files and
    // stopped at damage.
    let stopped = extract_with(&case.archive, &case.out, &["--replace"], &[]);
    assert_eq!(stopped.status.code(), Some(1), "{}", text(&stopped));
    let left = fs::read(&case.archive).unwrap();
    let run = skip(&case.archive, &case.out, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(said.contains("replaces existing files"), "{said}");
    assert_eq!(fs::read(&case.archive).unwrap(), left);
    assert!(!tree(&case.out).iter().any(|n| n.ends_with(".damaged")));

    // A compressed tar.
    let tmp = scratch();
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

    let tmp = scratch();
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
    let tmp = scratch();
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
        // Part of the entry is out and its archive data released, so the
        // message does not offer a restore, which is refused at this point.
        assert!(
            said.contains("`hatchzip restore` cannot give the archive back at this point"),
            "{said}"
        );
        assert!(!said.contains("To stop instead, run"), "{said}");
        let left = fs::read(&case.archive).unwrap();
        let restore = hatchzip(&["restore", case.archive.to_str().unwrap()], &[]);
        assert_eq!(restore.status.code(), Some(1), "{}", text(&restore));
        assert!(
            text(&restore).contains("already be released"),
            "{}",
            text(&restore)
        );
        assert!(fs::read(&case.archive).unwrap() == left);
    }
    // The flag then takes it from the resume point the journal holds.
    let run = skip(&case.archive, &case.out, &streamed);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
    // The stored entry decoded to its end both times, from its last resume
    // point the second time: the wrong byte lies before that, in data that
    // was released, and the line says how far the second decoding reached.
    let said = text(&run);
    let line = format!(
        "{STORED}: all 9000000 bytes saved as {STORED}.damaged (the data does not match its \
         checksum, so part of it is wrong; only what follows byte "
    );
    let (_, rest) = said.split_once(&line).unwrap_or_else(|| panic!("{said}"));
    let (from, rest) = rest.split_once(' ').unwrap();
    let from: usize = from.parse().unwrap();
    // The wrong byte is in the middle of the entry, and the last resume
    // point before its end is well past that.
    assert!(from > 4_500_000 && from < 9_000_000, "{from}: {said}");
    assert!(
        rest.starts_with("of it was decoded a second time"),
        "{said}"
    );

    let case = streamed_zip();
    let run = skip(&case.archive, &case.out, &streamed);
    assert_summary(&run, &case);
    assert_saved(&case.out, &case.files, &case.damaged());
    assert_consumed(&case.archive);
}

/// What is saved of a damaged entry is read back before the entry is cut
/// from the archive, like every file a run writes: a `.damaged` file that
/// another program changed or removed in the meantime stops the run with
/// nothing recorded, and the entry, which is still in the archive, is saved
/// again by the next run.
#[test]
fn a_damaged_file_is_read_back_before_its_entry_is_cut() {
    let saved = format!("{STORED}.damaged");
    let one_at_a_time = ("HATCHZIP_BATCH_ENTRIES", "1");
    for (how, says, keep) in [
        ("REPLACE", "does not read back as it was written", false),
        ("REMOVE", "disappeared", false),
        // A kept archive is not read back, and still looks at the file.
        (
            "REMOVE",
            "disappeared or changed before it was recorded",
            true,
        ),
    ] {
        let case = damaged_zip();
        let knob = format!("HATCHZIP_{how}_AFTER_EXTRACT");
        let mut flags = vec!["--skip-damaged"];
        if keep {
            flags.push("--keep-archive");
        }
        let env = [one_at_a_time, (knob.as_str(), saved.as_str())];
        let run = extract_with(&case.archive, &case.out, &flags, &env);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(1), "{how}: {said}");
        assert!(
            said.contains(STORED) && said.contains(says),
            "{how}: {said}"
        );
        // Named as the file it is on disk.
        if !keep {
            assert!(said.contains(&format!("'{saved}'")), "{how}: {said}");
        }
        // Nothing is recorded of it, and the archive still ends past its
        // data.
        let json = hatchzip(&["check", case.archive.to_str().unwrap(), "--json"], &[]);
        let doc: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        let recorded = doc["archives"][0]["damaged_entries"].as_array().unwrap();
        assert!(recorded.is_empty(), "{how}: {doc}");
        let (start, len) = data_of(&zip_bytes(&case.files), STORED);
        assert!(fs::metadata(&case.archive).unwrap().len() >= (start + len) as u64);

        let run = extract_with(&case.archive, &case.out, &flags, &[one_at_a_time]);
        assert_summary(&run, &case);
        assert_saved(&case.out, &case.files, &case.damaged());
    }

    // The last stretch of an entry that was streamed, which is all of it
    // the archive still holds.
    let case = streamed_zip();
    let saved = format!("{DEFLATED}.damaged");
    let streamed = ("HATCHZIP_STREAM_STEP", STEP);
    let env = [streamed, ("HATCHZIP_REPLACE_AFTER_EXTRACT", saved.as_str())];
    let run = skip(&case.archive, &case.out, &env);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains(&format!("'{saved}' does not read back as it was written")),
        "{said}"
    );
    let json = hatchzip(&["check", case.archive.to_str().unwrap(), "--json"], &[]);
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let recorded = doc["archives"][0]["damaged_entries"].as_array().unwrap();
    assert!(
        recorded.iter().all(|d| d["path"] != DEFLATED),
        "the deflated entry is not recorded: {doc}"
    );
    let run = skip(&case.archive, &case.out, &[streamed]);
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
        assert!(
            said.contains(
                "Its data was removed from the archive with the rest, so the .damaged file is \
                 all that is left of it."
            ),
            "{said}"
        );
        let saved = fs::read(damaged_file(out, BIG)).unwrap();
        let original = &files[BIG];
        assert_eq!(saved.len(), original.len());
        let differ = saved.iter().zip(original).filter(|(a, b)| a != b).count();
        assert_eq!(differ, 1, "one byte of the file was flipped");
        // A block of one file is checked by the decoder as a whole, which
        // hands out every byte of it before it says so.
        assert!(said.contains(&format!(
            "{BIG}: all 3000000 bytes saved as {BIG}.damaged (the data does not match its \
             checksum"
        )));
        // Empty files and folders have no data, and come out as always.
        assert!(out.join(EMPTY_DIR).is_dir());
        assert_saved(out, files, &[(BIG, Some(&saved))]);
        assert_consumed(archive);
    };

    let tmp = scratch();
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
            let tmp = scratch();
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

/// A file in a solid 7z block that decodes to its end but fails its checksum
/// does not end the block: the decoder never faulted, so every file after
/// it is decoded and judged by its own checksum. The large file here does
/// not compress, so a flipped byte of the block is a flipped byte of it.
#[test]
fn a_solid_block_goes_on_past_a_file_that_fails_its_checksum() {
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
    // large file is in the one that is damaged, with files after it.
    let names: Vec<String> = sample_files().keys().cloned().collect();
    let block = names
        .chunks(names.len().div_ceil(3))
        .find(|c| c.iter().any(|n| n == BIG))
        .unwrap();
    let at = block.iter().position(|n| n == BIG).unwrap();
    assert!(
        at > 0
            && block[at + 1..]
                .iter()
                .any(|n| !sample_files()[n].is_empty())
    );

    let check = |run: &Output, out: &Path, files: &Files, archive: &Path| {
        let said = text(run);
        assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
        // All of the large file came out, with the one byte that is wrong.
        let saved = fs::read(damaged_file(out, BIG)).unwrap();
        let original = &files[BIG];
        assert_eq!(saved.len(), original.len());
        let differ = saved.iter().zip(original).filter(|(a, b)| a != b).count();
        assert_eq!(differ, 1, "one byte of the file was flipped");
        assert!(
            said.contains("1 entry is damaged in the archive and was not extracted whole"),
            "{said}"
        );
        assert!(said.contains(&format!("{BIG}: all 3000000 bytes saved as {BIG}.damaged")));
        assert!(said.contains("does not match its checksum"), "{said}");
        assert!(!said.contains("nothing saved of"), "{said}");
        // Every other file, the ones after it in its block included, is
        // there byte for byte.
        assert_saved(out, files, &[(BIG, Some(&saved))]);
        assert_consumed(archive);
    };

    let tmp = scratch();
    let (archive, files) = build(tmp.path());
    let out = tmp.path().join("out");
    let stopped = extract(&archive, &out, &[]);
    assert_eq!(stopped.status.code(), Some(1), "{}", text(&stopped));
    assert!(text(&stopped).contains("--skip-damaged"));
    let run = skip(&archive, &out, &[]);
    check(&run, &out, &files, &archive);

    for point in ["after-extract", "after-journal"] {
        for after in 0..4 {
            let tmp = scratch();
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
    let tmp = scratch();
    let (archive, files) = build(tmp.path());
    let out = tmp.path().join("out");
    let before_bytes = fs::read(&archive).unwrap();
    let run = extract_with(&archive, &out, &["--keep-archive", "--skip-damaged"], &[]);
    assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
    assert_eq!(fs::read(&archive).unwrap(), before_bytes);
    let saved = fs::read(damaged_file(&out, BIG)).unwrap();
    assert_saved(&out, &files, &[(BIG, Some(&saved))]);
}

/// `--only` extracts a selection while the archive is kept. An entry left
/// out of it that fails its checksum costs the selection nothing, in its
/// own solid block either: the block is decoded on, the selected entries
/// after it come out whole, and since nothing selected is missing the run
/// ends as any other.
#[test]
fn a_selection_is_not_touched_by_a_checksum_failure_outside_it() {
    let tmp = scratch();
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
    assert_ok(&run);
    assert!(!said.contains(&format!("{BIG}:")), "{said}");
    for name in [ahead, behind, apart] {
        assert_eq!(fs::read(out.join(name)).unwrap(), files[name], "{name}");
    }
    assert_eq!(tree(&out), [ahead, behind, apart]);
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

/// A 7z archive made by the real 7-Zip (`crates/core/src/archive/fixtures/7z`),
/// copied so the file in the repository is never the one opened, with the
/// byte at `at` changed by `xor`.
fn damaged_fixture(dir: &Path, name: &str, at: usize, xor: u8) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/src/archive/fixtures/7z")
        .join(name);
    let mut bytes = fs::read(from).unwrap();
    bytes[at] ^= xor;
    let archive = dir.join(name);
    fs::write(&archive, bytes).unwrap();
    archive
}

/// `noise` of the fixtures' `generate.py`.
fn fixture_noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..len)
        .map(|_| {
            x = (x * 1_103_515_245 + 12_345) & 0x7FFF_FFFF;
            (x >> 16) as u8
        })
        .collect()
}

/// `text` of the fixtures' `generate.py`.
fn fixture_text(len: usize, seed: u64) -> Vec<u8> {
    let words: Vec<String> = (0..32)
        .map(|i| {
            let word = fixture_noise(2 + i % 5, 1000 + i as u64);
            word.iter().map(|b| format!("{b:02x}")).collect()
        })
        .collect();
    let (mut x, mut out, mut line) = (seed, Vec::new(), 0);
    while out.len() < len {
        let mut picked = Vec::new();
        for _ in 0..3 {
            x = (x * 1_103_515_245 + 12_345) & 0x7FFF_FFFF;
            picked.push(words[(x >> 16) as usize % words.len()].as_str());
        }
        let picked = picked.join(" ");
        out.extend(format!("{line:06} {picked} loads the level and its textures\n").bytes());
        line += 1;
    }
    out.truncate(len);
    out
}

/// What `solid-lzma2.7z` and `solid-copy.7z` hold: six files in one solid
/// block, in this order, random ones between text.
fn solid_files() -> Files {
    let mut files = Files::new();
    files.insert("game/a.bin".into(), fixture_noise(3_000, 11));
    files.insert("game/b.bin".into(), fixture_noise(12_000, 12));
    files.insert("game/c.txt".into(), fixture_text(10_000, 13));
    files.insert("game/d.txt".into(), fixture_text(14_000, 14));
    files.insert("game/e.bin".into(), fixture_noise(2_000, 15));
    files.insert("game/f.txt".into(), fixture_text(8_000, 16));
    files
}

/// Where the damage goes in the fixtures, as offsets into the archive.
/// Their README says what lies at each.
mod at {
    /// `solid-lzma2.7z`: byte 1,596 of `b.bin`, inside a chunk that is
    /// stored, so only that byte of the output changes.
    pub const LZMA2_B: usize = 4_634;
    /// `solid-lzma2.7z`: the control byte of the chunk that begins 7,768
    /// bytes into `d.txt`. Changed by `NO_CHUNK` it is no chunk at all.
    pub const LZMA2_D: usize = 18_320;
    /// `solid-lzma2.7z`: the control byte of the last chunk, which begins
    /// 4,056 bytes into `f.txt`, the last file.
    pub const LZMA2_F: usize = 22_267;
    pub const NO_CHUNK: u8 = 0xE3;
    /// `solid-copy.7z`: byte 500 of `b.bin` and byte 100 of `f.txt`. The
    /// block is stored from byte 32 on.
    pub const COPY_B: usize = 32 + 3_000 + 500;
    pub const COPY_F: usize = 32 + 41_000 + 100;
    /// The last byte of the packed stream, the end marker of an LZMA2 one,
    /// in `solid-lzma2.7z`, `one-file.7z` and `solid-deflate.7z`.
    pub const LZMA2_END: usize = 32 + 22_943 - 1;
    pub const ONE_FILE_END: usize = 32 + 3_466 - 1;
    pub const DEFLATE_END: usize = 32 + 21_477 - 1;
}

/// The fixtures hold what the tests below compare with.
#[test]
fn the_solid_fixtures_extract_whole_when_nothing_is_damaged() {
    for name in ["solid-lzma2.7z", "solid-copy.7z"] {
        let tmp = scratch();
        let archive = damaged_fixture(tmp.path(), name, 0, 0);
        let out = tmp.path().join("out");
        let run = skip(&archive, &out, &[]);
        assert_ok(&run);
        assert_saved(&out, &solid_files(), &[]);
        assert_consumed(&archive);
    }
}

/// Archives from the real 7-Zip with one file of a solid block failing its
/// checksum and nothing else wrong: in the middle of an LZMA2 block, in the
/// middle of a stored block, and in the last file of one. `7zz x` gives
/// every other file whole and this one with its wrong byte, and so does the
/// run: the file is saved whole as `.damaged`, all the others byte for byte.
#[test]
fn a_checksum_failure_in_a_7zip_solid_block_costs_that_file_only() {
    for (fixture, at, name, byte) in [
        ("solid-lzma2.7z", at::LZMA2_B, "game/b.bin", 1_596),
        ("solid-copy.7z", at::COPY_B, "game/b.bin", 500),
        ("solid-copy.7z", at::COPY_F, "game/f.txt", 100),
    ] {
        let files = solid_files();
        let mut wrong = files[name].clone();
        wrong[byte] ^= 0x01;
        let what = format!("{fixture} at {at}");

        let tmp = scratch();
        let archive = damaged_fixture(tmp.path(), fixture, at, 0x01);
        let out = tmp.path().join("out");
        let stopped = extract(&archive, &out, &[]);
        let said = text(&stopped);
        assert_eq!(stopped.status.code(), Some(1), "{what}: {said}");
        assert!(
            said.contains(name) && said.contains("--skip-damaged"),
            "{said}"
        );
        assert!(!out.join(name).exists() && !damaged_file(&out, name).exists());

        let run = skip(&archive, &out, &[]);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(SKIPPED), "{what}: {said}");
        assert!(
            said.contains("1 entry is damaged in the archive and was not extracted whole"),
            "{what}: {said}"
        );
        let size = wrong.len();
        assert!(
            said.contains(&format!("{name}: all {size} bytes saved as {name}.damaged")),
            "{what}: {said}"
        );
        assert!(
            said.contains("does not match its checksum"),
            "{what}: {said}"
        );
        assert_saved(&out, &files, &[(name, Some(&wrong))]);
        assert_consumed(&archive);

        // Kept, the archive is byte for byte what it was.
        let tmp = scratch();
        let archive = damaged_fixture(tmp.path(), fixture, at, 0x01);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let run = extract_with(&archive, &out, &["--keep-archive", "--skip-damaged"], &[]);
        assert_eq!(run.status.code(), Some(SKIPPED), "{what}: {}", text(&run));
        assert_saved(&out, &files, &[(name, Some(&wrong))]);
        assert_eq!(fs::read(&archive).unwrap(), before);
    }
}

/// How much of `name` was saved, which has to be the start of the file up
/// to less than a kilobyte before `decodes`, where its data stops decoding:
/// a decoder is asked for a kilobyte at a time, and returns nothing of the
/// read it fails in.
fn saved_up_to(out: &Path, files: &Files, name: &str, decodes: usize) -> Vec<u8> {
    let saved = fs::read(damaged_file(out, name)).unwrap();
    assert!(
        saved.len() <= decodes && saved.len() + 1024 > decodes,
        "{} bytes of {name} saved, with {decodes} that decode",
        saved.len()
    );
    assert!(saved == files[name][..saved.len()], "{name}.damaged");
    saved
}

/// An archive from the real 7-Zip whose solid block stops decoding in its
/// fourth file of six. `7zz x` gives the three before it whole, the start
/// of the fourth and nothing of the last two; so does the run, which says
/// that the two are lost with nothing saved. Killed around its commits too.
#[test]
fn a_7zip_solid_block_ends_where_its_decoder_fails() {
    let files = solid_files();
    let build = |dir: &Path| damaged_fixture(dir, "solid-lzma2.7z", at::LZMA2_D, at::NO_CHUNK);
    let check = |run: &Output, out: &Path, kept: bool| {
        let said = text(run);
        assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
        let saved = saved_up_to(out, &files, "game/d.txt", 7_768);
        assert!(
            said.contains("3 entries are damaged in the archive and were not extracted whole"),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "game/d.txt: {} of 14000 bytes saved as game/d.txt.damaged (its data could \
                 not be decoded past that point)",
                saved.len()
            )),
            "{said}"
        );
        for lost in [
            "game/e.bin: nothing saved of 2000 bytes",
            "game/f.txt: nothing saved of 8000 bytes",
        ] {
            assert!(
                said.contains(&format!(
                    "{lost} (it follows a damaged entry in the same solid block)"
                )),
                "{said}"
            );
        }
        let left = match kept {
            true => "The archive was kept and still holds them as they are",
            false => "nothing is left of the 2 with nothing saved",
        };
        assert!(said.contains(left), "{said}");
        assert_saved(
            out,
            &files,
            &[
                ("game/d.txt", Some(&saved)),
                ("game/e.bin", None),
                ("game/f.txt", None),
            ],
        );
    };

    // Without the flag the run stops in the block. It may be decoded on
    // several threads there, which stop as soon as any of them meets a
    // failure, so the message does not pin the damage on the entry it names.
    // The failure then shows in an earlier entry, at whatever byte of it is
    // being read, and has to read as damage all the same: tried with the
    // core counts of the CI machines and of more than one thread per unit.
    for cores in ["1", "2", "4", "8"] {
        let tmp = scratch();
        let archive = build(tmp.path());
        let out = tmp.path().join("out");
        let stopped = extract(&archive, &out, &[("HATCHZIP_CORES", cores)]);
        let said = text(&stopped);
        assert_eq!(stopped.status.code(), Some(1), "{cores} cores: {said}");
        assert!(
            said.contains("or of one after it in the same solid block")
                && said.contains("--skip-damaged"),
            "{cores} cores: {said}"
        );
        // Nothing of the block is committed or saved as damaged.
        assert!(!tree(&out).iter().any(|n| n.ends_with(".damaged")));
        assert!(!out.join("game/d.txt").exists());
    }
    let tmp = scratch();
    let archive = build(tmp.path());
    let out = tmp.path().join("out");
    let stopped = extract(&archive, &out, &[("HATCHZIP_CORES", "4")]);
    assert_eq!(stopped.status.code(), Some(1), "{}", text(&stopped));
    let run = skip(&archive, &out, &[]);
    check(&run, &out, false);
    assert_consumed(&archive);

    for point in ["after-extract", "after-journal"] {
        for after in 0..2 {
            let tmp = scratch();
            let archive = build(tmp.path());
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
            check(&run, &out, false);
            assert_consumed(&archive);
        }
    }

    // Kept, the archive is byte for byte what it was.
    let tmp = scratch();
    let archive = build(tmp.path());
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let run = extract_with(&archive, &out, &["--keep-archive", "--skip-damaged"], &[]);
    check(&run, &out, true);
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// The same in the last file of the block: there is nothing after it to
/// lose, so it is the one entry listed.
#[test]
fn a_decoder_failure_in_the_last_file_of_a_7zip_block_costs_that_file_only() {
    let files = solid_files();
    let tmp = scratch();
    let archive = damaged_fixture(tmp.path(), "solid-lzma2.7z", at::LZMA2_F, at::NO_CHUNK);
    let out = tmp.path().join("out");
    let run = skip(&archive, &out, &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    let saved = saved_up_to(&out, &files, "game/f.txt", 4_056);
    assert!(
        said.contains("1 entry is damaged in the archive and was not extracted whole"),
        "{said}"
    );
    assert!(!said.contains("nothing saved of"), "{said}");
    assert_saved(&out, &files, &[("game/f.txt", Some(&saved))]);
    assert_consumed(&archive);
}

/// Archives from the real 7-Zip with a byte changed at the end of their
/// stream, where `7zz x` reports a data error for the block yet writes
/// every file whole: in the last bytes of a solid LZMA2 block and of a block
/// of one file, which lzma-rust2 fails in the read that hands out the
/// entry's last bytes, in the end marker of an LZMA2 stream and in the last
/// byte of a solid Deflate block, which fail only once every entry is out.
/// None of it is taken for damage: the run stops as it does on any other
/// error, with nothing cut and nothing saved as `.damaged`, and every file
/// it wrote is whole. Kept or not, the archive is what it was.
#[test]
fn damage_at_the_end_of_a_7zip_stream_stops_the_run_with_nothing_cut() {
    let mut alone = Files::new();
    alone.insert("game/a.txt".into(), fixture_text(30_000, 17));
    for (fixture, at, files) in [
        ("solid-lzma2.7z", at::LZMA2_END - 4, solid_files()),
        ("solid-lzma2.7z", at::LZMA2_END - 1, solid_files()),
        ("solid-lzma2.7z", at::LZMA2_END, solid_files()),
        ("one-file.7z", at::ONE_FILE_END - 3, alone.clone()),
        ("one-file.7z", at::ONE_FILE_END - 1, alone.clone()),
        ("one-file.7z", at::ONE_FILE_END, alone.clone()),
        ("solid-deflate.7z", at::DEFLATE_END, solid_files()),
    ] {
        for more in [
            &["--skip-damaged"][..],
            &["--skip-damaged", "--keep-archive"],
        ] {
            let what = format!("{fixture} at {at} with {more:?}");
            let tmp = scratch();
            let archive = damaged_fixture(tmp.path(), fixture, at, 0x01);
            let before = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let run = extract_with(&archive, &out, more, &[]);
            let said = text(&run);
            assert_eq!(run.status.code(), Some(1), "{what}: {said}");
            assert!(!said.contains("damaged in the archive"), "{what}: {said}");
            for name in tree(&out) {
                assert!(
                    files
                        .get(&name)
                        .is_some_and(|f| fs::read(out.join(&name)).unwrap() == *f),
                    "{what}: {name}"
                );
            }
            assert_eq!(fs::read(&archive).unwrap(), before, "{what}");
        }
    }
}

/// `--only` on a block whose decoder fails in an entry left out: the
/// selected entry before it comes out, the one after it is lost and listed,
/// and nothing is said of the entry that was not selected.
#[test]
fn a_selection_loses_what_follows_a_decoder_failure_in_its_block() {
    let files = solid_files();
    let tmp = scratch();
    let archive = damaged_fixture(tmp.path(), "solid-lzma2.7z", at::LZMA2_D, at::NO_CHUNK);
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let (ahead, behind) = ("game/c.txt", "game/e.bin");
    let run = extract_with(
        &archive,
        &out,
        &["--skip-damaged", "--only", ahead, "--only", behind],
        &[],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(
        said.contains(&format!("{behind}: nothing saved of 2000 bytes")),
        "{said}"
    );
    assert!(!said.contains("game/d.txt:"), "{said}");
    assert_eq!(fs::read(out.join(ahead)).unwrap(), files[ahead]);
    assert_eq!(tree(&out), [ahead, LIST]);
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// `--verify-first` reads a solid block the way the run does: on past a
/// checksum failure, and no further than a decoder failure, where it says
/// how many entries are lost behind it.
#[test]
fn verify_first_says_what_a_solid_block_loses() {
    let tmp = scratch();
    let archive = damaged_fixture(tmp.path(), "solid-lzma2.7z", at::LZMA2_D, at::NO_CHUNK);
    let out = tmp.path().join("out");
    let run = extract_with(&archive, &out, &["--verify-first", "--skip-damaged"], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(
        said.contains("Damage found before extracting: 1 entry does not verify"),
        "{said}"
    );
    assert!(
        said.contains("'game/d.txt'")
            && said.contains("(the 2 entries after it in its block cannot be decoded either)"),
        "{said}"
    );

    let tmp = scratch();
    let archive = damaged_fixture(tmp.path(), "solid-lzma2.7z", at::LZMA2_B, 0x01);
    let out = tmp.path().join("out");
    let run = extract_with(&archive, &out, &["--verify-first", "--skip-damaged"], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(
        said.contains("1 entry does not verify") && said.contains("'game/b.bin'"),
        "{said}"
    );
    assert!(!said.contains("cannot be decoded either"), "{said}");
}

/// A local header that no longer reads as one is damage to the archive's
/// structure, not to an entry's data: it is refused when the archive is
/// opened, flag or not, with nothing touched.
#[test]
fn an_unreadable_local_header_is_refused_before_anything_is_touched() {
    let tmp = scratch();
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

/// A read that returns a wrong byte once fails a checksum exactly as damage
/// does. An entry is taken for damaged only if it fails the same way when
/// it is decoded a second time, so such a misread costs nothing: the run
/// stops with nothing saved as damaged, and the archive, which is whole,
/// extracts in full afterwards. A wrong byte the system keeps returning is
/// not told from damage this way, and nothing here claims it is.
#[test]
fn an_entry_that_decodes_when_read_again_is_not_damaged() {
    let tmp = scratch();
    // The large deflated entry precedes the stored one. Its last buffer
    // fill must not take the stored entry's one-off misread.
    let files = zip_files_of(200_000, 1_200_000);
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
        said.contains("decoded without a fault when it was decoded a second time")
            && said.contains("nothing was saved as damaged"),
        "{said}"
    );
    // Not damage, so nothing here suggests going past it.
    assert!(!said.contains("--skip-damaged"), "{said}");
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
    let tmp = scratch();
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

/// A wrong byte the system's cache keeps is read again by every read
/// through the cache, so a second decoding that went through it would fail
/// the same way and call a whole entry damaged. The second decoding reads
/// from the disk, which holds the right byte, so the run stops as it does
/// for a misread that does not repeat, with nothing saved as damaged.
#[test]
fn a_misread_the_cache_keeps_is_not_taken_for_damage() {
    let tmp = scratch();
    let files = zip_files();
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let (start, len) = data_of(&zip, STORED);
    let misread = (start + len / 2).to_string();

    let run = skip(&archive, &out, &[("HATCHZIP_MISREAD_CACHED", &misread)]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("decoded without a fault when it was decoded a second time")
            && said.contains("nothing was saved as damaged"),
        "{said}"
    );
    assert!(!tree(&out).iter().any(|n| n.ends_with(".damaged")));
    assert!(!out.join(STORED).exists());
    assert_eq!(fs::read(&archive).unwrap(), zip);

    let run = skip(&archive, &out, &[]);
    assert_ok(&run);
    assert_saved(&out, &files, &[]);
    assert_consumed(&archive);
}

/// The same for an entry streamed while its archive bytes are freed: its
/// second decoding, from the last resume point, reads from the disk, gets
/// the right byte and the entry is extracted in the same run.
#[test]
fn a_streamed_entry_the_cache_misreads_is_extracted() {
    let tmp = scratch();
    let files = zip_files_of(9_000_000, 11_000_000);
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let (start, len) = data_of(&zip, DEFLATED);
    let misread = (start + len - 200_000).to_string();
    let env = [
        ("HATCHZIP_STREAM_STEP", STEP),
        ("HATCHZIP_MISREAD_CACHED", &*misread),
    ];

    let run = skip(&archive, &out, &env);
    assert_ok(&run);
    assert_saved(&out, &files, &[]);
    assert_consumed(&archive);

    // Without the flag there is no second decoding, and the byte the cache
    // keeps stops the run.
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("again");
    let run = extract(&archive, &out, &env);
    assert_eq!(run.status.code(), Some(1), "{}", text(&run));
    assert!(text(&run).contains(DEFLATED), "{}", text(&run));
}

/// Where the second decoding can't read past the cache (a network share, a
/// FUSE file system), a failure that repeats proves nothing: the cache may
/// hold the same wrong byte both times. The run stops with nothing saved as
/// damaged and nothing cut, and says why, rather than saving a whole entry
/// as damaged.
#[test]
fn a_failure_read_again_through_the_cache_is_not_taken_for_damage() {
    let tmp = scratch();
    let files = zip_files();
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let (start, len) = data_of(&zip, STORED);
    let misread = (start + len / 2).to_string();
    let env = [
        ("HATCHZIP_MISREAD_CACHED", &*misread),
        ("HATCHZIP_CACHE_KEPT", "1"),
    ];

    let run = skip(&archive, &out, &env);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("could not be read past the system's cache")
            && said.contains("nothing was saved as damaged")
            && said.contains(STORED),
        "{said}"
    );
    assert!(!tree(&out).iter().any(|n| n.ends_with(".damaged")));
    assert!(!out.join(STORED).exists());
    assert_eq!(fs::read(&archive).unwrap(), zip);

    let run = skip(&archive, &out, &[]);
    assert_ok(&run);
    assert_saved(&out, &files, &[]);
    assert_consumed(&archive);
}

/// The same for an entry streamed while its archive bytes are freed.
#[test]
fn a_streamed_failure_read_again_through_the_cache_is_not_taken_for_damage() {
    let tmp = scratch();
    let files = zip_files_of(9_000_000, 11_000_000);
    let zip = zip_bytes(&files);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &zip).unwrap();
    let out = tmp.path().join("out");
    let (start, len) = data_of(&zip, DEFLATED);
    let misread = (start + len - 200_000).to_string();
    let env = [
        ("HATCHZIP_STREAM_STEP", STEP),
        ("HATCHZIP_MISREAD_CACHED", &*misread),
        ("HATCHZIP_CACHE_KEPT", "1"),
    ];

    let run = skip(&archive, &out, &env);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("could not be read past the system's cache") && said.contains(DEFLATED),
        "{said}"
    );
    assert!(!tree(&out).iter().any(|n| n.ends_with(".damaged")));

    // The next run, reading the byte as it is, completes.
    let run = skip(&archive, &out, &[("HATCHZIP_STREAM_STEP", STEP)]);
    assert_ok(&run);
    assert_saved(&out, &files, &[]);
    assert_consumed(&archive);
}

#[test]
fn folders_after_a_decoder_failure_in_a_7z_block_are_created() {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

    let tmp = scratch();
    let archive = tmp.path().join("solid-dir.7z");
    let files = Files::from([
        ("a-first.bin".into(), fixture_text(64 * 1024, 1)),
        ("z-last.bin".into(), fixture_text(16 * 1024, 2)),
    ]);
    let mut w = ArchiveWriter::create(&archive).unwrap();
    w.push_archive_entries(
        vec![
            ArchiveEntry::new_file("a-first.bin"),
            ArchiveEntry::new_directory("nested/sub"),
            ArchiveEntry::new_file("z-last.bin"),
        ],
        vec![
            SourceReader::new(Cursor::new(files["a-first.bin"].as_slice())),
            SourceReader::new(Cursor::new(&[][..])),
            SourceReader::new(Cursor::new(files["z-last.bin"].as_slice())),
        ],
    )
    .unwrap();
    w.finish().unwrap();

    let blocks = sevenz_blocks(&archive);
    assert_eq!(blocks.len(), 1);
    let (start, len) = blocks[0];
    let mut bytes = fs::read(&archive).unwrap();
    bytes[start + len / 3] ^= 0x55;
    fs::write(&archive, bytes).unwrap();

    let out = tmp.path().join("out");
    let run = skip(&archive, &out, &[]);
    assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
    assert!(out.join("nested/sub").is_dir());
    let saved = fs::read(damaged_file(&out, "a-first.bin")).unwrap();
    assert!(!saved.is_empty() && saved.len() < files["a-first.bin"].len());
    assert_saved(
        &out,
        &files,
        &[("a-first.bin", Some(&saved)), ("z-last.bin", None)],
    );
    assert_consumed(&archive);
}

#[test]
fn a_pending_link_at_a_damaged_name_refuses_the_flag_on_resume() {
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (link, expected) in [
        ("a.txt.DAMAGED", "cannot be saved in this extraction"),
        ("a.txt.DAMAGED/inner", "cannot be saved in this extraction"),
        ("Hatchzip-Damaged-Entries.txt", LIST),
    ] {
        let tmp = scratch();
        let mut raw = Vec::new();
        {
            let mut z = ZipWriter::new(Cursor::new(&mut raw));
            z.start_file("a.txt", opts).unwrap();
            z.write_all(&[b'x'; 64]).unwrap();
            z.add_symlink(link, "target", opts).unwrap();
            z.finish().unwrap();
        }
        let (start, _) = data_of(&raw, "a.txt");
        raw[start] ^= 0xFF;

        let archive = tmp.path().join("game.zip");
        fs::write(&archive, &raw).unwrap();
        let out = tmp.path().join("out");
        let env = [("HATCHZIP_BATCH_ENTRIES", "1")];

        let stopped = extract(&archive, &out, &env);
        assert_eq!(stopped.status.code(), Some(1), "{link}: {}", text(&stopped));
        assert!(!out.join(link).exists() && !damaged_file(&out, "a.txt").exists());

        let left = fs::read(&archive).unwrap();
        let run = skip(&archive, &out, &env);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(1), "{link}: {said}");
        assert!(
            said.contains(expected) && said.contains("cannot be saved in this extraction"),
            "{link}: {said}"
        );
        assert_eq!(fs::read(&archive).unwrap(), left);
        assert!(!damaged_file(&out, "a.txt").exists());
    }
}

/// Where an entry's unit begins in the ZIP: its local header.
fn header_of(zip: &[u8], name: &str) -> usize {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
    let index = archive.index_for_name(name).unwrap();
    archive.by_index_raw(index).unwrap().header_start() as usize
}

/// `bytes` cut at `cuts` into a `.001` set next to `base`.
fn split_at(bytes: &[u8], base: &Path, cuts: &[usize]) -> Vec<PathBuf> {
    let mut bounds = vec![0];
    bounds.extend_from_slice(cuts);
    bounds.push(bytes.len());
    bounds
        .windows(2)
        .enumerate()
        .map(|(i, w)| {
            let mut name = base.as_os_str().to_owned();
            name.push(format!(".{:03}", i + 1));
            let p = PathBuf::from(name);
            fs::write(&p, &bytes[w[0]..w[1]]).unwrap();
            p
        })
        .collect()
}

/// The damaged ZIP as a `.zip.001` set cut so that the deflated entry is
/// all of part 2 and the stored one all of part 3.
fn damaged_parts_case() -> (Case, Vec<PathBuf>) {
    let case = damaged_zip();
    let bytes = fs::read(&case.archive).unwrap();
    fs::remove_file(&case.archive).unwrap();
    let cuts = [
        header_of(&bytes, DEFLATED),
        header_of(&bytes, STORED),
        header_of(&bytes, "game/empty.txt"),
    ];
    let parts = split_at(&bytes, &case.archive, &cuts);
    (case, parts)
}

/// `test` names the part each damaged entry lies in, and says which ones to
/// get again, with every part as it was.
#[test]
fn test_names_the_damaged_parts() {
    let (case, parts) = damaged_parts_case();
    let before = snapshot(&parts[0]);
    let run = hatchzip(&["test", parts[0].to_str().unwrap()], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(4), "{said}");
    assert!(
        said.contains("the damaged data is in part 2 of 4, game.zip.002"),
        "{said}"
    );
    assert!(
        said.contains("the damaged data is in part 3 of 4, game.zip.003"),
        "{said}"
    );
    assert!(
        said.contains("Damaged parts: game.zip.002, game.zip.003."),
        "{said}"
    );
    assert!(said.contains("Download those parts again"), "{said}");
    assert_eq!(snapshot(&parts[0]), before);
    drop(case);
}

/// An entry whose data reaches across two parts names both, and says that
/// which of them holds the damage cannot be told.
#[test]
fn damage_across_parts_names_them_all() {
    let case = damaged_zip();
    let bytes = fs::read(&case.archive).unwrap();
    fs::remove_file(&case.archive).unwrap();
    let (start, len) = data_of(&bytes, STORED);
    let cuts = [
        header_of(&bytes, DEFLATED),
        header_of(&bytes, STORED),
        start + len / 4,
        header_of(&bytes, "game/empty.txt"),
    ];
    let parts = split_at(&bytes, &case.archive, &cuts);
    let run = extract_with(&parts[0], &case.out, &["--verify-first"], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(4), "{said}");
    assert!(
        said.contains(
            "the damaged data is in parts 3 to 4 of 5, game.zip.003 to game.zip.004, which it \
             reaches across; which of them holds the damage cannot be told"
        ),
        "{said}"
    );
    assert!(
        said.contains("Damaged parts: game.zip.002, one of game.zip.003 to game.zip.004."),
        "{said}"
    );
    assert!(said.contains("Download those parts again"), "{said}");
    assert!(said.contains("get each of them"), "{said}");
    for p in &parts {
        assert!(p.exists(), "{}", p.display());
    }
}

/// A run that stops at damage names the part, which is still there with
/// every part before it; the parts after it were extracted and removed.
#[test]
fn a_run_stopped_at_damage_names_the_part_and_keeps_it() {
    let (case, parts) = damaged_parts_case();
    let run = extract(&parts[0], &case.out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("The damaged data is in part 3 of 4, game.zip.003, which was not removed."),
        "{said}"
    );
    // On a line of its own, not in front of the error.
    assert!(
        said.contains(&format!("error: extracting '{STORED}'")),
        "{said}"
    );
    assert!(
        said.contains("since a resume goes on only with the parts"),
        "{said}"
    );
    for p in &parts[..3] {
        assert!(p.exists(), "{} was removed", p.display());
    }
    assert!(!parts[3].exists(), "the part after the damage is extracted");
}

/// Going past the damage, the list says which part each entry's data was
/// in, and so does `check --json` while the run is under way.
#[test]
fn the_list_of_damaged_entries_names_their_parts() {
    let (case, parts) = damaged_parts_case();
    // Batches go from the last entry down, one entry each: this many
    // commits take the run just past the stored entry.
    let past_stored = case.files.keys().rev().position(|n| n == STORED).unwrap() + 1;
    let crashed = skip(
        &parts[0],
        &case.out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", &(past_stored - 1).to_string()),
        ],
    );
    assert!(!crashed.status.success(), "{}", text(&crashed));
    let json = hatchzip(&["check", parts[0].to_str().unwrap(), "--json"], &[]);
    let doc: Value = serde_json::from_slice(&json.stdout).unwrap();
    let damaged = &doc["archives"][0]["damaged_entries"];
    assert_eq!(damaged.as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(damaged[0]["path"], STORED);
    assert_eq!(damaged[0]["parts"], json!(["game.zip.003"]), "{doc}");

    let run = skip(&parts[0], &case.out, &[]);
    assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
    let list = fs::read_to_string(case.out.join(LIST)).unwrap();
    assert!(list.contains("its data was in game.zip.003"), "{list}");
    assert!(list.contains("its data was in game.zip.002"), "{list}");
}

/// In a `.7z.001` set the part is that of the damaged file's block, cut so
/// that the block is all of part 2.
#[test]
fn a_7z_set_names_the_part_of_the_damaged_block() {
    let tmp = scratch();
    let files = sample_files();
    let archive = sevenz_of(tmp.path(), "game.7z", &files, false);
    let blocks = sevenz_blocks(&archive);
    let (start, len) = *blocks.iter().max_by_key(|(_, len)| *len).unwrap();
    let mut bytes = fs::read(&archive).unwrap();
    bytes[start + len / 2] ^= 0x55;
    fs::remove_file(&archive).unwrap();
    // The block after it begins where it ends, or the header does.
    let parts = split_at(&bytes, &archive, &[start, start + len]);
    let before = snapshot(&parts[0]);
    let run = hatchzip(&["test", parts[0].to_str().unwrap()], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(4), "{said}");
    assert!(said.contains(BIG), "{said}");
    assert!(
        said.contains("the damaged data is in part 2 of 3, game.7z.002"),
        "{said}"
    );
    assert!(said.contains("Damaged parts: game.7z.002."), "{said}");
    assert!(said.contains("Download that part again"), "{said}");
    assert_eq!(snapshot(&parts[0]), before);
}

/// An encrypted entry's checks fail the same way with a wrong password as
/// with damage, so no part is named for it: that could send someone to
/// download a part that is fine. ZipCrypto, whose check byte lets a wrong
/// password through 1 time in 256, fails the CRC-32 as damage does.
#[test]
fn no_part_is_named_for_an_encrypted_entry() {
    use zip::unstable::write::FileOptionsExt;

    let tmp = scratch();
    let files = zip_files();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in &files {
        let opts = SimpleFileOptions::default()
            .compression_method(method_of(name))
            .with_deprecated_encryption(b"secret")
            .unwrap();
        w.start_file(name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    let mut bytes = w.finish().unwrap().into_inner();
    let (start, len) = data_of(&bytes, STORED);
    bytes[start + len / 2] ^= 0x55;
    let archive = tmp.path().join("game.zip");
    let cuts = [
        header_of(&bytes, STORED),
        header_of(&bytes, "game/empty.txt"),
    ];
    let parts = split_at(&bytes, &archive, &cuts);
    let before = snapshot(&parts[0]);
    let run = hatchzip(
        &["test", parts[0].to_str().unwrap(), "--password", "secret"],
        &[],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(4), "{said}");
    assert!(said.contains(STORED), "{said}");
    // A ZIP vouches for no encrypted entry's data, so its failure is not
    // taken for damage at all, and no part is named.
    assert!(!said.contains("the damaged data is in"), "{said}");
    assert!(!said.contains("Damaged parts"), "{said}");
    assert!(!said.contains("game.zip.002"), "{said}");
    assert_eq!(snapshot(&parts[0]), before);
}

/// With --only the units left out are dropped, but the damaged unit's
/// bytes still end where the archive's next unit begins, not at the next
/// one selected.
#[test]
fn a_selection_names_only_the_part_the_unit_is_in() {
    let (case, parts) = damaged_parts_case();
    let run = extract_with(
        &parts[0],
        &case.out,
        &["--only", STORED, "--only", "game/z-last.txt"],
        &[],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("The damaged data is in part 3 of 4, game.zip.003, which was not removed."),
        "{said}"
    );
    assert!(!said.contains("parts 3 to 4"), "{said}");
}

/// Data that reaches across every part of a set is said in one line, not
/// as a list of the parts.
#[test]
fn damage_across_the_whole_set_says_so() {
    let case = damaged_zip();
    let bytes = fs::read(&case.archive).unwrap();
    fs::remove_file(&case.archive).unwrap();
    let (start, len) = data_of(&bytes, STORED);
    // Three parts, the stored entry's unit reaching into each.
    let header = header_of(&bytes, STORED);
    let parts = split_at(&bytes, &case.archive, &[header + 10, start + len / 4]);
    let run = hatchzip(&["test", parts[0].to_str().unwrap()], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(4), "{said}");
    assert!(
        said.contains("the damaged data could be in any of the set's 3 parts"),
        "{said}"
    );
    assert!(
        said.contains(
            "The damaged data could be in any part of the set. Download the whole set again."
        ),
        "{said}"
    );
    assert!(!said.contains("Damaged parts:"), "{said}");
}
