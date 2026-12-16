//! Large entries extracted while their own archive bytes are freed: killed
//! at every step of a resume point, resumed, and compared byte for byte.
//!
//! `HATCHZIP_STREAM_STEP` shrinks the step between resume points to 2 MiB,
//! so a 24 MB entry crosses a dozen of them, and makes every entry of at
//! least two steps take the streaming path even when it would fit whole.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

const STEP: &str = "2097152";
const HUGE: &str = "game/data/huge.bin";

fn files() -> Files {
    let mut files = sample_files();
    files.insert(HUGE.into(), noise(24_000_000, 9));
    files
}

/// Text-like data with bursts of noise: deflate gives it Huffman blocks
/// whose matches reach back across block boundaries, and stored blocks in
/// between, so resuming needs the window and the exact bit position.
fn text(len: usize) -> Vec<u8> {
    let words: Vec<&str> = "hatch every byte of the archive back into files while the disk \
        stays nearly full and a crash at any moment loses nothing 42 1337 zran"
        .split(' ')
        .collect();
    let bursts = noise(len / 50 + 1, 77);
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut out = Vec::with_capacity(len + 64);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(words[(x % words.len() as u64) as usize].as_bytes());
        out.push(if x & 0x700 == 0 { b'\n' } else { b' ' });
        if x & 0x3FFF == 0 {
            let at = (x as usize >> 20) % (bursts.len() - 600);
            out.extend_from_slice(&bursts[at..at + 600]);
        }
    }
    out.truncate(len);
    out
}

fn deflate_files() -> Files {
    let mut files = sample_files();
    files.insert(HUGE.into(), text(40_000_000));
    files
}

/// How many bytes the huge entry takes in a ZIP archive.
fn packed_size(archive: &Path) -> u64 {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    zip.by_name(HUGE).unwrap().compressed_size()
}

/// `method` is used for the huge entry; the rest are stored or deflated in
/// turn, so the ordinary path runs alongside.
fn build_zip(dir: &Path, files: &Files, method: CompressionMethod) -> PathBuf {
    build_zip_as(dir, files, method, None)
}

/// The same, with the huge entry given `mode` as its Unix permissions.
fn build_zip_as(
    dir: &Path,
    files: &Files,
    method: CompressionMethod,
    mode: Option<u32>,
) -> PathBuf {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory("game/saves/", SimpleFileOptions::default())
        .unwrap();
    for (i, (name, data)) in files.iter().enumerate() {
        let m = if name == HUGE {
            method
        } else if i % 2 == 0 {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let mut options = SimpleFileOptions::default().compression_method(m);
        if let Some(mode) = mode.filter(|_| name == HUGE) {
            options = options.unix_permissions(mode);
        }
        zip.start_file(name, options).unwrap();
        zip.write_all(data).unwrap();
    }
    let path = dir.join("game.zip");
    fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    path
}

fn build_tar(dir: &Path, files: &Files) -> PathBuf {
    let mut b = tar::Builder::new(Vec::new());
    let mut dir_header = tar::Header::new_gnu();
    dir_header.set_entry_type(tar::EntryType::Directory);
    dir_header.set_mode(0o755);
    dir_header.set_size(0);
    b.append_data(&mut dir_header, EMPTY_DIR, std::io::empty())
        .unwrap();
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        b.append_data(&mut h, name, data.as_slice()).unwrap();
    }
    let path = dir.join("game.tar");
    fs::write(&path, b.into_inner().unwrap()).unwrap();
    path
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

fn stream_env<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut env = vec![
        ("HATCHZIP_STREAM_STEP", STEP),
        ("HATCHZIP_BATCH_ENTRIES", "1"),
    ];
    env.extend_from_slice(extra);
    env
}

