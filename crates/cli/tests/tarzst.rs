//! `.tar.zst`: one zstd stream of independent frames, extracted front to
//! back while the frames behind the decoder are punched away. Killed at
//! every step of a resume point, resumed, and compared byte for byte;
//! damaged; refused in place; kept whole without hole punching.
//!
//! `HATCHZIP_STREAM_STEP` shrinks the step between resume points to 256 KiB,
//! so with 1 MiB frames nearly every frame boundary is one of them.

mod common;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;

const STEP: &str = "262144";
const CHUNK: usize = 1024 * 1024;
const HUGE: &str = "game/data/huge.bin";

/// The sample files with a second one of several frames, so a run with
/// writers hands two files to them and points fall inside both.
fn files() -> Files {
    let mut files = sample_files();
    files.insert(HUGE.into(), noise(6_000_000, 61));
    files
}

fn tar_bytes(files: &Files) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_size(0);
    b.append_data(&mut dir.clone(), "./", std::io::empty())
        .unwrap();
    b.append_data(&mut dir, EMPTY_DIR, std::io::empty())
        .unwrap();
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        b.append_data(&mut h, name, data.as_slice()).unwrap();
    }
    b.into_inner().unwrap()
}

/// One independent zstd frame per chunk of the tar, each with its checksum,
/// what `pzstd` and concatenated files produce.
fn zstd(tar: &[u8], chunk: usize, check: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for part in tar.chunks(chunk) {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        enc.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(check))
            .unwrap();
        enc.write_all(part).unwrap();
        out.extend_from_slice(&enc.finish().unwrap());
    }
    out
}

fn build(dir: &Path, files: &Files) -> PathBuf {
    let path = dir.join("game.tar.zst");
    fs::write(&path, zstd(&tar_bytes(files), CHUNK, true)).unwrap();
    path
}

fn single_frame(dir: &Path, files: &Files) -> PathBuf {
    let path = dir.join("game.tar.zst");
    fs::write(&path, zstd(&tar_bytes(files), usize::MAX, true)).unwrap();
    path
}

/// One frame with a 128 KiB window, so points inside it come often: one
/// after the window and a MiB more are out.
fn single_frame_small_window(dir: &Path, files: &Files) -> PathBuf {
    let path = dir.join("game.tar.zst");
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    enc.window_log(17).unwrap();
    enc.include_checksum(true).unwrap();
    enc.write_all(&tar_bytes(files)).unwrap();
    fs::write(&path, enc.finish().unwrap()).unwrap();
    path
}

fn stream_env<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut env = vec![("HATCHZIP_STREAM_STEP", STEP)];
    env.extend_from_slice(extra);
    env
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/src/archive/fixtures/zst")
        .join(name)
}

fn copy_fixture(dir: &Path, name: &str) -> PathBuf {
    let archive = dir.join("game.tar.zst");
    fs::copy(fixture(name), &archive).unwrap();
    archive
}

#[test]
fn list_json_supports_tar_zst() {
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &sample_files());
    let before = fs::read(&archive).unwrap();

    assert_json_listing(&archive, &archive);

    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[test]
fn extracts_multi_frame_tar_byte_identical() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A frame boundary is a point even with a skippable frame in front of the
/// next one, as `pzstd` writes it.
#[test]
fn extracts_concatenated_and_skippable_frames() {
    let files = sample_files();
    let tar = tar_bytes(&files);
    let split = tar.len() / 2;
    let mut archive_bytes = zstd(&tar[..split], split, true);
    archive_bytes.extend_from_slice(&[0x50, 0x2A, 0x4D, 0x18, 4, 0, 0, 0, b'p', b'z', b's', b't']);
    archive_bytes.extend_from_slice(&zstd(&tar[split..], tar.len() - split, true));

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("game.tar.zst");
    fs::write(&archive, archive_bytes).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn real_pzstd_frames_extract() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_fixture(tmp.path(), "zst-pzstd.tar.zst");
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_eq!(
        fs::metadata(out.join("game/random.bin")).unwrap().len(),
        4 * 1024 * 1024
    );
    assert_eq!(
        fs::metadata(out.join("game/text.txt")).unwrap().len(),
        4 * 1024 * 1024
    );
    assert!(out.join("game/README.txt").is_file());
    assert_consumed(&archive);
}

