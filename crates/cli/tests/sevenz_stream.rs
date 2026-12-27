//! A 7z solid block extracted as a stream: one LZMA2 block among others,
//! decoded front to back while the archive bytes before its last restart
//! point are punched away. Killed at every step of a resume point, resumed,
//! and compared byte for byte; damaged before and after a point; journals
//! that do not match; kept whole where nothing may be freed.
//!
//! The archives have three solid blocks, so the streamed one is neither the
//! first unit extracted nor the last, and starts well past the archive's
//! first byte. Its LZMA2 encoder resets the dictionary every 1 MiB of input,
//! as 7-Zip does every 4 x dictionary on 4 or more threads, and
//! `HATCHZIP_STREAM_STEP` shrinks the step between resume points to 1 MiB so
//! every reset is one of them.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use common::*;
use sevenz_rust2::encoder_options::{DeltaOptions, Lzma2Options};
use sevenz_rust2::{
    ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, SourceReader,
};
use tempfile::TempDir;

const STEP: &str = "1048576";
/// Input between two dictionary resets.
const CHUNK: u64 = 1024 * 1024;
const HUGE: &str = "game/data/huge.bin";

/// Words with bursts of noise, so LZMA2 has both matches and literals.
fn text(len: usize, seed: u64) -> Vec<u8> {
    let words: Vec<&str> = "every byte of the block back into files while the disk stays \
        nearly full and a crash at any moment loses nothing 7z lzma2 reset"
        .split(' ')
        .collect();
    let noise = noise(len, seed);
    let mut out = Vec::with_capacity(len + 16);
    let mut i = 0usize;
    while out.len() < len {
        if i.is_multiple_of(97) {
            out.extend_from_slice(&noise[out.len()..(out.len() + 512).min(len)]);
        } else {
            out.extend_from_slice(words[(i * 31 + seed as usize) % words.len()].as_bytes());
            out.push(b' ');
        }
        i += 1;
    }
    out.truncate(len);
    out
}

/// `a/` is the first block, `game/` the large one, `z/` the last.
fn files() -> Files {
    let mut files = Files::new();
    files.insert("a/readme.txt".into(), b"first block\n".to_vec());
    files.insert("a/tiny.bin".into(), noise(3000, 1));
    files.insert(HUGE.into(), text(9 * 1024 * 1024 + 777, 2));
    files.insert("game/data/mid.bin".into(), noise(1536 * 1024, 3));
    files.insert("game/data/empty.txt".into(), Vec::new());
    for i in 0..40 {
        files.insert(
            format!("game/data/small/{i:02}.txt"),
            text(20_000 + i, 10 + i as u64),
        );
    }
    files.insert("game/data/tail.bin".into(), text(1024 * 1024 + 5, 4));
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    files
}

fn build(dir: &Path, files: &Files) -> PathBuf {
    build_blocks(dir, files, &["a/", "game/", "z/"], &[])
}

/// The usual three blocks, with the Unix modes `modes` gives some files.
fn build_modes(dir: &Path, files: &Files, modes: &[(&str, u32)]) -> PathBuf {
    build_blocks(dir, files, &["a/", "game/", "z/"], modes)
}

/// A symlink's mode: its target is its data.
const LINK: u32 = 0o120_777;

/// One solid block per prefix, in this order, with the Unix modes `modes`
/// gives some files: [`LINK`] makes one a symlink.
fn build_blocks(dir: &Path, files: &Files, blocks: &[&str], modes: &[(&str, u32)]) -> PathBuf {
    build_filtered(dir, files, blocks, modes, None)
}

/// [`build_blocks`], with `filter` in front of LZMA2 in every block.
fn build_filtered(
    dir: &Path,
    files: &Files,
    blocks: &[&str],
    modes: &[(&str, u32)],
    filter: Option<EncoderConfiguration>,
) -> PathBuf {
    let path = dir.join("game.7z");
    let mut w = ArchiveWriter::create(&path).unwrap();
    // Two threads, not one: lzma-rust2 0.26's single-threaded writer given a
    // chunk size writes data that neither it nor 7-Zip decodes ("Data
    // Error" from `7zz t`). Its multi-threaded writer cuts the input the
    // same way and gets it right. The first method writes the archive, so a
    // filter, which the input goes through first, comes after it.
    let mut methods = vec![Lzma2Options::from_level_mt(1, 2, CHUNK).into()];
    methods.extend(filter);
    w.set_content_methods(methods);
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    for prefix in blocks {
        let group: Vec<_> = files
            .iter()
            .filter(|(n, _)| n.starts_with(prefix))
            .collect();
        let entries = group
            .iter()
            .map(|(n, _)| {
                let mut e = ArchiveEntry::new_file(n);
                if let Some((_, mode)) = modes.iter().find(|(m, _)| *m == n.as_str()) {
                    // FILE_ATTRIBUTE_UNIX_EXTENSION with the mode above it.
                    e.has_windows_attributes = true;
                    e.windows_attributes = 0x8000 | (mode << 16);
                }
                e
            })
            .collect();
        let readers = group
            .iter()
            .map(|(_, d)| SourceReader::new(Cursor::new(d.to_vec())))
            .collect();
        w.push_archive_entries(entries, readers).unwrap();
    }
    w.finish().unwrap();
    path
}

fn stream_env<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut env = vec![("HATCHZIP_STREAM_STEP", STEP)];
    env.extend_from_slice(extra);
    env
}