/// Kills a run at each step of a resume point, after `after` earlier points,
/// then resumes it and checks the result. `packed` gives the huge entry's
/// size in the archive.
fn crash_inside_the_entry(
    build: impl Fn(&Path) -> PathBuf,
    files: &Files,
    packed: impl Fn(&Path) -> u64,
) {
    for point in [
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        for after in [0u32, 3, 9] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let packed = packed(&archive);
            let out = tmp.path().join("out");
            let after_s = after.to_string();

            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after_s),
                ]),
            );
            assert!(
                !crashed.status.success(),
                "{point}#{after} should have crashed"
            );
            // Entries above the huge one were committed and truncated away;
            // the huge one keeps its full extent while it streams.
            let len = fs::metadata(&archive).unwrap().len();
            assert!(
                len > packed,
                "{point}#{after}: the archive was cut to {len} mid-entry"
            );
            // A point that was journaled and then punched has given back
            // the archive bytes behind it: at least `after + 1` steps of
            // output, less what compression saved, give or take 10%.
            if point == "stream-after-punch"
                && let Some(used) = allocated(&archive)
            {
                let size = files[HUGE].len() as u64;
                let per_step = 2_097_152 * packed / size * 9 / 10;
                let freed = (after as u64 + 1) * per_step - 2 * 65_536;
                assert!(
                    used + freed <= len.next_multiple_of(4096),
                    "{point}#{after}: {used} of {len} bytes still allocated"
                );
            }
            for p in side_files(&archive) {
                assert!(p.exists(), "{point}#{after}: {} is missing", p.display());
            }

            assert_ok(&extract(&archive, &out, &stream_env(&[])));
            assert_tree(&out, files);
            assert_consumed(&archive);
        }
    }
}

fn zstd_files() -> Files {
    let mut bytes = noise(12 * 1024 * 1024, 9);
    // Force compressed blocks with matches, not just a frame of raw data.
    for chunk in bytes.chunks_exact_mut(1024) {
        chunk[920..].fill(0);
    }
    [(HUGE.to_owned(), bytes)].into_iter().collect()
}

#[test]
fn zstd_resumes_at_every_step_of_a_point_in_one_frame() {
    let files = zstd_files();
    for point in [
        "stream-before-sync",
        "stream-after-sync",
        "stream-before-journal",
        "stream-after-journal",
        "stream-before-punch",
        "stream-after-punch",
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build_zip(tmp.path(), &files, CompressionMethod::Zstd);
        let original = fs::read(&archive).unwrap();
        let end = data_end(&archive);
        let out = tmp.path().join("out");
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "1")]),
        );
        assert!(!crashed.status.success(), "{point}");
        let cut = check_stopped(&archive, &original, end, point).unwrap();
        let saved = journal(&archive);
        assert_eq!(saved["version"], 19);
        assert!(
            saved["resume"]["zstd"]["seed"]
                .as_array()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(cut < end);
        let now = fs::read(&archive).unwrap();
        assert!(now[..cut as usize] != original[..cut as usize]);
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

#[test]
fn zstd_refuses_a_changed_point_before_punching_again() {
    let files = zstd_files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Zstd);
    let out = tmp.path().join("out");
    let path = &side_files(&archive)[0];
    for _ in 0..2 {
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[("HATCHZIP_CRASH_AT", "stream-after-punch")]),
        );
        assert!(!crashed.status.success());
        let original = journal(&archive);
        let before = fs::read(&archive).unwrap();
        for field in [
            "/version",
            "/resume/bit",
            "/resume/zstd/seal/0",
            "/resume/zstd/seed/0/0",
        ] {
            let mut changed = original.clone();
            let value = changed.pointer_mut(field).unwrap();
            *value = (value.as_u64().unwrap() ^ 1).into();
            fs::write(path, serde_json::to_vec(&changed).unwrap()).unwrap();
            let stopped = extract(&archive, &out, &stream_env(&[]));
            assert!(!stopped.status.success() && !aborted(&stopped), "{field}");
            assert!(fs::read(&archive).unwrap() == before);
        }
        fs::write(path, serde_json::to_vec(&original).unwrap()).unwrap();
    }
    assert_ok(&extract(
        &archive,
        &out,
        &stream_env(&[("HATCHZIP_NO_PUNCH", "1")]),
    ));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn zstd_only_counts_verified_savings_on_a_punching_volume() {
    let files = zstd_files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Zstd);
    let original = fs::read(&archive).unwrap();
    let whole = needed(&archive, &stream_env(&[("HATCHZIP_NO_PUNCH", "1")]));
    let partial = needed(&archive, &stream_env(&[]));
    assert!(partial < whole && whole >= files[HUGE].len() as f64);
    let out = tmp.path().join("out");
    let stopped = extract(&archive, &out, &stream_env(&[("HATCHZIP_FREE", "1000000")]));
    assert!(!stopped.status.success());
    assert!(fs::read(&archive).unwrap() == original);
    let mut broken = original.clone();
    broken[data_end(&archive) as usize - 128] ^= 1;
    fs::write(&archive, &broken).unwrap();
    assert!(needed(&archive, &stream_env(&[])) >= files[HUGE].len() as f64);
    assert!(fs::read(&archive).unwrap() == broken);
}