#[test]
fn check_json_reports_in_place_refusal() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("game.tar.zst");
    fs::write(&archive, zstd(&tar_bytes(&files), usize::MAX, false)).unwrap();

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

    assert_eq!(run.status.code(), Some(1));
    assert!(!run.stderr.is_empty());

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];
    let plan = &result["space_plan"];

    assert!(result["error"].is_null());
    assert!(plan["fits_in_place"].is_null());
    assert!(plan["fits_with_archive_kept"].is_boolean());

    let refusal = plan["in_place_refusal_reason"].as_str().unwrap();
    assert!(refusal.contains("one zstd frame"), "{refusal}");
}

/// One frame, as the `zstd` CLI writes it, is freed from inside as it
/// decodes, between its blocks, and extracts when kept. `check` says the
/// space it needs in place is estimated.
#[test]
fn a_single_frame_is_freed_from_inside_and_extracts_when_kept() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = single_frame(tmp.path(), &files);
    let original = fs::read(&archive).unwrap();
    let check = hatchzip(
        &["check", archive.to_str().unwrap(), "--keep-free", "0"],
        &[],
    );
    assert_ok(&check);
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(text.contains("required space is estimated"), "{text}");
    let out = tmp.path().join("in-place");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
    assert_no_side_files(&archive);

    fs::write(&archive, &original).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-archive",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    ));
    assert_tree(&out, &files);
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert_no_side_files(&archive);
}

#[test]
fn frames_without_a_check_are_refused_in_place() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("game.tar.zst");
    fs::write(&archive, zstd(&tar_bytes(&files), CHUNK, false)).unwrap();
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("checksum"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert!(!out.exists());

    assert_ok(&hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-archive",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    ));
    assert_tree(&out, &files);
}

fn journal(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

fn resume_byte(archive: &Path) -> Option<u64> {
    journal(archive)["resume"]["bit"].as_u64().map(|b| b / 8)
}

/// What a crashed run must leave: the archive at its full length, the frame
/// header at the journaled point whole, and every byte from there on
/// untouched.
fn check_crashed(archive: &Path, original: &[u8], punched: bool, what: &str) {
    let now = fs::read(archive).unwrap();
    assert_eq!(
        now.len(),
        original.len(),
        "{what}: the archive was truncated"
    );
    for p in side_files(archive) {
        assert!(p.exists(), "{what}: {} is missing", p.display());
    }
    let j = journal(archive);
    if let Some(stream) = j["resume"]["stream"].as_object() {
        assert_eq!(stream["kind"], "zstd", "{what}: a point of the wrong codec");
    }
    let Some(byte) = resume_byte(archive) else {
        assert!(now == original, "{what}: changed with no resume point");
        return;
    };
    let byte = byte as usize;
    assert!(
        now[byte..] == original[byte..],
        "{what}: changed past the resume point"
    );
    if punched
        && std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some()
        && let Some(used) = allocated(archive)
    {
        let before = (original.len() as u64).next_multiple_of(4096);
        assert!(
            used + byte as u64 <= before + 2 * 65_536,
            "{what}: {used} of {} bytes still allocated past a punch to {byte}",
            original.len()
        );
    }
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

fn crash_at_every_point(build: impl Fn(&Path) -> PathBuf, files: &Files, afters: &[u32]) {
    for point in [
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        for after in afters {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let original = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let after_s = after.to_string();
            let what = format!("{point}#{after}");

            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after_s),
                ]),
            );
            assert!(!crashed.status.success(), "{what} should have crashed");
            check_crashed(&archive, &original, point == "stream-after-punch", &what);

            assert_ok(&extract(&archive, &out, &stream_env(&[])));
            assert_tree(&out, files);
            assert_consumed(&archive);
        }
    }
}

#[test]
fn multi_frame_runs_survive_crashes() {
    let files = sample_files();
    crash_at_every_point(|d| build(d, &files), &files, &[0, 1, 2]);
}