fn journal(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

/// Bytes the archive occupies on disk, where the system can say.
#[cfg(unix)]
fn allocated(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(fs::metadata(path).ok()?.blocks() * 512)
}

#[cfg(not(unix))]
fn allocated(_path: &Path) -> Option<u64> {
    None
}

/// What a crashed run must leave. The archive is cut only at commits, to
/// the journal's `committed_len`, and a run stopped between journaling a
/// commit and cutting leaves it longer; below that, every byte before the
/// streamed block and every byte from the resume point on is as it was,
/// and, where holes can be punched, the space between the block's start
/// and the point is given back. A journal with a 7z point is version 15.
fn check_crashed(archive: &Path, original: &[u8], punched: bool, what: &str) {
    let now = fs::read(archive).unwrap();
    let j = journal(archive);
    let len = j["committed_len"].as_u64().unwrap() as usize;
    assert!(
        now.len() == len || (now.len() > len && j["resume"].is_null()),
        "{what}: {} bytes long, cut somewhere else than the commit at {len}",
        now.len()
    );
    let Some(bit) = j["resume"]["bit"].as_u64() else {
        assert!(
            now[..len] == original[..len],
            "{what}: changed with no resume point"
        );
        return;
    };
    assert_eq!(j["resume"]["stream"]["kind"], "7z", "{what}: {j}");
    assert_eq!(j["version"], 15, "{what}: a 7z point in another version");
    let (unit, byte) = (
        j["resume"]["unit"].as_u64().unwrap() as usize,
        (bit / 8) as usize,
    );
    assert!(
        unit < byte && byte < len,
        "{what}: point {byte} outside {unit}..{len}"
    );
    assert!(
        now[..unit] == original[..unit],
        "{what}: changed before the block"
    );
    assert!(
        now[byte..] == original[byte..len],
        "{what}: changed past the point"
    );
    if punched
        && std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some()
        && let Some(used) = allocated(archive)
    {
        let freed = (byte - unit) as u64;
        assert!(
            used + freed <= (len as u64).next_multiple_of(4096) + 2 * 65_536,
            "{what}: {used} bytes of {len} still allocated past a punch of {freed}"
        );
    }
}

#[test]
fn extracts_a_streamed_block_byte_identical() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn a_streamed_block_survives_a_crash_at_every_step_of_a_resume_point() {
    let files = files();
    for point in [
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        for after in ["0", "3", "6"] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path(), &files);
            let original = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let what = format!("{point}#{after}");
            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", after),
                ]),
            );
            assert!(!crashed.status.success(), "{what} should have crashed");
            check_crashed(&archive, &original, point == "stream-after-punch", &what);

            assert_ok(&extract(&archive, &out, &stream_env(&[])));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A block with a filter in front of LZMA2, as 7-Zip writes executables
/// (BCJ, ARM64) and tables of numbers (Delta), is streamed too: its points
/// carry the filter's state, and a run resumed from one gives the same
/// bytes as one that never stopped.
#[test]
fn a_block_with_a_filter_survives_crashes_at_its_points() {
    let files = files();
    for name in ["bcj", "arm64", "delta"] {
        let filter = || -> EncoderConfiguration {
            match name {
                "bcj" => EncoderMethod::BCJ_X86_FILTER.into(),
                "arm64" => EncoderMethod::BCJ_ARM64_FILTER.into(),
                _ => DeltaOptions::from_distance(4).into(),
            }
        };
        for after in ["0", "3", "6"] {
            let tmp = TempDir::new().unwrap();
            let archive = build_filtered(
                tmp.path(),
                &files,
                &["a/", "game/", "z/"],
                &[],
                Some(filter()),
            );
            let original = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let what = format!("{name} after {after}");
            let check = check_json(&archive, &stream_env(&[]));
            let blocks = check["solid_blocks"].as_array().unwrap();
            assert!(
                blocks
                    .iter()
                    .any(|b| b["restart_points"].as_u64() > Some(0)),
                "{what}: {check}"
            );
            // Then once more from the point it left, a point later.
            for (point, punched, after) in [
                ("stream-after-punch", true, after),
                ("stream-after-journal", false, "1"),
            ] {
                let crashed = extract(
                    &archive,
                    &out,
                    &stream_env(&[
                        ("HATCHZIP_CRASH_AT", point),
                        ("HATCHZIP_CRASH_AFTER", after),
                    ]),
                );
                assert!(
                    !crashed.status.success(),
                    "{what}: {point} should have crashed"
                );
                check_crashed(&archive, &original, punched, &what);
                let window = &journal(&archive)["resume"]["stream"]["window"];
                assert!(
                    window.as_str().is_some_and(|w| !w.is_empty()),
                    "{what}: no filter state in the point: {window}"
                );
            }
            assert_ok(&extract(&archive, &out, &stream_env(&[])));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A BCJ2 block, which 7-Zip's Ultra level gives executables, is streamed
/// too: MAIN is freed behind each restart point, while CALL, JUMP and RC
/// stay until the block commits and are read again on a resume. The block
/// is made by 7-Zip (`bcj2-stream.7z` in the core's 7z fixtures; its writer
/// here has no BCJ2), and what it holds is what sevenz-rust2's own decode
/// gives.
#[test]
fn a_bcj2_block_survives_crashes_at_its_points() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/src/archive/fixtures/7z/bcj2-stream.7z");
    let mut files = Files::new();
    sevenz_rust2::ArchiveReader::open(&fixture, sevenz_rust2::Password::empty())
        .unwrap()
        .for_each_entries(|entry, data| {
            if !entry.is_directory() {
                let mut bytes = Vec::new();
                data.read_to_end(&mut bytes)?;
                files.insert(entry.name().to_string(), bytes);
            }
            Ok(true)
        })
        .unwrap();
    assert!(files["game/tool.exe"].len() > 3_000_000);

    for after in ["0", "1"] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("bcj2.7z");
        fs::copy(&fixture, &archive).unwrap();
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let what = format!("bcj2 after {after}");
        let check = check_json(&archive, &stream_env(&[]));
        let blocks = check["solid_blocks"].as_array().unwrap();
        assert!(
            blocks
                .iter()
                .any(|b| b["restart_points"].as_u64() > Some(0)),
            "{what}: {check}"
        );
        // Its spacing is MAIN's, bounded from the header, and says so.
        assert_eq!(blocks[0]["max_restart_spacing_estimated"], true, "{what}");
        // MAIN has two points. After the first, the resumed run is killed
        // once more, journaled but not yet punched, at the second.
        let crashes: &[(&str, &str, bool)] = match after {
            "0" => &[
                ("stream-after-punch", "0", true),
                ("stream-after-journal", "0", false),
            ],
            _ => &[("stream-after-punch", "1", true)],
        };
        for &(point, after, punched) in crashes {
            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", after),
                ]),
            );
            let what = format!("{what}, {point}");
            assert!(!crashed.status.success(), "{what} should have crashed");
            check_crashed(&archive, &original, punched, &what);
            // The point holds the BCJ2 decoder's state, tagged 0xB2.
            let window = &journal(&archive)["resume"]["stream"]["window"];
            assert!(
                window.as_str().is_some_and(|w| w.starts_with("b2")),
                "{what}: {window}"
            );
        }

        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        for (name, data) in &files {
            let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{what}: {name}: {e}"));
            assert!(
                got == *data,
                "{what}: {name} differs from sevenz-rust2's decode"
            );
        }
        assert_consumed(&archive);
    }
}