#[test]
fn a_stored_zip_entry_frees_space_as_it_goes_and_survives_crashes() {
    let files = files();
    crash_inside_the_entry(
        |d| build_zip(d, &files, CompressionMethod::Stored),
        &files,
        packed_size,
    );
}

#[test]
fn a_tar_entry_frees_space_as_it_goes_and_survives_crashes() {
    let files = files();
    let size = files[HUGE].len() as u64;
    crash_inside_the_entry(|d| build_tar(d, &files), &files, |_| size);
}

#[test]
fn a_deflated_zip_entry_frees_space_as_it_goes_and_survives_crashes() {
    let files = deflate_files();
    crash_inside_the_entry(
        |d| build_zip(d, &files, CompressionMethod::Deflated),
        &files,
        packed_size,
    );
}

/// Damage inside a streamed entry stops the run, and since the bytes before
/// the last point are gone, the half-written file and its point stay for a
/// later run rather than being thrown away.
#[test]
fn damage_inside_a_streamed_entry_keeps_its_progress() {
    let files = deflate_files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Deflated);
    let mut bytes = fs::read(&archive).unwrap();
    // Late in the entry's data, past several resume points.
    let at = bytes.len() / 2 + bytes.len() / 4;
    for b in &mut bytes[at..at + 64] {
        *b ^= 0x5A;
    }
    fs::write(&archive, bytes).unwrap();
    let out = tmp.path().join("out");

    let run = extract(&archive, &out, &stream_env(&[]));
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("huge.bin"), "{stderr}");
    assert!(out.join(format!("{HUGE}.hatchzip-part")).exists());
    for p in side_files(&archive) {
        assert!(p.exists());
    }
    // Trying again fails the same way, and still loses nothing.
    assert!(!extract(&archive, &out, &stream_env(&[])).status.success());
    assert!(out.join(format!("{HUGE}.hatchzip-part")).exists());
}

/// The commit at the end of a streamed entry goes through the same two crash
/// points as every batch.
#[test]
fn crashes_around_the_final_commit_of_a_streamed_entry() {
    let files = files();
    for point in ["after-extract", "after-journal"] {
        for after in 0..6 {
            let tmp = TempDir::new().unwrap();
            let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
            let out = tmp.path().join("out");
            let after = after.to_string();
            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ]),
            );
            assert!(!crashed.status.success(), "{point}#{after}");
            assert_ok(&extract(&archive, &out, &stream_env(&[])));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