/// `list` and `check` offer `restore` only while it can still give the
/// archive back: before the first frame is released, not after.
#[test]
fn list_and_check_offer_restore_only_while_it_works() {
    let files = sample_files();
    for (point, restorable) in [("stream-after-journal", false), ("stream-after-sync", true)] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let crash = stream_env(&[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "0")]);
        assert!(!extract(&archive, &out, &crash).status.success());

        let list = hatchzip(&["list", archive.to_str().unwrap()], &[]);
        let check = hatchzip(
            &["check", archive.to_str().unwrap(), "--keep-free", "0"],
            &[],
        );
        for run in [&list, &check] {
            assert_ok(run);
            let text = String::from_utf8_lossy(&run.stdout);
            assert!(
                text.contains("Run `hatchzip extract` to finish"),
                "{point}: {text}"
            );
            assert_eq!(
                text.contains("or `hatchzip restore` to stop."),
                restorable,
                "{point}: {text}"
            );
        }
        let restore = hatchzip(&["restore", archive.to_str().unwrap()], &[]);
        assert_eq!(restore.status.success(), restorable, "{point}");
    }
}

/// Once a frame was punched, the stream can't be put back together. Before
/// the first point nothing was released, and restore leaves the archive.
#[test]
fn restore_refuses_a_partly_freed_tar_zst() {
    let files = sample_files();
    for (point, after, refused) in [
        ("stream-after-punch", "1", true),
        ("stream-after-journal", "0", true),
        ("stream-after-sync", "0", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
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
        if !refused {
            assert_ok(&run);
            assert_eq!(fs::read(&archive).unwrap(), original);
            for p in side_files(&archive) {
                assert!(!p.exists());
            }
            assert_ok(&extract(&archive, &out, &[]));
            assert_tree(&out, &files);
            continue;
        }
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

#[test]
fn damage_is_refused_before_anything_is_touched() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let good = zstd(&tar_bytes(&files), CHUNK, true);
    let mut bad_check = good.clone();
    let middle = bad_check.len() / 2;
    bad_check[middle] ^= 0xFF;
    let mut truncated = good.clone();
    truncated.truncate(truncated.len() - 8);
    // A damaged first magic is indistinguishable from a file that is not
    // zstd at all; the unit tests cover that refusal.
    for (name, bytes) in [("bad-check", bad_check), ("truncated", truncated)] {
        let archive = tmp.path().join(format!("{name}.tar.zst"));
        fs::write(&archive, &bytes).unwrap();
        let out = tmp.path().join(format!("{name}-out"));
        let run = extract(&archive, &out, &[]);
        assert!(!run.status.success(), "{name}");
        assert_eq!(run.status.code(), Some(4), "{name}: reported as damaged");
        assert_eq!(fs::read(&archive).unwrap(), bytes, "{name}: changed");
        assert!(!out.exists(), "{name}: output was created");
        assert_no_side_files(&archive);
    }
}

/// A zstd file that is not a tar is the one file it holds, in place from
/// inside its one frame, and when kept.
#[test]
fn a_plain_zstd_file_extracts_as_one_file_in_place_and_when_kept() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("notes.zst");
    fs::write(&archive, zstd(b"not a tar archive\n", usize::MAX, true)).unwrap();
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("in-place");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("notes")).unwrap(), b"not a tar archive\n");
    assert_consumed(&archive);

    fs::write(&archive, &original).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-archive",
            "--yes",
        ],
        &[],
    ));
    assert_eq!(fs::read(out.join("notes")).unwrap(), b"not a tar archive\n");
    assert_eq!(fs::read(&archive).unwrap(), original);
}

#[test]
fn a_dictionary_frame_is_unsupported() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_fixture(tmp.path(), "zst-dict.tar.zst");
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("dictionary"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert!(!out.exists());
    assert_no_side_files(&archive);
}