/// The verify pass, the commit of the streamed block and the commit of the
/// block after it are crash points too.
#[test]
fn crashes_around_the_verify_pass_and_the_commits() {
    let files = files();
    for (point, after) in [
        ("stream-verified", "0"),
        ("after-extract", "1"),
        ("after-journal", "1"),
        ("after-extract", "2"),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let what = format!("{point}#{after}");
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ]),
        );
        assert!(!crashed.status.success(), "{what} should have crashed");
        check_crashed(&archive, &original, false, &what);
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

#[test]
fn crashing_again_and_again_inside_one_block_is_harmless() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let mut points = Vec::new();
    for point in [
        "stream-after-punch",
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
        "stream-after-punch",
    ] {
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "1")]),
        );
        assert!(!crashed.status.success(), "{point} should have crashed");
        check_crashed(&archive, &original, point == "stream-after-punch", point);
        points.push(journal(&archive)["resume"].clone());
    }
    // Every run got further, and some stopped inside the big file, which a
    // resume continues from its part file.
    let bits: Vec<u64> = points.iter().map(|p| p["bit"].as_u64().unwrap()).collect();
    assert!(bits.windows(2).all(|w| w[0] < w[1]), "{bits:?}");
    let inside = |p: &serde_json::Value| {
        p["stream"]["at"]["file"]["path"]
            .as_str()
            .is_some_and(|s| s.replace('\\', "/") == HUGE)
            && p["written"].as_u64().unwrap() > 0
    };
    assert!(
        points.iter().any(inside),
        "no point inside {HUGE}: {points:?}"
    );
    // The last run goes on without the knobs: one step of 256 MiB.
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Damage in the large block is found by the verify pass, before any of
/// that block is freed. The block behind it was already extracted and cut,
/// as for any 7z: that is what a block-by-block extraction does.
#[test]
fn a_damaged_block_is_found_before_its_first_byte_is_freed() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let mut bytes = fs::read(&archive).unwrap();
    let at = bytes.len() / 2;
    for b in &mut bytes[at..at + 64] {
        *b ^= 0x5A;
    }
    fs::write(&archive, &bytes).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &stream_env(&[]));
    assert!(!run.status.success(), "a damaged block extracted");
    let j = journal(&archive);
    assert!(j["resume"].is_null(), "a point in a damaged block: {j}");
    let len = j["committed_len"].as_u64().unwrap() as usize;
    assert!(len > at, "the damaged block itself was committed");
    let now = fs::read(&archive).unwrap();
    assert!(now[..] == bytes[..len], "the damaged block changed");
    if let Some(used) = allocated(&archive) {
        assert!(
            used + 65_536 >= len as u64,
            "space inside the damaged block was freed: {used} of {len} allocated"
        );
    }
}

/// After a point, damage further on is found by the verify pass from that
/// point: nothing more is freed, the journal stays as it was, and once the
/// bytes are back the run completes.
#[test]
fn damage_found_on_resume_loses_no_progress() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    let crash = stream_env(&[
        ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ]);
    assert!(!extract(&archive, &out, &crash).status.success());
    let journal_before = fs::read(&side_files(&archive)[0]).unwrap();
    let j = journal(&archive);
    let byte = (j["resume"]["bit"].as_u64().unwrap() / 8) as usize;
    let len = j["committed_len"].as_u64().unwrap() as usize;

    let mut bytes = fs::read(&archive).unwrap();
    let at = (byte + len) / 2;
    let saved = bytes[at..at + 64].to_vec();
    for b in &mut bytes[at..at + 64] {
        *b ^= 0x5A;
    }
    fs::write(&archive, &bytes).unwrap();
    let allocated_before = allocated(&archive);

    let run = extract(&archive, &out, &stream_env(&[]));
    assert!(!run.status.success());
    assert_eq!(fs::read(&archive).unwrap(), bytes, "the archive changed");
    assert_eq!(allocated(&archive), allocated_before, "more was freed");
    assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal_before);

    bytes[at..at + 64].copy_from_slice(&saved);
    fs::write(&archive, &bytes).unwrap();
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A point that does not match the block, or a 7z point in a journal of
/// another version, is refused before anything changes.
#[test]
fn a_journal_that_does_not_match_is_refused() {
    let files = files();
    type Edit = fn(&mut serde_json::Value);
    let edits: [(&str, Edit); 4] = [
        ("output offset", |j| {
            let p = &mut j["resume"]["stream"]["tar_pos"];
            *p = (p.as_u64().unwrap() + 1).into();
        }),
        ("restart byte", |j| {
            let b = &mut j["resume"]["bit"];
            *b = (b.as_u64().unwrap() + 8).into();
        }),
        ("written", |j| {
            let w = &mut j["resume"]["written"];
            *w = (w.as_u64().unwrap() + 1).into();
        }),
        ("version", |j| j["version"] = 14.into()),
    ];
    for (what, edit) in edits {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let crash = stream_env(&[
            ("HATCHZIP_CRASH_AT", "stream-after-punch"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ]);
        assert!(!extract(&archive, &out, &crash).status.success());
        let mut j = journal(&archive);
        assert!(j["resume"]["written"].as_u64().unwrap() > 0, "{what}: {j}");
        edit(&mut j);
        fs::write(&side_files(&archive)[0], serde_json::to_vec(&j).unwrap()).unwrap();
        let before = fs::read(&archive).unwrap();
        let output = manifest(&out);

        let run = extract(&archive, &out, &stream_env(&[]));
        assert!(!run.status.success(), "{what}: a planted point was taken");
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "{what}: archive changed"
        );
        assert_eq!(manifest(&out), output, "{what}: output changed");
    }
}