fn journal(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

/// Where the huge entry's data ends in a ZIP archive.
fn data_end(archive: &Path) -> u64 {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let entry = zip.by_name(HUGE).unwrap();
    entry.data_start().unwrap() + entry.compressed_size()
}

/// What a run that stopped inside the huge entry must leave: the entry at
/// its full extent, and every byte from the resume point in force on as it
/// was, or all of it when no point is. Returns the byte that point restarts
/// in.
fn check_stopped(archive: &Path, original: &[u8], end: u64, what: &str) -> Option<u64> {
    for p in side_files(archive) {
        assert!(p.exists(), "{what}: {} is missing", p.display());
    }
    let now = fs::read(archive).unwrap();
    assert!(
        now.len() as u64 >= end,
        "{what}: the archive was cut to {} inside an entry that ends at {end}",
        now.len()
    );
    let byte = journal(archive)["resume"]["bit"].as_u64().map(|b| b / 8);
    let from = byte.unwrap_or(0) as usize;
    assert!(
        now[from..] == original[from..now.len()],
        "{what}: the archive changed past the resume point"
    );
    byte
}

/// A streamed file is read back at every resume point, before the point is
/// journaled and the archive bytes behind it are freed. One that was cut
/// short or replaced by then stops the run with the last good point still in
/// force, and the next run writes that stretch again.
#[test]
fn a_streamed_entry_changed_before_a_resume_point_frees_nothing_past_the_last_one() {
    let part = format!("{HUGE}.hatchzip-part");
    let cases = [
        (
            "HATCHZIP_TRUNCATE_AFTER_EXTRACT",
            "changed while it was extracted",
        ),
        ("HATCHZIP_REPLACE_AFTER_EXTRACT", "does not read back"),
    ];
    let archives = [
        (files(), CompressionMethod::Stored),
        (deflate_files(), CompressionMethod::Deflated),
    ];
    for (files, method) in &archives {
        for (knob, says) in cases {
            // With no point journaled yet, and with three.
            for after in ["0", "3"] {
                let what = format!("{method:?} {knob}#{after}");
                let tmp = TempDir::new().unwrap();
                let archive = build_zip(tmp.path(), files, *method);
                let original = fs::read(&archive).unwrap();
                let end = data_end(&archive);
                let out = tmp.path().join("out");

                let run = extract(
                    &archive,
                    &out,
                    &stream_env(&[(knob, &part), ("HATCHZIP_CHANGE_AFTER", after)]),
                );
                let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
                assert!(!run.status.success(), "{what}: the run should have stopped");
                assert!(stderr.contains(HUGE), "{what}: {stderr}");
                assert!(stderr.contains(says), "{what}: {stderr}");
                let point = check_stopped(&archive, &original, end, &what);
                assert_eq!(
                    point.is_some(),
                    after != "0",
                    "{what}: a point was journaled for output that failed its check"
                );

                assert_ok(&extract(&archive, &out, &stream_env(&[])));
                assert_tree(&out, files);
                assert_consumed(&archive);
            }
        }
    }
}

/// At the commit, the stretch since the last point is all the archive still
/// holds of a streamed file. A file replaced by then is cut back to that
/// point by the next run and finished again.
#[test]
fn a_streamed_entry_replaced_before_its_commit_is_finished_again() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
    let original = fs::read(&archive).unwrap();
    let end = data_end(&archive);
    let out = tmp.path().join("out");

    let run = extract(
        &archive,
        &out,
        &stream_env(&[("HATCHZIP_REPLACE_AFTER_EXTRACT", HUGE)]),
    );
    let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    assert!(!run.status.success(), "the run should have stopped");
    assert!(stderr.contains(HUGE), "{stderr}");
    assert!(stderr.contains("does not read back"), "{stderr}");
    let point = check_stopped(&archive, &original, end, "replaced");
    assert!(point.is_some(), "the last point should still be in force");

    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A streamed file that is gone at its commit can't be extracted again: the
/// archive bytes behind all but its last stretch are freed. The run stops
/// without cutting anything more and says to put the file back, and once it
/// is back the next run finishes it.
#[test]
fn a_streamed_entry_removed_before_its_commit_waits_for_the_file_to_come_back() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
    let original = fs::read(&archive).unwrap();
    let end = data_end(&archive);
    let out = tmp.path().join("out");

    let run = extract(
        &archive,
        &out,
        &stream_env(&[("HATCHZIP_REMOVE_AFTER_EXTRACT", HUGE)]),
    );
    let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
    assert!(!run.status.success(), "the run should have stopped");
    assert!(stderr.contains(HUGE), "{stderr}");
    assert!(stderr.contains("disappeared"), "{stderr}");
    assert!(stderr.contains("Put the file back"), "{stderr}");
    let point = check_stopped(&archive, &original, end, "removed");
    assert!(point.is_some(), "the last point should still be in force");

    // Without the file there is nothing to continue, and nothing is cut.
    assert!(!extract(&archive, &out, &stream_env(&[])).status.success());
    assert_eq!(check_stopped(&archive, &original, end, "still gone"), point);

    // Back as it was, as a quarantine would return it.
    fs::write(out.join(HUGE), &files[HUGE]).unwrap();
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// The Unix permissions of a file, where there are any.
#[cfg(unix)]
fn mode_of(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(fs::metadata(path).unwrap().permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_path: &Path) -> Option<u32> {
    None
}

/// A streamed file is finished, given its mode and renamed before its
/// commit. One the archive gives no owner write bit, stopped right there,
/// has to be taken back as the part file by the next run, which can only
/// write to it again once its owner may.
#[test]
fn a_streamed_entry_without_owner_write_resumes_after_a_stop_before_its_commit() {
    let files = files();
    // Every entry after the huge one is committed before it, one a batch.
    let after = files.keys().filter(|k| k.as_str() > HUGE).count();
    for method in [CompressionMethod::Stored, CompressionMethod::Deflated] {
        let tmp = TempDir::new().unwrap();
        let archive = build_zip_as(tmp.path(), &files, method, Some(0o444));
        let original = fs::read(&archive).unwrap();
        let end = data_end(&archive);
        let out = tmp.path().join("out");

        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_CRASH_AT", "after-extract"),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ]),
        );
        assert!(!crashed.status.success(), "{method:?} should have crashed");
        let point = check_stopped(&archive, &original, end, "stopped before the commit");
        assert!(point.is_some(), "{method:?}: no resume point is in force");
        assert!(
            out.join(HUGE).exists(),
            "{method:?}: the file was not renamed"
        );
        if let Some(mode) = mode_of(&out.join(HUGE)) {
            assert_eq!(mode, 0o444, "{method:?}: the mode before the resume");
        }

        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
        if let Some(mode) = mode_of(&out.join(HUGE)) {
            assert_eq!(mode, 0o444, "{method:?}: the mode after the resume");
        }
    }
}

/// What a part file holds before its resume point has no other copy, and a
/// resumed run adds to it. If another program changed those bytes while no
/// run was going, continuing would commit them with the rest of the entry
/// behind them, so the next run compares them with the checksum the point
/// holds and stops, cutting nothing more, until the file is back.
#[test]
fn a_part_file_changed_between_runs_is_not_continued() {
    let part = format!("{HUGE}.hatchzip-part");
    let archives = [
        (files(), CompressionMethod::Stored),
        (deflate_files(), CompressionMethod::Deflated),
    ];
    for (files, method) in &archives {
        let what = format!("{method:?}");
        let tmp = TempDir::new().unwrap();
        let archive = build_zip(tmp.path(), files, *method);
        let original = fs::read(&archive).unwrap();
        let end = data_end(&archive);
        let out = tmp.path().join("out");

        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[
                ("HATCHZIP_CRASH_AT", "stream-after-punch"),
                ("HATCHZIP_CRASH_AFTER", "3"),
            ]),
        );
        assert!(!crashed.status.success(), "{what} should have crashed");
        let point = check_stopped(&archive, &original, end, &what);
        assert!(point.is_some(), "{what}: no resume point is in force");
        let written = journal(&archive)["resume"]["written"].as_u64().unwrap();
        assert!(written > 100, "{what}: the point holds {written} bytes");

        // One byte of what the point vouches for, well before it.
        let at = out.join(&part);
        let good = fs::read(&at).unwrap();
        let mut bad = good.clone();
        bad[100] = !bad[100];
        fs::write(&at, &bad).unwrap();

        let run = extract(&archive, &out, &stream_env(&[]));
        let stderr = String::from_utf8_lossy(&run.stderr).replace('\\', "/");
        assert!(!run.status.success(), "{what}: the run should have stopped");
        assert!(stderr.contains(HUGE), "{what}: {stderr}");
        assert!(
            stderr.contains("are not as this extraction left them"),
            "{what}: {stderr}"
        );
        assert!(stderr.contains("nothing more was cut"), "{what}: {stderr}");
        assert!(stderr.contains("Put the file back"), "{what}: {stderr}");
        assert_eq!(
            check_stopped(&archive, &original, end, &what),
            point,
            "{what}: the point moved"
        );
        assert_eq!(
            journal(&archive)["resume"]["written"].as_u64(),
            Some(written),
            "{what}: the point moved"
        );

        // Back as the run left it. A run cuts the part file back to the
        // point, so only that much is put back.
        fs::write(&at, &good[..written as usize]).unwrap();
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, files);
        assert_consumed(&archive);
    }
}