/// A split set is cut at arbitrary byte boundaries, including inside a
/// frame; any volume names the whole set.
#[test]
fn a_split_set_extracts_from_any_volume() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path().join("game.tar.zst");
    fs::write(&base, fs::read(fixture("zst-two.tar.zst")).unwrap()).unwrap();
    let bytes = fs::read(&base).unwrap();
    let volumes = split(&bytes, &base, 3);
    fs::remove_file(&base).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&volumes[2], &out, &stream_env(&[])));
    assert_eq!(
        fs::metadata(out.join("game/data/random.bin"))
            .unwrap()
            .len(),
        128 * 1024
    );
    assert_eq!(
        fs::metadata(out.join("game/data/text.txt")).unwrap().len(),
        128 * 1024
    );
    assert!(out.join("game/README.txt").is_file());
    assert_consumed(&volumes[0]);
    for volume in &volumes {
        assert!(!volume.exists(), "{} remains", volume.display());
    }
}

#[test]
fn crashing_again_and_again_inside_one_tar_zst_entry_is_harmless() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    // Frames of 256 KiB, one point each, so five runs of two points each
    // still end inside the stream.
    let archive = tmp.path().join("game.tar.zst");
    fs::write(&archive, zstd(&tar_bytes(&files), CHUNK / 4, true)).unwrap();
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
    // Every run got further, and some stopped inside big.pak, the first
    // file of several frames: a frame boundary in its data, past what an
    // earlier run already wrote, which a resume continues from.
    let bits: Vec<u64> = points.iter().map(|p| p["bit"].as_u64().unwrap()).collect();
    assert!(bits.windows(2).all(|w| w[0] < w[1]), "{bits:?}");
    let inside = |p: &serde_json::Value| {
        p["stream"]["at"]["file"]["path"]
            .as_str()
            .is_some_and(|s| s.replace('\\', "/") == "game/data/big.pak")
    };
    assert!(
        points
            .iter()
            .any(|p| p["written"].as_u64().unwrap() > 0 && inside(p)),
        "no point inside big.pak: {points:?}"
    );
    // The last run goes on without the knobs: one step of 256 MiB.
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Damage past the last resume point, found when a crashed run resumes:
/// the resume stops before changing anything, keeps the journal and the
/// half-written file, and once the archive is whole again it finishes.
#[test]
fn damage_found_on_resume_loses_no_progress() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    let crash = stream_env(&[
        ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ("HATCHZIP_CRASH_AFTER", "4"),
    ]);
    assert!(!extract(&archive, &out, &crash).status.success());
    let journal_before = fs::read(&side_files(&archive)[0]).unwrap();
    assert_eq!(journal(&archive)["resume"]["stream"]["kind"], "zstd");
    let byte = resume_byte(&archive).unwrap() as usize;

    let mut bytes = fs::read(&archive).unwrap();
    let at = bytes.len() - 20_000;
    assert!(at > byte);
    let saved = bytes[at..at + 64].to_vec();
    for b in &mut bytes[at..at + 64] {
        *b ^= 0x5A;
    }
    fs::write(&archive, &bytes).unwrap();

    let run = extract(&archive, &out, &stream_env(&[]));
    assert_eq!(
        run.status.code(),
        Some(4),
        "reported as damaged: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(fs::read(&archive).unwrap(), bytes, "the archive changed");
    assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal_before);
    let part = journal(&archive)["resume"]["stream"]["at"]["file"]["path"]
        .as_str()
        .map(|p| out.join(format!("{p}.hatchzip-part")));
    if let Some(part) = part {
        assert!(part.exists(), "{} is gone", part.display());
    }

    bytes[at..at + 64].copy_from_slice(&saved);
    fs::write(&archive, &bytes).unwrap();
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// On a filesystem that can't punch holes, the archive stays whole until
/// the end, and a crash still resumes from the last point.
#[test]
fn without_hole_punching_a_tar_zst_is_kept_whole_and_still_resumes() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let crash = stream_env(&[
        ("HATCHZIP_NO_PUNCH", "1"),
        ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ("HATCHZIP_CRASH_AFTER", "3"),
    ]);
    assert!(!extract(&archive, &out, &crash).status.success());
    assert!(resume_byte(&archive).is_some());
    assert_eq!(fs::read(&archive).unwrap(), original, "punched anyway");
    if let Some(used) = allocated(&archive) {
        assert!(used >= original.len() as u64 / 4096 * 4096);
    }
    assert_ok(&extract(
        &archive,
        &out,
        &stream_env(&[("HATCHZIP_NO_PUNCH", "1")]),
    ));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Every file finished since the last resume point, and the stretch of the