#[test]
fn restore_refuses_a_partly_freed_block() {
    let files = files();
    for (point, after) in [("stream-after-punch", "1"), ("stream-after-journal", "0")] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let crash = stream_env(&[
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", after),
        ]);
        assert!(!extract(&archive, &out, &crash).status.success());
        let before = fs::read(&archive).unwrap();
        let journal = fs::read(&side_files(&archive)[0]).unwrap();
        let run = hatchzip(
            &[
                "restore",
                archive.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
            ],
            &[],
        );
        assert!(!run.status.success(), "{point}: restore should refuse");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("cannot be restored"), "{point}: {stderr}");
        assert_eq!(fs::read(&archive).unwrap(), before, "{point}: changed");
        assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal);

        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// The space `check` asks for, in bytes, and what it printed.
fn needed(archive: &Path, env: &[(&str, &str)]) -> (f64, String) {
    let a = archive.to_str().unwrap();
    let run = hatchzip(&["check", a, "--keep-free", "0"], env);
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let line = stdout
        .lines()
        .find(|l| l.trim_start().starts_with("required"))
        .unwrap_or_else(|| panic!("no plan in:\n{stdout}"));
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = words.iter().position(|w| *w == "required").unwrap();
    let value: f64 = words[at + 1]
        .trim_matches(|c: char| !c.is_ascii_digit() && c != '.')
        .parse()
        .unwrap();
    let scale = match words[at + 2].trim_matches(|c: char| !c.is_ascii_alphabetic()) {
        "B" => 1.0,
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        other => panic!("unit {other} in {line}"),
    };
    (value * scale, stdout)
}

/// The plan counts the space a streamed block gives back while it is
/// extracted, and only where it can: without punching the block's whole
/// output is needed next to the archive.
#[test]
fn the_space_check_counts_freeing_inside_the_block_only_where_it_works() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let block: u64 = files
        .iter()
        .filter(|(n, _)| n.starts_with("game/"))
        .map(|(_, d)| d.len() as u64)
        .sum();
    let (streaming, said) = needed(&archive, &stream_env(&[]));
    let (whole, _) = needed(&archive, &stream_env(&[("HATCHZIP_NO_PUNCH", "1")]));
    assert!(whole >= block as f64, "without punching it needs {whole}");
    // As for a tar.xz: NTFS frees in units of up to 1 MiB, which with 1 MiB
    // steps can eat the whole saving there, never more.
    if cfg!(windows) {
        assert!(streaming <= whole, "{streaming} > {whole}:\n{said}");
    } else {
        assert!(streaming < whole, "{streaming} >= {whole}:\n{said}");
    }
}

/// Where nothing may be freed, the block is extracted whole as before: the
/// stream's crash points are never reached.
#[test]
fn kept_or_without_punching_the_block_is_extracted_whole() {
    let files = files();
    for (flags, env) in [
        (&["--keep-archive"][..], &[][..]),
        (&[][..], &[("HATCHZIP_NO_PUNCH", "1")][..]),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let mut env = stream_env(env);
        env.push(("HATCHZIP_CRASH_AT", "stream-after-sync"));
        let mut args = vec![
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
        ];
        args.extend_from_slice(flags);
        assert_ok(&hatchzip(&args, &env));
        assert_tree(&out, &files);
        if flags.is_empty() {
            assert_consumed(&archive);
        } else {
            assert_eq!(fs::read(&archive).unwrap(), original);
        }
    }
}

/// An LZMA2 chunk of the stream that begins at `start`: where its control
/// byte is, the byte, and where its data lies.
struct Chunk {
    at: usize,
    control: u8,
    data: std::ops::Range<usize>,
}

/// Follows the chunk headers from `start` to the end marker, decoding nothing.
fn chunks(bytes: &[u8], start: usize) -> Vec<Chunk> {
    let (mut pos, mut found) = (start, Vec::new());
    loop {
        let control = bytes[pos];
        if control == 0 {
            return found;
        }
        let be = |at: usize| (usize::from(bytes[at]) << 8) + usize::from(bytes[at + 1]) + 1;
        let (header, packed) = match control {
            1 | 2 => (3, be(pos + 1)),
            0xC0.. => (6, be(pos + 3)),
            _ => (5, be(pos + 3)),
        };
        found.push(Chunk {
            at: pos,
            control,
            data: pos + header..pos + header + packed,
        });
        pos += header + packed;
    }
}