#[test]
fn crashing_again_and_again_inside_one_entry_is_harmless() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
    let out = tmp.path().join("out");
    for point in [
        "stream-after-punch",
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        let crashed = extract(
            &archive,
            &out,
            &stream_env(&[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "1")]),
        );
        assert!(!crashed.status.success(), "{point} should have crashed");
    }
    // The last run goes on without the knobs: a half-streamed entry keeps
    // streaming, at the default step.
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// What `check` says HatchZip needs, in bytes, give or take its rounding.
fn needed(archive: &Path, env: &[(&str, &str)]) -> f64 {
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
    let unit = words[at + 2];
    let scale = match unit.trim_matches(|c: char| !c.is_ascii_alphabetic()) {
        "B" => 1.0,
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        other => panic!("unit {other} in {line}"),
    };
    value * scale
}

#[test]
fn the_space_check_counts_freeing_inside_the_entry_only_where_it_works() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
    let huge = files[HUGE].len() as f64;

    let streaming = needed(&archive, &[("HATCHZIP_STREAM_STEP", STEP)]);
    let whole = needed(
        &archive,
        &[("HATCHZIP_STREAM_STEP", STEP), ("HATCHZIP_NO_PUNCH", "1")],
    );
    assert!(whole >= huge, "without punching it needs {whole}");
    assert!(
        streaming < huge / 2.0,
        "with punching it should need a few steps, not {streaming}"
    );
}