/// open one, is read back before the next point is journaled and the
/// frames behind it are freed. One that was removed, cut short or replaced
/// by then stops the run with the last good point in force, and the next
/// run writes it again from there.
#[test]
fn a_file_changed_before_a_tar_zst_point_frees_nothing_past_the_last_one() {
    let files = files();
    let part = format!("{HUGE}.hatchzip-part");
    let first = "game/config/settings.ini";
    let last = "game/naïve résumé/日本語.txt";
    let cases = [
        // Finished before any point, so none is in force yet.
        (
            "HATCHZIP_REPLACE_AFTER_EXTRACT",
            first,
            "0",
            "does not read back",
        ),
        ("HATCHZIP_REMOVE_AFTER_EXTRACT", first, "0", "disappeared"),
        // Open across several points: only its last stretch is redone.
        (
            "HATCHZIP_TRUNCATE_AFTER_EXTRACT",
            part.as_str(),
            "2",
            "changed while it was extracted",
        ),
        (
            "HATCHZIP_REPLACE_AFTER_EXTRACT",
            part.as_str(),
            "2",
            "does not read back",
        ),
        // The last file of the stream, checked at the final commit or at
        // the point just before it.
        ("HATCHZIP_REMOVE_AFTER_EXTRACT", last, "0", "disappeared"),
        (
            "HATCHZIP_REPLACE_AFTER_EXTRACT",
            last,
            "0",
            "does not read back",
        ),
    ];
    for (knob, on_disk, after, says) in cases {
        let what = format!("{knob}={on_disk}#{after}");
        let name = on_disk.trim_end_matches(".hatchzip-part");
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");

        let run = extract(
            &archive,
            &out,
            &stream_env(&[(knob, on_disk), ("HATCHZIP_CHANGE_AFTER", after)]),
        );
        let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
        assert!(!run.status.success(), "{what}: the run should have stopped");
        assert!(stderr.contains(name), "{what}: {stderr}");
        assert!(stderr.contains(says), "{what}: {stderr}");
        check_crashed(&archive, &original, false, &what);
        assert_eq!(
            resume_byte(&archive).is_some(),
            name != first,
            "{what}: the wrong point is in force"
        );

        if knob == "HATCHZIP_REPLACE_AFTER_EXTRACT" && !on_disk.ends_with(".hatchzip-part") {
            let refused = extract(&archive, &out, &stream_env(&[]));
            assert!(!refused.status.success(), "{what}: should refuse on resume");
            let err = String::from_utf8_lossy(&refused.stderr).replace('\\', "/");
            assert!(err.contains(name), "{what}: {err}");
            assert!(err.contains("does not match"), "{what}: {err}");
            fs::remove_file(out.join(name)).unwrap();
        }
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// With writers (`--writers`, here `auto` given 4 by its debug knob), the
/// files of 1 MiB or more go to writer threads, and every resume point
/// first waits for them. Killed at every step of a point and while a
/// writer holds a file, a resumed run gives the same files, with writers
/// and without.
#[test]
fn writers_survive_a_crash_at_every_step_of_a_tar_zst_resume_point() {
    let files = files();
    let writers = ("HATCHZIP_WRITERS_AUTO", "4");
    for (point, afters) in [
        ("writers-in-flight", &[0u32, 1][..]),
        ("stream-after-sync", &[0, 1, 4]),
        ("stream-after-journal", &[0, 2, 5]),
        ("stream-after-punch", &[0, 3]),
    ] {
        for &after in afters {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path(), &files);
            let original = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let after_s = after.to_string();
            let what = format!("{point}#{after}");
            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    writers,
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after_s),
                ]),
            );
            assert!(aborted(&crashed), "{what} should have crashed");
            check_crashed(&archive, &original, point == "stream-after-punch", &what);
            let resume = match after % 2 {
                0 => stream_env(&[writers]),
                _ => stream_env(&[]),
            };
            assert_ok(&extract(&archive, &out, &resume));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A writer that fails on a file a point already claims the start of: the