/// When the first restart point lies less than one punch overlap past the
/// block's start, the punch after it must still begin at the block's start:
/// an earlier block, still to be extracted, and the signature header lie
/// right before it.
#[test]
fn a_punch_never_reaches_before_the_block() {
    let mut files = Files::new();
    // The block before, more than one overlap (64 KiB on APFS) of packed
    // bytes, so a punch that strays into it frees whole blocks of it.
    files.insert("a/before.bin".into(), noise(300_000, 21));
    // 1 MiB of zeros packs into a few hundred bytes: the first restart
    // point is that far into the block.
    files.insert("game/0-zeros.bin".into(), vec![0; 3 * 1024 * 1024]);
    files.insert("game/1-noise.bin".into(), noise(3 * 1024 * 1024, 22));
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    for after in ["1", "2"] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let crash = stream_env(&[
            ("HATCHZIP_CRASH_AT", "stream-after-punch"),
            ("HATCHZIP_CRASH_AFTER", after),
        ]);
        assert!(!extract(&archive, &out, &crash).status.success());
        let j = journal(&archive);
        let unit = j["resume"]["unit"].as_u64().unwrap() as usize;
        assert!(
            unit > 65_536,
            "the block before is too small to show it: {unit}"
        );
        let first = chunks(&original, unit)
            .into_iter()
            .find(|c| c.at > unit && (c.control == 1 || c.control >= 0xE0))
            .unwrap();
        assert!(
            first.at - unit < 65_536,
            "the first point is {} in",
            first.at - unit
        );
        check_crashed(&archive, &original, true, &format!("after {after}"));

        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// A block of one file has its CRC-32 as the block's, not the file's. The
/// streamed walk checks it all the same: a byte changed in an uncompressed
/// chunk, which decodes without a fault, stops the run before anything of
/// the block is freed.
#[test]
fn a_one_file_block_is_checked_before_it_is_freed() {
    let mut files = Files::new();
    files.insert("big/one.bin".into(), noise(6 * 1024 * 1024, 31));
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    // Undamaged, it is streamed: a run stopped after its first point leaves
    // a 7z resume point.
    let tmp = TempDir::new().unwrap();
    let archive = build_blocks(tmp.path(), &files, &["big/", "z/"], &[]);
    let crash = stream_env(&[("HATCHZIP_CRASH_AT", "stream-after-journal")]);
    assert!(
        !extract(&archive, &tmp.path().join("o"), &crash)
            .status
            .success()
    );
    assert_eq!(journal(&archive)["resume"]["stream"]["kind"], "7z");

    let tmp = TempDir::new().unwrap();
    let archive = build_blocks(tmp.path(), &files, &["big/", "z/"], &[]);
    let mut bytes = fs::read(&archive).unwrap();
    // The block starts right after the 32-byte signature header.
    let all = chunks(&bytes, 32);
    let reset = all
        .iter()
        .position(|c| c.at > 32 && (c.control == 1 || c.control >= 0xE0))
        .unwrap();
    let stored = all[reset + 1..]
        .iter()
        .find(|c| c.control == 2)
        .expect("noise is stored in uncompressed chunks");
    bytes[stored.data.start + 10] ^= 0x01;
    fs::write(&archive, &bytes).unwrap();

    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &stream_env(&[]));
    assert!(!run.status.success(), "a changed byte was extracted");
    let j = journal(&archive);
    assert!(j["resume"].is_null(), "a point in a damaged block: {j}");
    let len = j["committed_len"].as_u64().unwrap() as usize;
    assert!(
        fs::read(&archive).unwrap()[..] == bytes[..len],
        "the block changed"
    );
}

/// `check --json` of the archive at `archive`, the one archive it reports.
fn check_json(archive: &Path, env: &[(&str, &str)]) -> serde_json::Value {
    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        env,
    );
    let all: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    all["archives"][0].clone()
}

/// Kills a run after a point inside a file, so the file has a part file.
/// Returns the journal and that part file.
fn crash_inside_a_file(archive: &Path, out: &Path) -> (serde_json::Value, PathBuf) {
    let crash = stream_env(&[
        ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ("HATCHZIP_CRASH_AFTER", "2"),
    ]);
    assert!(!extract(archive, out, &crash).status.success());
    let j = journal(archive);
    assert!(j["resume"]["written"].as_u64().unwrap() > 0, "{j}");
    let path = j["resume"]["stream"]["at"]["file"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    (j, out.join(format!("{path}.hatchzip-part")))
}

/// The bytes a resumed file already has must be the ones its point's
/// CRC-32 describes: their archive bytes are freed, so nothing could write
/// them again. A part file changed since is refused, and nothing more is
/// freed.
#[test]
fn a_part_file_changed_since_its_point_is_refused() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    let (_, part) = crash_inside_a_file(&archive, &out);
    let mut bytes = fs::read(&part).unwrap();
    bytes[0] ^= 0x01;
    fs::write(&part, &bytes).unwrap();
    let journal_before = fs::read(&side_files(&archive)[0]).unwrap();
    let archive_before = fs::read(&archive).unwrap();
    let allocated_before = allocated(&archive);

    let run = extract(&archive, &out, &stream_env(&[]));
    assert!(!run.status.success(), "a changed part file was continued");
    let said = String::from_utf8_lossy(&run.stderr);
    assert!(said.contains("not as this extraction left them"), "{said}");
    assert_eq!(fs::read(&archive).unwrap(), archive_before);
    assert_eq!(allocated(&archive), allocated_before, "more was freed");
    assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal_before);
    assert_eq!(fs::read(&part).unwrap(), bytes, "the part file was cut");

    bytes[0] ^= 0x01;
    fs::write(&part, &bytes).unwrap();
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A run allowed to go past damage says why it stops at damage in a
/// streamed block.
#[test]
fn skip_damaged_says_it_does_not_go_past_damage_in_a_stream() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let mut bytes = fs::read(&archive).unwrap();
    let at = bytes.len() / 2;
    for b in &mut bytes[at..at + 64] {
        *b ^= 0x5A;
    }
    fs::write(&archive, &bytes).unwrap();
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--skip-damaged",
        ],
        &stream_env(&[]),
    );
    assert!(!run.status.success());
    let said = String::from_utf8_lossy(&run.stderr);
    assert!(
        said.contains(
            "--skip-damaged does not go past damage inside a block extracted as a stream"
        ),
        "{said}"
    );
    assert!(journal(&archive)["resume"].is_null());
}