#[test]
fn without_hole_punching_large_entries_are_extracted_whole() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
    let out = tmp.path().join("out");
    // The crash point is never reached, because nothing streams.
    let run = extract(
        &archive,
        &out,
        &stream_env(&[
            ("HATCHZIP_NO_PUNCH", "1"),
            ("HATCHZIP_CRASH_AT", "stream-after-sync"),
        ]),
    );
    assert_ok(&run);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn a_half_streamed_entry_is_finished_even_if_punching_stops_working() {
    let files = files();
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
    let out = tmp.path().join("out");
    let crash = stream_env(&[
        ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ("HATCHZIP_CRASH_AFTER", "2"),
    ]);
    assert!(!extract(&archive, &out, &crash).status.success());
    assert_ok(&extract(
        &archive,
        &out,
        &stream_env(&[("HATCHZIP_NO_PUNCH", "1")]),
    ));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// An entry with holes punched in it can't go back into an archive, so
/// restore refuses before changing anything, and extraction still finishes.
/// Before the first punch there is nothing to refuse.
#[test]
fn restore_refuses_an_archive_with_a_partly_freed_entry() {
    let files = files();
    for (point, after, refused) in [
        ("stream-after-punch", "1", true),
        ("stream-after-journal", "0", true),
        ("stream-after-sync", "0", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = build_zip(tmp.path(), &files, CompressionMethod::Stored);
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
            continue;
        }
        assert!(!run.status.success(), "{point}: restore should refuse");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("cannot be restored"), "{point}: {stderr}");
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "{point}: archive changed"
        );
        assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal);

        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}