/// run stops with nothing more cut, the part file keeps what the point
/// claims, and the next run continues from the point to the same files.
#[test]
fn a_writer_failing_past_a_tar_zst_point_keeps_the_part_file() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path(), &files);
    let out = tmp.path().join("out");
    // huge.bin is 6 MB, with a point at every frame of it; its writer
    // fails a few points in, its chunks being zstd's blocks of 128 KiB.
    let failed = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_WRITERS_AUTO", "4"),
            ("HATCHZIP_WRITER_FULL", "huge.bin"),
            ("HATCHZIP_WRITER_FULL_AFTER", "20"),
        ]),
    );
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert_eq!(failed.status.code(), Some(1), "{said}");
    assert!(said.contains("not enough disk space"), "{said}");
    let part = out.join(format!("{HUGE}.hatchzip-part"));
    let journal = journal(&archive);
    let claimed = journal["resume"]["written"].as_u64().unwrap_or(0);
    assert!(claimed > 0, "no point inside the file: {journal}");
    let at = journal["resume"]["stream"]["at"]["file"]["path"].as_str();
    assert_eq!(at.map(|p| p.replace('\\', "/")).as_deref(), Some(HUGE));
    let kept = fs::read(&part).unwrap();
    assert!(kept.len() as u64 >= claimed);
    assert!(kept[..claimed as usize] == files[HUGE][..claimed as usize]);
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// What a point claims of the file a writer has open is on disk before the
/// point is journaled, also when the writer is chunks behind its decoder
/// (`HATCHZIP_WRITER_DRAG`) and nothing reads the file back
/// (`HATCHZIP_NO_READ_BACK`): killed right after such a point, a resumed
/// run finds the file as long as the point says, and finishes.
#[test]
fn a_tar_zst_point_inside_a_dragged_writers_file_claims_only_what_is_written() {
    let files = files();
    let mut inside = 0;
    for after in 2.. {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let after_s = after.to_string();
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_WRITERS_AUTO", "4"),
                ("HATCHZIP_WRITER_DRAG", "huge.bin"),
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
        let at = journal(&archive)["resume"]["stream"]["at"]["file"]["path"]
            .as_str()
            .map(|p| p.replace('\\', "/"));
        if at.as_deref() == Some(HUGE) {
            inside += 1;
        }
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
    assert!(inside >= 3, "only {inside} points fell inside {HUGE}");
}

/// One frame holding the whole tar. Points are taken between its blocks,
/// with the decoder state in a snapshot file, so a crash at any step
/// resumes from inside the frame.
#[test]
fn a_single_frame_tar_zst_is_freed_from_inside_and_survives_crashes() {
    let files = files();
    crash_at_every_point(|d| single_frame_small_window(d, &files), &files, &[0, 2, 4]);
    // Saving the state comes before the steps every point has: a crash
    // there leaves the point before in force, with its own snapshot file.
    for after in [0u32, 2] {
        let tmp = TempDir::new().unwrap();
        let archive = single_frame_small_window(tmp.path(), &files);
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let what = format!("stream-after-state#{after}");
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_CRASH_AT", "stream-after-state"),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ]),
        );
        assert!(!crashed.status.success(), "{what}");
        check_crashed(&archive, &original, false, &what);
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
        assert_no_side_files(&archive);
    }
}