/// A punch frees nothing within a margin of either end of its range in
/// each volume, so a block over many volumes needs that much more room.
#[test]
fn the_space_check_counts_a_punch_margin_in_every_volume() {
    let mut files = Files::new();
    files.insert("a/readme.txt".into(), b"first block\n".to_vec());
    // Noise packs to about its own size, so the plan's figure for the
    // block is mostly margins and steps, below its whole output.
    files.insert("game/noise.bin".into(), noise(10 * 1024 * 1024, 41));
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    let needed = |archive: &Path| {
        check_json(archive, &stream_env(&[]))["space_plan"]["needed_bytes"]
            .as_u64()
            .unwrap()
    };
    let tmp = TempDir::new().unwrap();
    let single = needed(&build(tmp.path(), &files));
    // Each volume is punched from its own first byte, on a unit boundary,
    // so only where a volume ends partway into a punch unit does it keep
    // anything more. 1 MiB is a whole number of units on APFS, ext4 and
    // NTFS (64 KiB, the block size, 1 MiB).
    let split_every = |size: usize| {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let bytes = fs::read(&archive).unwrap();
        fs::remove_file(&archive).unwrap();
        let mut first = None;
        for (i, chunk) in bytes.chunks(size).enumerate() {
            let mut name = archive.as_os_str().to_owned();
            name.push(format!(".{:03}", i + 1));
            fs::write(&name, chunk).unwrap();
            first.get_or_insert(PathBuf::from(name));
        }
        (needed(&first.unwrap()), bytes.len() / size, tmp)
    };
    let (aligned, _, _tmp) = split_every(1024 * 1024);
    assert!(
        aligned <= single + 4096,
        "volumes of whole units need {aligned}, one file {single}"
    );
    // 4 KiB past a whole unit, every volume that ends inside the block
    // keeps those 4 KiB, whatever the unit is.
    let (unaligned, volumes, _tmp) = split_every(1024 * 1024 + 4096);
    let extra = (volumes as u64 - 3) * 4096;
    assert!(
        unaligned >= single + extra,
        "{volumes} volumes need {unaligned}, one file {single}: less than {extra} more"
    );
}

/// The bytes a crashed run wrote past its point are cut back before the
/// stream goes on, and the space check counts them as free. So does the
/// stream's own first check of the room: a disk that holds just what the
/// plan says is enough.
#[test]
fn a_resumed_stream_counts_the_bytes_it_cuts_back_as_free() {
    let mut files = Files::new();
    files.insert("a/readme.txt".into(), b"first block\n".to_vec());
    files.insert(
        "game/noise.bin".into(),
        noise(9 * 1024 * 1024 + 512 * 1024, 51),
    );
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    // A point every 4 MiB of output: the run stops at the second, with 4 MiB
    // written past the first, which is the one journaled.
    let step = [("HATCHZIP_STREAM_STEP", "4194304")];
    let crash = [
        step[0],
        ("HATCHZIP_CRASH_AT", "stream-after-sync"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];
    assert!(!extract(&archive, &out, &crash).status.success());
    let big = 1u64 << 40;
    let big_s = big.to_string();
    let plan = check_json(&archive, &[step[0], ("HATCHZIP_FREE", &big_s)]);
    let needed = plan["space_plan"]["needed_bytes"].as_u64().unwrap();
    let stale = plan["space_plan"]["available_bytes"].as_u64().unwrap() - big;
    assert!(
        stale >= 3 * 1024 * 1024,
        "only {stale} bytes past the point"
    );
    // Enough by the plan, and less than the stream needs without the part
    // file's bytes: a step and a read buffer.
    let free = (needed.saturating_sub(stale)).max(2 * 1024 * 1024) + 128 * 1024;
    assert!(free < 5 * 1024 * 1024, "{free} free shows nothing");
    let free_s = free.to_string();
    let env = [step[0], ("HATCHZIP_FREE", &free_s)];
    assert_eq!(
        check_json(&archive, &env)["space_plan"]["fits_in_place"],
        true
    );
    assert_ok(&extract(&archive, &out, &env));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A link target the extraction would refuse stops the run in the pass
/// that checks the block, before any of it is freed. It is no damage, so a
/// run allowed to go past damage does not call it that.
#[test]
fn a_bad_link_target_is_found_before_anything_is_freed() {
    let long = vec![b'a'; 4096];
    let mut cases = vec![
        (&b"\xff\xfenot utf-8"[..], "not valid UTF-8"),
        (&b"to\0where"[..], "contains a NUL byte"),
    ];
    // Longer than a symlink may point on macOS (1,023 bytes) and Linux
    // (4,095). Windows stores a link as a text file and takes it.
    if cfg!(unix) {
        cases.push((&long[..], "links on this system take at most"));
    }
    for (target, why) in cases {
        for skip in [false, true] {
            let mut files = Files::new();
            files.insert("a/readme.txt".into(), b"first block\n".to_vec());
            files.insert("game/0-text.bin".into(), text(3 * 1024 * 1024, 61));
            files.insert("game/m-link".into(), target.to_vec());
            files.insert("game/z-noise.bin".into(), noise(3 * 1024 * 1024, 62));
            files.insert("z/end.txt".into(), b"last block\n".to_vec());
            let tmp = TempDir::new().unwrap();
            let archive = build_modes(tmp.path(), &files, &[("game/m-link", LINK)]);
            let before = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
            let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
            if skip {
                args.push("--skip-damaged");
            }
            let run = hatchzip(&args, &stream_env(&[]));
            assert!(!run.status.success(), "{why}");
            let said = String::from_utf8_lossy(&run.stderr);
            assert!(said.contains(why), "{said}");
            assert!(!said.contains("does not go past damage"), "{said}");
            let j = journal(&archive);
            assert!(j["resume"].is_null(), "{why}: a point was taken: {j}");
            let len = j["committed_len"].as_u64().unwrap() as usize;
            assert!(
                fs::read(&archive).unwrap()[..] == before[..len],
                "{why}: the block changed"
            );
        }
    }
}

/// The same in a BCJ2 block, which 7-Zip made (`bcj2-badlink.7z`): the
/// link's target is read through BCJ2 by the check before anything of MAIN
/// is freed, and a target no system takes stops the run with the block
/// whole.
#[test]
fn a_bad_link_target_in_a_bcj2_block_is_found_before_anything_is_freed() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("bcj2.7z");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/src/archive/fixtures/7z/bcj2-badlink.7z"),
        &archive,
    )
    .unwrap();
    // Large enough, with the step knob, to be streamed: it has points.
    let check = check_json(&archive, &stream_env(&[]));
    assert!(
        check["solid_blocks"][0]["restart_points"].as_u64() > Some(0),
        "{check}"
    );
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &stream_env(&[]));
    assert!(!run.status.success());
    let said = String::from_utf8_lossy(&run.stderr);
    assert!(said.contains("not valid UTF-8"), "{said}");
    let j = journal(&archive);
    assert!(j["resume"].is_null(), "a point was taken: {j}");
    let len = j["committed_len"].as_u64().unwrap() as usize;
    assert!(
        fs::read(&archive).unwrap()[..] == before[..len],
        "the block changed"
    );
}