/// A point inside the frame is journaled at version 17 with the snapshot
/// file that holds its decoder state and the frame's XXH64 so far. Without
/// that file, or with it changed or cut short, a resume is refused before
/// anything is touched, and with it put back it goes on.
#[test]
fn a_missing_or_changed_snapshot_file_stops_the_resume_unchanged() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = single_frame_small_window(tmp.path(), &files);
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_CRASH_AT", "stream-after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ]),
    );
    assert!(!crashed.status.success());
    let j = journal(&archive);
    assert_eq!(j["version"], 17, "{j}");
    let inside = &j["resume"]["stream"]["inside"];
    assert!(
        inside["xxh64"].as_str().is_some_and(|h| !h.is_empty()),
        "{j}"
    );
    let slot = inside["slot"].as_u64().expect("a point inside the frame") as usize;
    let state = state_files(&archive)[slot].clone();
    let saved = fs::read(&state).unwrap();
    assert_eq!(saved.len() as u64, inside["len"].as_u64().unwrap());

    let unchanged = |what: &str| {
        let before = (fs::read(&archive).unwrap(), journal(&archive));
        let run = extract(&archive, &out, &stream_env(&[]));
        assert!(!run.status.success(), "{what}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            stderr.contains(&*state.to_string_lossy()),
            "{what}: {stderr}"
        );
        assert!(stderr.contains("nothing was modified"), "{what}: {stderr}");
        assert!(
            before == (fs::read(&archive).unwrap(), journal(&archive)),
            "{what}"
        );
    };
    let mut changed = saved.clone();
    changed[saved.len() / 2] ^= 1;
    fs::write(&state, &changed).unwrap();
    unchanged("changed");
    fs::write(&state, &saved[..saved.len() - 1]).unwrap();
    unchanged("cut short");
    fs::remove_file(&state).unwrap();
    unchanged("missing");
    // Restore never decodes from the point, so it does not need the file:
    // it refuses a partly freed tar.zst for its own reason.
    let run = hatchzip(&["restore", archive.to_str().unwrap()], &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("cannot be restored"), "{stderr}");
    assert!(!stderr.contains(&*state.to_string_lossy()), "{stderr}");

    fs::write(&state, &saved).unwrap();
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
    assert_no_side_files(&archive);
}

/// Kept whole, a one-frame archive frees nothing, so it decodes with
/// libzstd, takes no point inside its frame and writes no state file.
#[test]
fn a_kept_single_frame_tar_zst_writes_no_state() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = single_frame_small_window(tmp.path(), &files);
    let original = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let a = archive.to_str().unwrap();
    let o = out.to_str().unwrap();
    let args = ["extract", a, "-o", o, "--keep-archive", "--yes"];
    let run = hatchzip(
        &args,
        &stream_env(&[("HATCHZIP_CRASH_AT", "stream-after-state")]),
    );
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert_no_side_files(&archive);
}

/// A snapshot that reads back differently from what was written is never
/// journaled: no point is taken inside the frame, and the run goes on to
/// the end, freeing nothing more.
#[test]
fn a_snapshot_that_fails_its_check_is_never_trusted_and_the_run_goes_on() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = single_frame_small_window(tmp.path(), &files);
    let out = tmp.path().join("out");
    let run = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_SPOIL_STATE", "1"),
            ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ]),
    );
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_consumed(&archive);
    assert_no_side_files(&archive);
}

/// A link planted where a snapshot file goes is replaced by the file, never
/// written through.
#[cfg(unix)]
#[test]
fn a_link_at_a_snapshot_file_name_is_not_written_through() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = single_frame_small_window(tmp.path(), &files);
    let victim = tmp.path().join("victim.txt");
    fs::write(&victim, b"keep me").unwrap();
    for state in state_files(&archive) {
        std::os::unix::fs::symlink(&victim, &state).unwrap();
    }
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_CRASH_AT", "stream-after-punch"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ]),
    );
    assert!(!crashed.status.success());
    assert_eq!(fs::read(&victim).unwrap(), b"keep me");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_eq!(fs::read(&victim).unwrap(), b"keep me");
    assert_no_side_files(&archive);
}

/// The real one-frame fixture, as the `zstd` CLI wrote it, extracts in
/// place. One written with `--long=27` names a 128 MiB window, over what a
/// point inside the frame may hold, and is refused in place saying so.
#[test]
fn real_one_frame_extracts_in_place_and_a_long_window_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_fixture(tmp.path(), "zst-one.tar.zst");
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert!(out.join("game/README.txt").is_file());
    assert_consumed(&archive);
    assert_no_side_files(&archive);

    let archive = copy_fixture(tmp.path(), "zst-long27.tar.zst");
    let original = fs::read(&archive).unwrap();
    let run = extract(&archive, &tmp.path().join("long"), &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("window (zstd --long), which needs too much room to resume"),
        "{stderr}"
    );
    assert!(stderr.contains("--keep-archive"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert_no_side_files(&archive);
}