/// `check` on a half extracted archive maps the block from where the run
/// stopped, since the bytes before it are gone.
#[test]
fn check_maps_a_half_extracted_block_from_its_point() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    let (j, _) = crash_inside_a_file(&archive, &out);
    let report = check_json(&archive, &stream_env(&[]));
    let block = &report["solid_blocks"][0];
    assert!(block["no_restart_points_reason"].is_null(), "{report}");
    assert!(block["restart_points"].as_u64().unwrap() >= 1, "{report}");
    assert_eq!(block["restart_points_complete"], true, "{report}");
    // What it reports is what it followed: the block's output from the point.
    let output: u64 = files
        .iter()
        .filter(|(n, _)| n.starts_with("game/"))
        .map(|(_, d)| d.len() as u64)
        .sum();
    let rest = output - j["resume"]["stream"]["tar_pos"].as_u64().unwrap();
    assert_eq!(block["uncompressed_size_bytes"], rest, "{report}");
    assert_eq!(block["searched_uncompressed_size_bytes"], rest, "{report}");
}

#[test]
fn check_maps_a_half_extracted_bcj2_block_from_its_point() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/src/archive/fixtures/7z/bcj2-stream.7z");
    let mut output = 0u64;
    sevenz_rust2::ArchiveReader::open(&fixture, sevenz_rust2::Password::empty())
        .unwrap()
        .for_each_entries(|entry, _| {
            if !entry.is_directory() && entry.name().starts_with("game/") {
                output += entry.size();
            }
            Ok(true)
        })
        .unwrap();

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("bcj2.7z");
    fs::copy(&fixture, &archive).unwrap();
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_CRASH_AT", "stream-after-punch"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ]),
    );
    assert!(!crashed.status.success(), "expected simulated crash");
    let j = journal(&archive);
    let tar_pos = j["resume"]["stream"]["tar_pos"].as_u64().unwrap();
    assert!(tar_pos > 0, "{j}");

    let report = check_json(&archive, &stream_env(&[]));
    let block = &report["solid_blocks"][0];
    let rest = output - tar_pos;
    assert_eq!(block["uncompressed_size_bytes"], rest, "{report}");
}

/// The bytes past a resumed file's point count as free only as far as the
/// file occupies them: a tail with holes in it gives nothing back when it
/// is cut, and counting its length could spend the reserve.
///
/// Extending the part file by 256 MiB leaves a hole on APFS and ext4, which
/// occupies nothing, while NTFS allocates the whole extension of a file
/// that is not marked sparse, so cutting it gives the 256 MiB back there.
/// What the extension occupies is measured here the one way every system
/// allows, by the volume's free space before and after, and the credit may
/// not exceed what the file occupies past the point.
#[test]
fn a_sparse_tail_past_the_point_counts_only_what_it_occupies() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    let (j, part) = crash_inside_a_file(&archive, &out);
    let len = fs::metadata(&part).unwrap().len();
    // Cuts the part file back to its length, extends it by 256 MiB, and
    // returns what the extension took from the volume. It is left extended.
    let extend = || {
        let file = fs::OpenOptions::new().write(true).open(&part).unwrap();
        file.set_len(len).unwrap();
        file.sync_all().unwrap();
        let before = fs4::available_space(tmp.path()).unwrap();
        file.set_len(len + 256 * 1024 * 1024).unwrap();
        file.sync_all().unwrap();
        drop(file);
        before.saturating_sub(fs4::available_space(tmp.path()).unwrap())
    };
    let mut extension = extend();
    let big = 1u64 << 40;
    let big_s = big.to_string();
    let plan = check_json(&archive, &stream_env(&[("HATCHZIP_FREE", &big_s)]));
    let credited = plan["space_plan"]["available_bytes"].as_u64().unwrap() - big;
    let written = j["resume"]["written"].as_u64().unwrap();
    // Written past the point before the extension, and what the extension
    // took from the volume, with room for the volume's other writers.
    let past = len.next_multiple_of(4096) - written.next_multiple_of(4096);
    let slack = 32 * 1024 * 1024;
    // Another program freeing space between two samples makes the
    // extension look smaller than it is. That would have to happen in
    // every sample to fail the test: the largest of three is kept.
    for _ in 0..2 {
        if credited <= past + extension + slack {
            break;
        }
        extension = extension.max(extend());
    }
    assert!(
        credited <= past + extension + slack,
        "{credited} counted as free past the point; {past} written there before, and the \
         256 MiB extension took {extension} from the volume"
    );
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A file the archive gives no permissions at all, finished and renamed
/// before its block committed, is taken back on resume: its start is
/// checked against the point first, which needs reading it.
#[cfg(unix)]
#[test]
fn a_finished_file_without_permissions_is_taken_back() {
    use std::os::unix::fs::PermissionsExt;
    let mut files = Files::new();
    files.insert("a/readme.txt".into(), b"first block\n".to_vec());
    files.insert("game/0-text.bin".into(), text(3 * 1024 * 1024, 71));
    files.insert("game/z-locked.bin".into(), text(4 * 1024 * 1024 + 99, 72));
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    let tmp = TempDir::new().unwrap();
    let path = build_modes(tmp.path(), &files, &[("game/z-locked.bin", 0o100_000)]);
    let out = tmp.path().join("out");
    // The streamed block's commit is the second: the first takes the last
    // block and the entries without data.
    let crash = stream_env(&[
        ("HATCHZIP_CRASH_AT", "after-extract"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ]);
    assert!(!extract(&path, &out, &crash).status.success());
    let j = journal(&path);
    assert_eq!(
        j["resume"]["stream"]["at"]["file"]["path"], "game/z-locked.bin",
        "{j}"
    );
    let locked = out.join("game/z-locked.bin");
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&locked), 0);

    // Changed since: the resume refuses it, and leaves it as it was, with
    // no permissions.
    let open = |m| fs::set_permissions(&locked, fs::Permissions::from_mode(m)).unwrap();
    open(0o600);
    let mut bytes = fs::read(&locked).unwrap();
    bytes[0] ^= 0x01;
    fs::write(&locked, &bytes).unwrap();
    open(0o000);
    let run = extract(&path, &out, &stream_env(&[]));
    assert!(!run.status.success(), "a changed file was taken back");
    let said = String::from_utf8_lossy(&run.stderr);
    assert!(said.contains("not as this extraction left them"), "{said}");
    assert_eq!(mode(&locked), 0, "its mode was left opened up");
    open(0o600);
    bytes[0] ^= 0x01;
    fs::write(&locked, &bytes).unwrap();
    open(0o000);

    assert_ok(&extract(&path, &out, &stream_env(&[])));
    assert_eq!(mode(&locked), 0);
    open(0o600);
    assert_tree(&out, &files);
    assert_consumed(&path);
}

/// With writers (`--writers`, here `auto` given 4 by its debug knob), the
/// block's files of 1 MiB or more go to writer threads, and every resume
/// point first waits for them. Killed at every step of a point and while a
/// writer holds a file, a resumed run gives the same files, with writers
/// and without.
#[test]
fn writers_survive_a_crash_at_every_step_of_a_resume_point() {
    let files = files();
    let writers = ("HATCHZIP_WRITERS_AUTO", "4");
    for (point, afters) in [
        ("writers-in-flight", &["0", "1", "2"][..]),
        ("stream-after-sync", &["0", "3"]),
        ("stream-after-journal", &["0", "4"]),
        ("stream-after-punch", &["1", "6"]),
    ] {
        for (n, &after) in afters.iter().enumerate() {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path(), &files);
            let original = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let what = format!("{point}#{after}");
            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    writers,
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", after),
                ]),
            );
            assert!(aborted(&crashed), "{what} should have crashed");
            check_crashed(&archive, &original, point == "stream-after-punch", &what);
            let resume = match n % 2 {
                0 => stream_env(&[writers]),
                _ => stream_env(&[]),
            };
            assert_ok(&extract(&archive, &out, &resume));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// What a point claims of the file a writer has open is on disk before the
/// point is journaled, also when the writer is chunks behind its decoder
/// (`HATCHZIP_WRITER_DRAG`) and nothing reads the file back
/// (`HATCHZIP_NO_READ_BACK`): killed right after such a point, a resumed
/// run finds the file as long as the point says, and finishes.
#[test]
fn a_point_inside_a_dragged_writers_file_claims_only_what_is_written() {
    let files = files();
    let mut inside = 0;
    for after in ["0", "2", "4", "6"] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_WRITERS_AUTO", "4"),
                ("HATCHZIP_WRITER_DRAG", "huge.bin"),
                ("HATCHZIP_NO_READ_BACK", "1"),
                ("HATCHZIP_CRASH_AT", "stream-after-journal"),
                ("HATCHZIP_CRASH_AFTER", after),
            ]),
        );
        assert!(aborted(&crashed), "#{after} should have crashed");
        let j = journal(&archive);
        let point = &j["resume"]["stream"]["at"]["file"]["path"];
        if point.as_str().map(|p| p.replace('\\', "/")).as_deref() == Some(HUGE) {
            inside += 1;
        }
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
    assert!(inside >= 2, "only {inside} points fell inside {HUGE}");
}

/// A point claims the files finished before it, so it waits for their
/// writers to name them. Without the read back nothing else would notice a
/// point that did not wait: killed right after each point, with the writer
/// of mid.bin held back before it names it, a resumed run still gives
/// every file.
#[test]
fn a_point_waits_for_a_slow_writer() {
    let files = files();
    // huge.bin, before mid.bin, holds the first 9 points.
    for after in 8.. {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let after_s = after.to_string();
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_WRITERS_AUTO", "4"),
                ("HATCHZIP_WRITER_SLOW", "mid.bin"),
                ("HATCHZIP_NO_READ_BACK", "1"),
                ("HATCHZIP_CRASH_AT", "stream-after-journal"),
                ("HATCHZIP_CRASH_AFTER", &after_s),
            ]),
        );
        // Past the last point the run finishes.
        if !aborted(&crashed) {
            assert_ok(&crashed);
            assert_tree(&out, &files);
            break;
        }
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Crashing after a streamed solid block finishes files past its last resume
/// point leaves those files at their final paths while earlier block bytes are
/// already punched. Resuming compares them from the resume point (omitting the
/// Restore hint when one is changed, since Restore refuses active resume
/// points) and completes cleanly when they match.
#[test]
fn solid_resume_compares_files_finished_past_the_resume_point() {
    let mut files = files();
    files.insert("game/data/zzz-after.txt".into(), text(4096, 99));
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");

    // Block 0 (z/) commits first; block 1 (game/) streams with resume points
    // and crashes at after-extract before committing.
    let crashed = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ]),
    );
    assert!(!crashed.status.success(), "expected simulated crash");
    let j = journal(&archive);
    assert!(j["resume"]["stream"].is_object(), "{j}");

    let after = out.join("game/data/zzz-after.txt");
    assert!(
        after.exists(),
        "zzz-after.txt should be finished past the point"
    );
    let orig = fs::read(&after).unwrap();
    let mut edited = orig.clone();
    edited[0] ^= 0xff;
    fs::write(&after, &edited).unwrap();

    let refused = extract(&archive, &out, &stream_env(&[]));
    assert!(
        !refused.status.success(),
        "must refuse changed zzz-after.txt"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("zzz-after.txt"), "{stderr}");
    assert!(stderr.contains("does not match"), "{stderr}");
    assert!(
        !stderr.contains("Restore"),
        "should omit Restore hint while a resume point is active: {stderr}"
    );
    assert_eq!(fs::read(&after).unwrap(), edited);

    fs::write(&after, &orig).unwrap();
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}
