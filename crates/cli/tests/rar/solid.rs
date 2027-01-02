//! Solid RAR 5 sets extracted in place: from the front, freed behind the
//! decoder, with its state in a snapshot file (`docs/design/solid-rar.md`).
//!
//! `HATCHZIP_STREAM_STEP` has every run take that path with a point every
//! 40,000 bytes of output, whether the set fits whole or not. The sets RAR
//! made are smaller than the blocks some systems free, so [`padded`] builds
//! larger ones from their compressed files.

use super::*;

/// The least output between two points in these tests.
const STEP: (&str, &str) = ("HATCHZIP_STREAM_STEP", "40000");

/// Every step of a point a run can be killed at, in order.
const STEPS: [&str; 6] = [
    "stream-after-state",
    "before-flush",
    "mid-flush",
    "stream-after-sync",
    "stream-after-journal",
    "stream-after-punch",
];

fn run(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    let mut all = vec![STEP];
    all.extend(env);
    extract(archive, out, &all)
}

/// Kills the run at `point`, once it has passed it `after` times.
fn crash(archive: &Path, out: &Path, point: &str, after: usize, env: &[(&str, &str)]) -> Output {
    let after = after.to_string();
    let mut all = vec![
        ("HATCHZIP_CRASH_AT", point),
        ("HATCHZIP_CRASH_AFTER", &after),
    ];
    all.extend(env);
    run(archive, out, &all)
}

/// How [`padded`] cuts a set into volumes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cut {
    /// Not at all.
    One,
    /// Every [`CAP`] bytes, inside a stored file.
    Across,
    /// Between two files, with every volume a whole number of blocks: its
    /// end header is then freed with its last file, before the next volume
    /// is read.
    Between,
}

/// Volumes large enough for a hole in each on every system.
const CAP: usize = 300_000;

/// The largest block any of them frees.
const BLOCK: usize = 65_536;

/// The compressed files of `rar5-solid-one`, headers and data as RAR wrote
/// them, with a stored file of 150,000 bytes that is not solid behind every
/// third one, so a compressed file needs the decoder from before it. Another
/// `seed` gives a set of the same names and lengths.
fn padded(dir: &Path, seed: u64, cut: Cut) -> (Files, PathBuf) {
    padded_with(dir, seed, cut, false)
}

// Small sets leave the first stored file entirely before the first hole.
fn padded_with(dir: &Path, seed: u64, cut: Cut, small: bool) -> (Files, PathBuf) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"));
    let one = fs::read(from.join("tests/fixtures/rar/rar5-solid-one/set.rar")).unwrap();
    let mut files = solid();
    let mut volumes: Vec<Vec<u8>> = vec![Vec::new()];
    let mut at = 8;
    let mut seen = 0;
    while at < one.len() {
        let mut p = at + 4;
        let size = read_vint(&one, &mut p) as usize;
        let data = p + size;
        let kind = read_vint(&one, &mut p);
        let flags = read_vint(&one, &mut p);
        if flags & 1 != 0 {
            read_vint(&one, &mut p);
        }
        let packed = if flags & 2 != 0 {
            read_vint(&one, &mut p) as usize
        } else {
            0
        };
        let block = &one[at..data + packed];
        at = data + packed;
        if kind != 2 {
            continue;
        }
        if small && cut == Cut::Across && matches!(seen, 6 | 12) {
            volumes.push(Vec::new());
        }
        volumes.last_mut().unwrap().extend(block);
        seen += 1;
        if seen % 3 != 0 {
            continue;
        }
        let name = format!("game/pad{}.bin", seen / 3);
        let body = volumes.last_mut().unwrap();
        let data = if small {
            noise(1024, if seen == 3 { seed } else { seen })
        } else {
            noise(150_000, seed + seen)
        };
        let mut pad = entry(&name, data);
        if cut == Cut::Between {
            // The signature, main and end headers take 8 + 9 + 8 bytes.
            let header = file_piece(Version::Five, &pad, &[], false, false).len() + 2;
            let rest = 25 + body.len() + header;
            let whole = (rest + 150_000).next_multiple_of(BLOCK);
            pad.data = noise(whole - rest, seed + seen);
        }
        let room = match cut {
            Cut::Across => CAP - body.len(),
            _ => usize::MAX,
        };
        let (head, tail) = pad.data.split_at(room.min(pad.data.len()));
        let more = !tail.is_empty();
        body.extend(file_piece(Version::Five, &pad, head, false, more));
        if more {
            volumes.push(file_piece(Version::Five, &pad, tail, true, false));
        } else if cut == Cut::Between {
            assert_eq!((25 + body.len()) % BLOCK, 0, "a whole number of blocks");
            volumes.push(Vec::new());
        }
        files.insert(name, pad.data);
    }
    let count = volumes.len();
    for (i, body) in volumes.iter().enumerate() {
        let mut main = Vec::new();
        vint(1, &mut main);
        vint(0, &mut main);
        // Solid, and in a set also a volume with its number.
        vint(if count > 1 { 0x07 } else { 0x04 }, &mut main);
        if count > 1 {
            vint(i as u64, &mut main);
        }
        let more = u8::from(i + 1 < count);
        let volume = [
            &b"Rar!\x1A\x07\x01\x00"[..],
            &block5(&main),
            body,
            &block5(&[5, 0, more]),
        ]
        .concat();
        fs::write(dir.join(volume_name(i, count)), volume).unwrap();
    }
    (files, dir.join(volume_name(0, count)))
}

fn volume_name(i: usize, count: usize) -> String {
    match count {
        1 => "set.rar".into(),
        _ => format!("set.part{}.rar", i + 1),
    }
}

fn journal(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

/// The archive byte the journal's point is at, if there is one, and the
/// volume it is in, of the ones `before` lists.
fn point(archive: &Path, before: &[(PathBuf, Vec<u8>)]) -> Option<(usize, usize)> {
    let byte = journal(archive)["resume"]["bit"].as_u64()? as usize / 8;
    let mut start = 0;
    for (v, (_, bytes)) in before.iter().enumerate() {
        if byte < start + bytes.len() {
            return Some((v, byte));
        }
        start += bytes.len();
    }
    panic!("a point past the archive's end");
}

/// What a killed run must leave: every volume at its length, everything from
/// the journal's point on and each volume's first headers as they were, and
/// before the point only original bytes or freed ones. With `punched`, all
/// that the point recorded is freed.
fn check_killed(archive: &Path, before: &[(PathBuf, Vec<u8>)], punched: bool, what: &str) {
    let j = journal(archive);
    let Some((_, byte)) = point(archive, before) else {
        assert_unchanged(before);
        assert_eq!(j["version"], 25, "{what}");
        assert_eq!(j["rar_initial"].as_array().unwrap().len(), before.len());
        return;
    };
    assert_eq!(j["version"], 25, "{what}");
    let stream = &j["resume"]["stream"];
    assert_eq!(stream["kind"], "rar", "{what}");
    let mut start = 0;
    for ((path, old), v) in before.iter().zip(stream["rar"].as_array().unwrap()) {
        let now = fs::read(path).unwrap();
        assert_eq!(now.len(), old.len(), "{what}: {}", path.display());
        let kept = v["kept"].as_u64().unwrap() as usize;
        assert!(now[..kept] == old[..kept], "{what}: the first headers");
        for (i, (n, o)) in now.iter().zip(old).enumerate() {
            let same = n == o || (*n == 0 && start + i < byte);
            assert!(same, "{what}: byte {i} of {}", path.display());
        }
        let ends = v["ends"].as_array().map_or(&[][..], Vec::as_slice);
        if let Some(end) = ends.last().filter(|_| punched) {
            let from = v["from"].as_u64().unwrap() as usize;
            let end = end.as_u64().unwrap() as usize;
            let gone = now[from..end].iter().all(|&b| b == 0);
            assert!(gone, "{what}: {} is not freed", path.display());
        }
        start += old.len();
    }
}

fn finished(archive: &Path, out: &Path, files: &Files, what: &str, run: &Output) {
    assert!(run.status.success(), "{what}: {}", stderr(run));
    assert_tree(out, files);
    let left = volumes(archive.parent().unwrap());
    assert!(left.is_empty(), "{what}: {left:?} left");
    assert_no_side_files(archive);
}

/// Kills a run at every step of a point, after each of `afters` points
/// before it, and of the last commit, looks at what it left, and has a
/// second run finish it.
fn killed_at_every_step(
    build: impl Fn(&Path) -> (Files, PathBuf),
    afters: &[usize],
    env: &[(&str, &str)],
) {
    let mut cases: Vec<(&str, usize)> = vec![
        ("stream-verified", 0),
        ("after-extract", 0),
        ("after-journal", 0),
        ("rar-volumes-out", 0),
    ];
    cases.extend(
        STEPS
            .iter()
            .flat_map(|&s| afters.iter().map(move |&a| (s, a))),
    );
    for (step, after) in cases {
        let what = format!("{step}#{after}");
        let tmp = TempDir::new().unwrap();
        let (files, archive) = build(tmp.path());
        let before = snapshot_dir(tmp.path());
        let out = tmp.path().join("out");
        if step == "rar-volumes-out" && before.len() == 1 {
            continue;
        }
        let killed = crash(&archive, &out, step, after, env);
        assert!(aborted(&killed), "{what}: {}", stderr(&killed));
        if step == "rar-volumes-out" {
            assert_eq!(volumes(tmp.path()), ["set.part1.rar"], "{what}");
        } else if step == "after-journal" {
            // Every file is claimed. A set still says which volumes are its
            // own, until they are deleted.
            let j = journal(&archive);
            let own = j["volumes_out"].as_array().map(Vec::len);
            assert_eq!(own, Some(before.len()), "{j}");
            assert_eq!(j["version"] == 25, own.is_some(), "{j}");
        } else {
            check_killed(&archive, &before, step == "stream-after-punch", &what);
        }
        finished(&archive, &out, &files, &what, &run(&archive, &out, env));
    }
}

#[test]
fn a_solid_rar_file_survives_a_kill_at_every_step_of_a_point() {
    let build = |d: &Path| (solid(), copy_set("rar5-solid-one", d));
    killed_at_every_step(build, &[0, 1, 5, 9], &[]);
}

#[test]
fn a_solid_rar_set_survives_a_kill_at_every_step_of_a_point() {
    let build = |d: &Path| (solid(), copy_set("rar5-solid-set", d));
    killed_at_every_step(build, &[0, 4, 9], &[]);
}

#[test]
fn encrypted_solid_rars_survive_a_kill_at_every_step_of_a_point() {
    for set in ["rar5-solid-pw", "rar5-solid-hp"] {
        let build = |d: &Path| (solid(), copy_set(set, d));
        killed_at_every_step(build, &[0, 7], &[("HATCHZIP_PASSWORD", "secret")]);
    }
}

/// With stored files that are not solid between the compressed ones, right
/// behind a point too: the decoder from before them is still needed.
#[test]
fn stored_files_between_solid_ones_survive_a_kill_at_every_step_of_a_point() {
    for cut in [Cut::One, Cut::Across, Cut::Between] {
        killed_at_every_step(|d| padded(d, 1, cut), &[0, 3, 12], &[]);
    }
}

/// A run that is killed after every single point still finishes.
#[test]
fn a_run_killed_after_every_point_gets_there() {
    for cut in [Cut::One, Cut::Across, Cut::Between] {
        let tmp = TempDir::new().unwrap();
        let (files, archive) = padded(tmp.path(), 1, cut);
        let before = snapshot_dir(tmp.path());
        let out = tmp.path().join("out");
        let mut last = 0;
        let end = loop {
            let run = crash(&archive, &out, "stream-after-punch", 0, &[]);
            if !aborted(&run) {
                break run;
            }
            let (_, byte) = point(&archive, &before).unwrap();
            assert!(byte > last, "{byte} after {last}");
            // A point can free the stored file it just passed and the
            // alignment gap before it. Earlier points keep only piece hashes.
            let saved = journal(&archive);
            if cut == Cut::One {
                assert!(fs::metadata(&side_files(&archive)[0]).unwrap().len() < 12 * 1024);
            }
            let mut pending = 0;
            for v in saved["resume"]["stream"]["rar"].as_array().unwrap() {
                if let Some(chunks) = v["chunks"].as_array() {
                    pending += chunks
                        .iter()
                        .map(|c| c.as_str().unwrap().len())
                        .sum::<usize>();
                }
            }
            assert!(
                pending <= (byte - last + BLOCK).div_ceil(4096) * 64,
                "{cut:?}: {pending} chunk bytes at {byte} after {last}"
            );
            last = byte;
            check_killed(&archive, &before, true, &format!("at {byte}"));
        };
        finished(&archive, &out, &files, "the last run", &end);
        let whole: usize = before.iter().map(|v| v.1.len()).sum();
        assert!(last > whole * 4 / 5, "{last} of {whole}");
    }
}

/// The space of everything before the point is given back, in a single file
/// and in every volume that is all out.
#[cfg(unix)]
#[test]
fn the_archive_is_freed_behind_the_decoder() {
    use std::os::unix::fs::MetadataExt;
    if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_none() && !cfg!(target_os = "linux") {
        return;
    }
    for cut in [Cut::One, Cut::Across, Cut::Between] {
        let tmp = TempDir::new().unwrap();
        let (_, archive) = padded(tmp.path(), 1, cut);
        let before = snapshot_dir(tmp.path());
        let used = || -> u64 {
            let of = |(p, _): &(PathBuf, Vec<u8>)| fs::metadata(p).unwrap().blocks() * 512;
            before.iter().map(of).sum()
        };
        let whole = used();
        let killed = crash(
            &archive,
            &tmp.path().join("out"),
            "stream-after-punch",
            20,
            &[],
        );
        assert!(aborted(&killed));
        let (_, byte) = point(&archive, &before).unwrap();
        // Two blocks for each hole's ends, by the most any system rounds to.
        let margin = before.len() as u64 * 2 * 65_536;
        assert!(byte as u64 > margin, "{byte}");
        assert!(
            used() + byte as u64 <= whole + margin,
            "{} of {whole}, {byte}",
            used()
        );
    }
}

/// Kills a run on a set of volumes once its point is in volume `v`, and
/// returns the volumes as they were before it.
fn killed_in_volume(archive: &Path, out: &Path, v: usize) -> Vec<(PathBuf, Vec<u8>)> {
    let before = snapshot_dir(archive.parent().unwrap());
    for _ in 0..50 {
        assert!(aborted(&crash(archive, out, "stream-after-punch", 0, &[])));
        if point(archive, &before).unwrap().0 == v {
            return before;
        }
    }
    panic!("no point in volume {v}");
}

#[test]
fn a_zero_sector_does_not_excuse_changed_consumed_bytes() {
    let tmp = TempDir::new().unwrap();
    let (_, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    let before = killed_in_volume(&archive, &out, 2);
    let saved = journal(&archive);
    let piece = &saved["resume"]["stream"]["rar"][1];
    let from = piece["from"].as_u64().unwrap() as usize;
    let end = piece["ends"][0].as_u64().unwrap() as usize;
    let (path, old) = &before[1];
    let mut bytes = fs::read(path).unwrap();
    assert!(bytes[from..end].iter().all(|&b| b == 0));
    bytes[from + 512..end].copy_from_slice(&old[from + 512..end]);
    bytes[end - 1] ^= 1;
    fs::write(path, bytes).unwrap();
    let held = manifest(tmp.path());
    let refused = run(&archive, &out, &[]);
    assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
    assert!(stderr(&refused).contains("Put the original volume back"));
    assert_eq!(manifest(tmp.path()), held);
}

#[test]
fn an_identical_later_copy_before_the_first_point_is_accepted() {
    for restore in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (files, archive) = padded(tmp.path(), 1, Cut::Across);
        let out = tmp.path().join("out");
        assert!(aborted(&crash(&archive, &out, "stream-verified", 0, &[])));
        let path = tmp.path().join("set.part3.rar");
        let copy = tmp.path().join("copy");
        let original = fs::read(&path).unwrap();
        let mut changed = original.clone();
        changed[1024] ^= 1;
        fs::write(&copy, changed).unwrap();
        fs::rename(&copy, &path).unwrap();
        let held = manifest(tmp.path());
        let refused = if restore {
            hatchzip(&["restore", archive.to_str().unwrap()], &[])
        } else {
            run(&archive, &out, &[])
        };
        assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
        assert_eq!(manifest(tmp.path()), held);
        fs::write(&copy, original).unwrap();
        fs::rename(copy, &path).unwrap();
        if restore {
            let held = snapshot_dir(tmp.path());
            assert_ok(&hatchzip(&["restore", archive.to_str().unwrap()], &[]));
            assert_unchanged(&held);
            assert_no_side_files(&archive);
        } else {
            finished(&archive, &out, &files, "copied", &run(&archive, &out, &[]));
        }
    }
}

#[test]
fn a_partial_punch_resumes_after_power_loss() {
    partial_punches(&[Cut::One, Cut::Across, Cut::Between], &[1, 4, 9], &[]);
}

/// The same where no file number is recorded: on FAT and exFAT, and on
/// Android's shared storage, which cannot say what is behind it.
#[test]
fn a_partial_punch_resumes_without_stable_file_numbers() {
    for numbers in ["lost", "unknown"] {
        let env = [("HATCHZIP_HELD_FILE_NUMBERS", numbers)];
        partial_punches(&[Cut::One, Cut::Across], &[1, 4], &env);
    }
}

fn partial_punches(cuts: &[Cut], points: &[usize], env: &[(&str, &str)]) {
    for &cut in cuts {
        for &after in points {
            for junk in [false, true] {
                let tmp = TempDir::new().unwrap();
                let (files, archive) = padded(tmp.path(), 1, cut);
                let out = tmp.path().join("out");
                let before = snapshot_dir(tmp.path());
                assert!(aborted(&crash(
                    &archive,
                    &out,
                    "stream-after-punch",
                    after,
                    env
                )));
                // Only the latest punch can still be torn. Some points
                // advance the decoder without releasing a whole block.
                let (v, from, end) = loop {
                    let saved = journal(&archive);
                    let records = saved["resume"]["stream"]["rar"].as_array().unwrap();
                    if let Some(range) = records.iter().enumerate().find_map(|(v, piece)| {
                        let mut from = piece["from"].as_u64()? as usize;
                        for (i, chunks) in piece["chunks"].as_array()?.iter().enumerate() {
                            let end = piece["ends"][i].as_u64()? as usize;
                            if !chunks.as_str()?.is_empty() && end - from >= 8192 {
                                return Some((v, from, end));
                            }
                            from = end;
                        }
                        None
                    }) {
                        break range;
                    }
                    assert!(aborted(&crash(
                        &archive,
                        &out,
                        "stream-after-punch",
                        0,
                        env
                    )));
                };
                let (path, old) = &before[v];
                let mid = from + ((end - from) / 2 / 4096).max(1) * 4096;
                let mut bytes = fs::read(path).unwrap();
                assert!(bytes[from..end].iter().all(|&b| b == 0));
                if junk {
                    bytes[from..from + 4].copy_from_slice(b"junk");
                } else {
                    bytes[mid..end].copy_from_slice(&old[mid..end]);
                }
                fs::write(path, &bytes).unwrap();
                if junk {
                    let held = manifest(tmp.path());
                    let refused = run(&archive, &out, env);
                    assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
                    assert_eq!(manifest(tmp.path()), held);
                    bytes[from..mid].fill(0);
                    bytes[mid..end].copy_from_slice(&old[mid..end]);
                    fs::write(path, &bytes).unwrap();
                }
                let record = &journal(&archive)["resume"]["stream"]["rar"][v];
                let numbered = !record["id"].is_null();
                assert!(env.is_empty() || !numbered, "a file number was recorded");
                if after == 4 && !junk && numbered {
                    // Even an identical copy cannot prove a torn punch by file ID.
                    let aside = tmp.path().join("original");
                    fs::rename(path, &aside).unwrap();
                    fs::write(path, &bytes).unwrap();
                    let held = manifest(tmp.path());
                    let refused = run(&archive, &out, env);
                    assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
                    assert_eq!(manifest(tmp.path()), held);
                    fs::remove_file(path).unwrap();
                    fs::rename(aside, path).unwrap();
                }
                finished(
                    &archive,
                    &out,
                    &files,
                    &format!("{cut:?}, after {after}, junk {junk}"),
                    &run(&archive, &out, env),
                );
            }
        }
    }
}

#[test]
fn a_later_volume_swap_before_the_first_point_is_refused() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Between);
    let out = tmp.path().join("out");
    assert!(aborted(&crash(&archive, &out, "stream-verified", 0, &[])));
    let other = TempDir::new().unwrap();
    padded(other.path(), 1000, Cut::Between);
    let path = tmp.path().join("set.part3.rar");
    let own = fs::read(&path).unwrap();
    let theirs = fs::read(other.path().join("set.part3.rar")).unwrap();
    assert_eq!(own.len(), theirs.len());
    assert_eq!(own[..17], theirs[..17]);
    fs::write(&path, theirs).unwrap();
    let held = manifest(tmp.path());
    let refused = run(&archive, &out, &[]);
    assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
    assert_eq!(manifest(tmp.path()), held);
    // The original bytes under a new file number are enough.
    let copy = tmp.path().join("copy");
    fs::write(&copy, own).unwrap();
    fs::rename(copy, path).unwrap();
    finished(
        &archive,
        &out,
        &files,
        "put back",
        &run(&archive, &out, &[]),
    );
}

/// Another set's volume under the name of one the run still needs: the names,
/// the length and the first headers are all the same. Refused with nothing
/// changed, and once the right one is back the run finishes.
#[test]
fn another_sets_volume_from_the_point_on_is_refused_untouched() {
    for v in [2, 3] {
        let tmp = TempDir::new().unwrap();
        let (files, archive) = padded(tmp.path(), 1, Cut::Across);
        let out = tmp.path().join("out");
        let before = killed_in_volume(&archive, &out, 2);
        let other = TempDir::new().unwrap();
        padded(other.path(), 1_000, Cut::Across);
        let path = &before[v].0;
        let own = fs::read(path).unwrap();
        let theirs = fs::read(other.path().join(path.file_name().unwrap())).unwrap();
        assert!(own.len() == theirs.len() && own != theirs);

        fs::write(path, &theirs).unwrap();
        let held = (snapshot_dir(tmp.path()), journal(&archive), manifest(&out));
        let refused = run(&archive, &out, &[]);
        assert!(!refused.status.success());
        let said = stderr(&refused);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(said.contains(name), "{said}");
        assert!(said.contains("Nothing was modified"), "{said}");
        assert_unchanged(&held.0);
        assert!(held.1 == journal(&archive) && held.2 == manifest(&out));

        fs::write(path, own).unwrap();
        finished(&archive, &out, &files, name, &run(&archive, &out, &[]));
    }
}

/// Someone else's file under the name of a volume whose files are all out,
/// in its place or written over it, with the same first headers. A mismatch
/// stops the run before the next punch, even in an earlier volume.
#[test]
fn another_file_at_an_extracted_volumes_name_is_left_in_place() {
    for (v, over) in [(0, false), (0, true), (1, false), (1, true)] {
        let what = format!("volume {v}, written over: {over}");
        let tmp = TempDir::new().unwrap();
        let (files, archive) = padded(tmp.path(), 1, Cut::Across);
        let out = tmp.path().join("out");
        let before = killed_in_volume(&archive, &out, 2);
        let other = TempDir::new().unwrap();
        padded(other.path(), 1_000, Cut::Across);
        let path = &before[v].0;
        let theirs = fs::read(other.path().join(path.file_name().unwrap())).unwrap();
        let own = fs::read(path).unwrap();
        let aside = tmp.path().join("aside");
        if !over {
            fs::rename(path, &aside).unwrap();
        }
        fs::write(path, &theirs).unwrap();
        let held = (snapshot_dir(tmp.path()), journal(&archive), manifest(&out));
        let refused = run(&archive, &out, &[]);
        assert_eq!(refused.status.code(), Some(4), "{what}");
        assert!(
            stderr(&refused).contains("Nothing was modified"),
            "{what}: {}",
            stderr(&refused)
        );
        assert_unchanged(&held.0);
        assert_eq!(journal(&archive), held.1);
        assert_eq!(manifest(&out), held.2);
        if over {
            fs::write(path, own).unwrap();
        } else {
            fs::rename(aside, path).unwrap();
        }
        finished(&archive, &out, &files, &what, &run(&archive, &out, &[]));
    }
}

/// A volume whose files are all out looks almost empty, and someone may
/// delete it, or cut it short. The run needs nothing of it either way.
#[test]
fn an_extracted_volume_that_is_gone_is_not_missed() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    let before = killed_in_volume(&archive, &out, 2);
    fs::remove_file(&before[1].0).unwrap();
    // The first one has to be there for the set to be found.
    let first = fs::OpenOptions::new().write(true).open(&before[0].0);
    first.unwrap().set_len(100).unwrap();
    assert!(aborted(&crash(
        &archive,
        &out,
        "stream-after-punch",
        0,
        &[]
    )));
    let end = run(&archive, &out, &[]);
    assert_ok(&end);
    let said = String::from_utf8_lossy(&end.stdout);
    assert!(!said.contains("The archive was removed"), "{said}");
    assert!(
        said.trim_end().ends_with("set.part1.rar in place."),
        "{said}"
    );
    assert_tree(&out, &files);
    assert_no_side_files(&archive);
    assert_eq!(volumes(tmp.path()), ["set.part1.rar"]);
    assert_eq!(fs::metadata(&before[0].0).unwrap().len(), 100);

    // One from the point on is needed.
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    let before = killed_in_volume(&archive, &out, 1);
    let path = &before[2].0;
    let bytes = fs::read(path).unwrap();
    fs::remove_file(path).unwrap();
    let held = (journal(&archive), manifest(&out));
    assert!(!run(&archive, &out, &[]).status.success());
    assert!(held.0 == journal(&archive) && held.1 == manifest(&out));
    fs::write(path, bytes).unwrap();
    finished(
        &archive,
        &out,
        &files,
        "put back",
        &run(&archive, &out, &[]),
    );
}

/// An encrypted set takes the password again, before anything changes.
#[test]
fn a_resume_without_the_right_password_changes_nothing() {
    for set in ["rar5-solid-pw", "rar5-solid-hp"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        let right = ("HATCHZIP_PASSWORD", "secret");
        let killed = crash(&archive, &out, "stream-after-sync", 5, &[right]);
        assert!(aborted(&killed), "{set}");
        let held = (snapshot_dir(tmp.path()), journal(&archive), manifest(&out));
        for env in [&[][..], &[("HATCHZIP_PASSWORD", "wrong")]] {
            let refused = run(&archive, &out, env);
            assert_eq!(refused.status.code(), Some(5), "{}", stderr(&refused));
            assert_unchanged(&held.0);
            assert!(held.1 == journal(&archive) && held.2 == manifest(&out));
        }
        let end = run(&archive, &out, &[right]);
        finished(&archive, &out, &solid(), set, &end);
    }
}

/// The same, once every file is out and only the volumes are left to delete.
#[test]
fn a_volume_written_over_before_the_cleanup_is_left_in_place() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    assert!(aborted(&crash(&archive, &out, "after-journal", 0, &[])));
    let path = &before[1].0;
    fs::write(path, vec![7; before[1].1.len()]).unwrap();
    let end = run(&archive, &out, &[]);
    assert_ok(&end);
    let said = String::from_utf8_lossy(&end.stdout);
    assert!(!said.contains("The archive was removed"), "{said}");
    assert!(
        said.trim_end().ends_with("set.part2.rar in place."),
        "{said}"
    );
    assert_tree(&out, &files);
    assert_no_side_files(&archive);
    assert_eq!(volumes(tmp.path()), ["set.part2.rar"]);
    assert!(stderr(&end).contains("set.part2.rar"), "{}", stderr(&end));
    assert!(fs::read(path).unwrap().iter().all(|&b| b == 7));
}

#[test]
fn a_punched_volume_keeps_its_identity_even_when_copied_exactly() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    let before = killed_in_volume(&archive, &out, 2);
    assert!(journal(&archive)["resume"]["stream"]["rar"][1]["ends"][0].is_number());
    let path = &before[1].0;
    let aside = tmp.path().join("aside");
    fs::rename(path, &aside).unwrap();
    fs::copy(&aside, path).unwrap();
    let held = manifest(tmp.path());
    let refused = run(&archive, &out, &[]);
    assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
    let said = stderr(&refused);
    assert!(
        said.contains("file ID changed") && said.contains("bytes were freed"),
        "{said}"
    );
    assert_eq!(manifest(tmp.path()), held);
    fs::rename(aside, path).unwrap();
    finished(
        &archive,
        &out,
        &files,
        "original",
        &run(&archive, &out, &[]),
    );
}

/// A volume the run still needs that was copied back has another number and
/// the same headers. It is the right one, and goes with the rest.
#[test]
fn a_needed_volume_that_was_copied_back_is_taken() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    let before = killed_in_volume(&archive, &out, 1);
    let saved = journal(&archive);
    for (v, (path, _)) in before.iter().enumerate().skip(1) {
        if saved["resume"]["stream"]["rar"][v]["ends"][0].is_number() {
            continue;
        }
        let copy = tmp.path().join("copy");
        fs::copy(path, &copy).unwrap();
        fs::rename(copy, path).unwrap();
    }
    finished(&archive, &out, &files, "copied", &run(&archive, &out, &[]));
}

/// Files written beyond a point are compared using its saved decoder.
#[test]
fn a_changed_uncommitted_file_survives_resume() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    assert!(aborted(&crash(
        &archive,
        &out,
        "stream-after-punch",
        0,
        &[]
    )));
    let committed = manifest(&out);
    assert!(aborted(&crash(&archive, &out, "stream-after-sync", 0, &[])));
    let name = files
        .keys()
        .find(|name| !committed.contains_key(*name) && out.join(name).is_file())
        .unwrap();
    let changed = out.join(name);
    fs::write(&changed, b"my changes").unwrap();
    let before = snapshot_dir(tmp.path());
    let saved = journal(&archive);
    let end = run(&archive, &out, &[]);
    assert!(!end.status.success());
    assert!(
        stderr(&end).contains(changed.file_name().unwrap().to_str().unwrap()),
        "{}",
        stderr(&end)
    );
    assert_eq!(fs::read(&changed).unwrap(), b"my changes");
    assert_unchanged(&before);
    assert_eq!(journal(&archive), saved);
    fs::remove_file(changed).unwrap();
    finished(&archive, &out, &files, "retry", &run(&archive, &out, &[]));
}

/// Without the snapshot the journal names nothing behind the point can be
/// decoded, so the resume is refused before anything changes, the files of
/// the last, unfinished stretch included.
#[test]
fn a_missing_or_changed_snapshot_refuses_the_resume_untouched() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    // Killed on the way to the next point, with files the journal does not
    // claim yet.
    assert!(aborted(&crash(&archive, &out, "stream-after-sync", 4, &[])));
    let slot = journal(&archive)["resume"]["stream"]["inside"]["slot"].as_u64();
    let state = state_files(&archive)[slot.unwrap() as usize].clone();
    let saved = fs::read(&state).unwrap();
    let refused = |what: &str| {
        let held = (snapshot_dir(tmp.path()), journal(&archive), manifest(&out));
        let end = run(&archive, &out, &[]);
        assert!(!end.status.success(), "{what}");
        let said = stderr(&end);
        assert!(said.contains(&*state.to_string_lossy()), "{what}: {said}");
        assert!(said.contains("nothing was modified"), "{what}: {said}");
        assert_unchanged(&held.0);
        assert!(held.1 == journal(&archive), "{what}");
        assert!(held.2 == manifest(&out), "{what}: the output changed");
    };
    let mut changed = saved.clone();
    changed[saved.len() / 2] ^= 1;
    fs::write(&state, changed).unwrap();
    refused("changed");
    fs::write(&state, &saved[1..]).unwrap();
    refused("cut short");
    fs::remove_file(&state).unwrap();
    refused("missing");

    // A set that is partly freed can't be given back.
    let run_restore = hatchzip(&["restore", archive.to_str().unwrap()], &[]);
    assert!(!run_restore.status.success());
    let said = stderr(&run_restore);
    assert!(said.contains("cannot be restored"), "{said}");
    assert!(said.contains("solid RAR"), "{said}");

    fs::write(&state, saved).unwrap();
    finished(
        &archive,
        &out,
        &files,
        "put back",
        &run(&archive, &out, &[]),
    );
}

fn solid_reference(dir: &Path, kind: u64, size: usize) -> PathBuf {
    let v = Version::Five;
    let entries = [
        entry("source", noise(size, 7)),
        link_entry(v, "reference", kind, b"source"),
    ];
    let archive = write_rar(dir, v, &entries, None, Naming::Old);
    let mut bytes = fs::read(&archive).unwrap();
    // Set the solid flag on the main header after the RAR signature.
    let main = block5(&[1, 0, 4]);
    bytes[8..8 + main.len()].copy_from_slice(&main);
    fs::write(&archive, bytes).unwrap();
    archive
}

// Before the first point the journal has no volume record. A replacement
// must not reach the ordinary worker and commit cleanup by name alone.
fn replaced_before_first_point(restore: bool) {
    for kind in [4, 5] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set("rar5-solid-one", tmp.path());
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        assert!(aborted(&crash(&archive, &out, "stream-verified", 0, &[])));
        assert!(journal(&archive)["resume"].is_null());

        // Both sizes use the same number of bytes in the RAR size fields.
        let other = TempDir::new().unwrap();
        let sample = solid_reference(other.path(), kind, original.len());
        let overhead = fs::read(sample).unwrap().len() - original.len();
        let replacement = solid_reference(other.path(), kind, original.len() - overhead);
        assert_eq!(fs::read(&replacement).unwrap().len(), original.len());
        let aside = other.path().join("original");
        fs::rename(&archive, &aside).unwrap();
        fs::rename(replacement, &archive).unwrap();
        let before = manifest(tmp.path());
        let result = if restore {
            hatchzip(&["restore", archive.to_str().unwrap()], &[])
        } else {
            crash(&archive, &out, "after-journal", 0, &[])
        };
        assert_eq!(result.status.code(), Some(4), "{}", stderr(&result));
        assert!(
            stderr(&result).contains("hard links or file copies"),
            "{}",
            stderr(&result)
        );
        assert_eq!(manifest(tmp.path()), before);

        fs::remove_file(&archive).unwrap();
        fs::rename(aside, &archive).unwrap();
        finished(
            &archive,
            &out,
            &solid(),
            "original restored",
            &run(&archive, &out, &[]),
        );
    }
}

#[test]
fn resume_rechecks_a_solid_rar_before_the_first_point() {
    replaced_before_first_point(false);
}

#[test]
fn restore_rechecks_a_solid_rar_before_the_first_point() {
    replaced_before_first_point(true);
}

/// Before the first point nothing was freed, and `restore` gives the set
/// back as it was.
#[test]
fn restore_before_the_first_point_leaves_the_set_whole() {
    let tmp = TempDir::new().unwrap();
    let (_, archive) = padded(tmp.path(), 1, Cut::Across);
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    assert!(aborted(&crash(&archive, &out, "stream-after-sync", 0, &[])));
    assert_ok(&hatchzip(&["restore", archive.to_str().unwrap()], &[]));
    assert_unchanged(&before);
    assert_no_side_files(&archive);
    let left: Vec<_> = manifest(tmp.path()).into_keys().collect();
    assert!(left.iter().all(|n| !n.contains(".dat")), "{left:?}");
}

/// A failed snapshot check stops even when the rest would fit. A retry
/// can still use the point in force, including its original snapshot.
#[test]
fn a_snapshot_that_fails_its_check_is_never_trusted() {
    for resume in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (files, archive) = padded(tmp.path(), 1, Cut::Across);
        let out = tmp.path().join("out");
        let point = if resume {
            assert!(aborted(&crash(
                &archive,
                &out,
                "stream-after-punch",
                0,
                &[]
            )));
            journal(&archive)["resume"].clone()
        } else {
            serde_json::Value::Null
        };
        let before = snapshot_dir(tmp.path());
        let end = run(&archive, &out, &[("HATCHZIP_SPOIL_STATE", "1")]);
        assert!(!end.status.success());
        let said = stderr(&end);
        assert!(
            said.contains("could not verify the RAR decoder snapshot"),
            "{said}"
        );
        assert_unchanged(&before);
        assert_eq!(journal(&archive)["resume"], point);
        finished(&archive, &out, &files, "retry", &run(&archive, &out, &[]));
    }
}

/// A resume point holds two windows in memory for a moment. Where that is
/// more than half of what there is, a set is refused in place, and a run
/// that began with more memory goes on without points if the rest fits.
#[test]
fn a_resume_with_less_memory_takes_no_more_points() {
    // Two windows of 256 KiB take half of 1 MiB.
    let (enough, less) = (
        ("HATCHZIP_MEMORY_KIB", "1024"),
        ("HATCHZIP_MEMORY_KIB", "1023"),
    );
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let refused = run(&archive, &out, &[less]);
    assert!(!refused.status.success());
    let said = stderr(&refused);
    assert!(
        said.contains("memory") && said.contains("--keep-archive"),
        "{said}"
    );
    assert_unchanged(&before);
    assert_no_side_files(&archive);

    assert!(aborted(&crash(
        &archive,
        &out,
        "stream-after-punch",
        3,
        &[enough]
    )));
    let held = (snapshot_dir(tmp.path()), journal(&archive), manifest(&out));
    // Not even the stretch up to the next point is planned: all of the rest
    // has to fit.
    let small = run(&archive, &out, &[less, ("HATCHZIP_FREE", "900000")]);
    assert_eq!(small.status.code(), Some(3), "{}", stderr(&small));
    assert_unchanged(&held.0);
    assert!(held.1 == journal(&archive) && held.2 == manifest(&out));

    // The step of a point that writes a snapshot, which must not be reached.
    let env = [less, ("HATCHZIP_CRASH_AT", "stream-after-state")];
    finished(
        &archive,
        &out,
        &files,
        "less memory",
        &run(&archive, &out, &env),
    );
}

/// A byte in the data of the file `name`: its volume, and where in it.
fn behind_name(set: &[(PathBuf, Vec<u8>)], name: &[u8]) -> (usize, usize) {
    let holds = |b: &[u8]| b.windows(name.len()).position(|w| w == name);
    let mut found = set.iter().enumerate();
    let found = found.find_map(|(v, (_, b))| Some((v, holds(b)? + 200)));
    found.expect("a header with the name")
}

/// The check pass finds damage anywhere in the set before a byte is freed.
#[test]
fn a_damaged_solid_set_stays_whole() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    // In the data of one of the last compressed files.
    let (v, at) = behind_name(&snapshot_dir(tmp.path()), b"game/twin-a.dat");
    let last = snapshot_dir(tmp.path()).swap_remove(v).0;
    let mut bytes = fs::read(&last).unwrap();
    bytes[at] ^= 0x55;
    fs::write(&last, &bytes).unwrap();
    let before = snapshot_dir(tmp.path());
    for env in [&[STEP][..], &[]] {
        let out = tmp.path().join("out");
        let end = extract(&archive, &out, env);
        assert_eq!(end.status.code(), Some(1), "{}", stderr(&end));
        assert!(stderr(&end).contains("twin-a.dat"), "{}", stderr(&end));
        assert_unchanged(&before);
        assert_ok(&hatchzip(&["restore", archive.to_str().unwrap()], &[]));
        assert_unchanged(&before);
        // It leaves what it could not compare with the damaged archive.
        let _ = fs::remove_dir_all(&out);
    }
    bytes[at] ^= 0x55;
    fs::write(&last, &bytes).unwrap();
    let out = tmp.path().join("out");
    finished(
        &archive,
        &out,
        &files,
        "whole again",
        &run(&archive, &out, &[]),
    );
}

/// A volume that changes after the check pass fails its checksum in the
/// extracting one, which frees nothing that was not extracted.
#[test]
fn a_change_after_the_check_pass_stops_before_it_is_freed() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let (v, at) = behind_name(&before, b"game/world/14.dat");
    assert!(v > 0);
    let file = before[v].0.file_name().unwrap().to_str().unwrap();
    let flip = format!("{file}:{at}");
    let stopped = run(&archive, &out, &[("HATCHZIP_RAR_FLIP", &flip)]);
    assert!(!stopped.status.success());
    assert!(stderr(&stopped).contains("14.dat"), "{}", stderr(&stopped));
    let mut now = fs::read(&before[v].0).unwrap();
    assert_eq!(now[at], before[v].1[at] ^ 0x55, "the knob did nothing");
    let start: usize = before[..v].iter().map(|b| b.1.len()).sum();
    assert!(point(&archive, &before).unwrap().1 <= start + at);

    // Damaged from the point on: refused, with the files behind it kept.
    let held = (snapshot_dir(tmp.path()), journal(&archive), manifest(&out));
    let refused = run(&archive, &out, &[]);
    assert_eq!(refused.status.code(), Some(4), "{}", stderr(&refused));
    assert_unchanged(&held.0);
    assert!(held.1 == journal(&archive) && held.2 == manifest(&out));

    now[at] ^= 0x55;
    fs::write(&before[v].0, now).unwrap();
    finished(&archive, &out, &files, "undone", &run(&archive, &out, &[]));
}

/// What cannot be freed safely is refused in place, before anything is
/// touched.
#[test]
fn solid_rars_that_cannot_be_resumed_are_refused_in_place() {
    // The header of `game/one.txt` in `rar5-solid-one`, changed by `edit`,
    // which gets the header's body and where its file flags are.
    let edited = |dir: &Path, edit: &dyn Fn(&mut Vec<u8>, usize)| {
        let archive = copy_set("rar5-solid-one", dir);
        let bytes = fs::read(&archive).unwrap();
        let name = b"game/one.txt";
        let at = bytes.windows(name.len()).position(|w| w == name).unwrap();
        let (h, _, end) = header_around5(&bytes, at);
        let mut p = h + 4;
        read_vint(&bytes, &mut p);
        let mut body = bytes[p..end].to_vec();
        let mut q = 0;
        read_vint(&body, &mut q); // type
        let flags = read_vint(&body, &mut q);
        assert_eq!(flags & 3, 2, "data and no extra area");
        read_vint(&body, &mut q);
        edit(&mut body, q);
        let changed = [&bytes[..h], &block5(&body), &bytes[end..]].concat();
        fs::write(&archive, changed).unwrap();
        archive
    };
    // File flags (time and CRC-32), size, attributes, time, CRC-32, then the
    // compression.
    let compression = |body: &[u8], at: usize| {
        let mut p = at;
        read_vint(body, &mut p);
        read_vint(body, &mut p);
        read_vint(body, &mut p);
        p + if body[at] & 2 != 0 { 4 } else { 0 } + 4
    };
    type Edit<'a> = &'a dyn Fn(&mut Vec<u8>, usize);
    let cases: [(&str, Edit); 3] = [
        ("RAR 7 algorithm", &|b, at| {
            let c = compression(b, at);
            b[c] |= 1;
        }),
        ("no checksum", &|b, at| {
            let crc = compression(b, at) - 4;
            b[at] &= !4;
            b.drain(crc..crc + 4);
        }),
        ("dictionary grows", &|b, at| {
            let c = compression(b, at);
            // The dictionary is in bits 10 to 14: twice the size.
            b[c + 1] += 1 << 3;
        }),
    ];
    let mut sets: Vec<(&str, TempDir, PathBuf)> = Vec::new();
    for (why, edit) in cases {
        let tmp = TempDir::new().unwrap();
        let archive = edited(tmp.path(), edit);
        sets.push((why, tmp, archive));
    }
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar4-solid", tmp.path());
    sets.push(("RAR 4", tmp, archive));
    for kind in [4, 5] {
        let tmp = TempDir::new().unwrap();
        let archive = solid_reference(tmp.path(), kind, 5);
        sets.push(("hard links or file copies", tmp, archive));
    }
    for (why, tmp, archive) in sets {
        let before = snapshot_dir(tmp.path());
        for env in [&[STEP][..], &[]] {
            let end = extract(&archive, &tmp.path().join("out"), env);
            assert!(!end.status.success(), "{why}");
            let said = stderr(&end);
            assert!(
                said.contains(why) && said.contains("--keep-archive"),
                "{why}: {said}"
            );
            assert_unchanged(&before);
            refused_untouched(tmp.path(), &end);
        }
    }
}

/// Keeping the archive still decodes it once and writes no snapshot.
#[test]
fn a_kept_solid_rar_takes_no_points() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    for step in ["stream-verified", "stream-after-state"] {
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        let args = ["extract", a, "-o", o, "--keep-archive", "--yes"];
        assert_ok(&hatchzip(&args, &[STEP, ("HATCHZIP_CRASH_AT", step)]));
        assert_tree(&out, &files);
        assert_unchanged(&before);
        assert_no_side_files(&archive);
        fs::remove_dir_all(&out).unwrap();
    }
}

#[test]
fn final_cleanup_preserves_a_replacement_archive() {
    for (cut, stream) in [(Cut::One, true), (Cut::One, false), (Cut::Across, false)] {
        let tmp = TempDir::new().unwrap();
        let (files, archive) = padded(tmp.path(), 1, cut);
        let out = tmp.path().join("out");
        let killed = if stream {
            crash(&archive, &out, "after-journal", 0, &[])
        } else {
            extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "after-journal")])
        };
        assert!(aborted(&killed), "{}", stderr(&killed));
        let other = tmp.path().join("other");
        fs::write(&other, b"unrelated file").unwrap();
        fs::rename(&other, &archive).unwrap();
        let end = run(&archive, &out, &[]);
        assert_eq!(fs::read(&archive).unwrap(), b"unrelated file");
        assert!(stderr(&end).contains("left in place"), "{}", stderr(&end));
        assert_tree(&out, &files);
    }
}

#[test]
fn final_cleanup_preserves_an_overwritten_tail() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let out = tmp.path().join("out");
    assert!(aborted(&crash(&archive, &out, "after-journal", 0, &[])));
    let before = snapshot_dir(tmp.path());
    let (path, old) = before.last().unwrap();
    let mut changed = old.clone();
    let at = changed.len() - 10;
    changed[at] ^= 1;
    fs::write(path, &changed).unwrap();
    let end = run(&archive, &out, &[]);
    assert!(fs::read(path).unwrap() == changed);
    assert!(stderr(&end).contains("left in place"), "{}", stderr(&end));
    assert_tree(&out, &files);
}

#[test]
fn a_snapshot_with_an_appended_byte_stops_before_punching() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = padded(tmp.path(), 1, Cut::Across);
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let stopped = run(&archive, &out, &[("HATCHZIP_SPOIL_STATE", "append")]);
    assert!(!stopped.status.success());
    assert_unchanged(&before);
    assert!(journal(&archive)["resume"].is_null());
    finished(&archive, &out, &files, "retry", &run(&archive, &out, &[]));
}

#[test]
fn a_changed_consumed_prefix_refuses_resume_before_cleanup() {
    for cut in [Cut::One, Cut::Across] {
        for rename in [false, true] {
            let tmp = TempDir::new().unwrap();
            let other = TempDir::new().unwrap();
            let (files, archive) = padded_with(tmp.path(), 1, cut, true);
            let (_, replacement) = padded_with(other.path(), 2, cut, true);
            let out = tmp.path().join("out");
            let before = snapshot_dir(tmp.path());
            let original = fs::read(&archive).unwrap();
            let changed = fs::read(&replacement).unwrap();
            assert_eq!(changed.len(), original.len());
            assert!(changed != original);
            loop {
                assert!(aborted(&crash(
                    &archive,
                    &out,
                    "stream-after-journal",
                    0,
                    &[]
                )));
                let (v, at) = point(&archive, &before).unwrap();
                if (cut == Cut::One && out.join("game/pad1.bin").exists()) || v > 0 {
                    let offset = at.min(original.len());
                    assert!(original[offset..] == changed[offset..]);
                    break;
                }
            }
            assert!(fs::read(&archive).unwrap() == original);
            let saved = journal(&archive);
            let output = manifest(&out);
            let aside = tmp.path().join("original");
            if rename {
                fs::rename(&archive, &aside).unwrap();
                fs::rename(&replacement, &archive).unwrap();
            } else {
                fs::write(&archive, &changed).unwrap();
            }
            let held = snapshot_dir(tmp.path());
            let refused = run(&archive, &out, &[]);
            assert_eq!(refused.status.code(), Some(4), "{cut:?}, rename {rename}");
            assert!(
                stderr(&refused).contains("Nothing was modified"),
                "{}",
                stderr(&refused)
            );
            assert_unchanged(&held);
            assert_eq!(saved, journal(&archive));
            assert_eq!(output, manifest(&out));
            if rename {
                fs::rename(&aside, &archive).unwrap();
            } else {
                fs::write(&archive, original).unwrap();
            }
            finished(
                &archive,
                &out,
                &files,
                "restored prefix",
                &run(&archive, &out, &[]),
            );
        }
    }
}

#[test]
fn a_live_run_refuses_a_rewritten_consumed_prefix() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    for (cut, pause) in [
        (Cut::One, "stream-after-punch"),
        (Cut::Across, "stream-after-punch"),
        (Cut::One, "after-journal"),
        (Cut::Across, "after-journal"),
    ] {
        let tmp = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let (files, archive) = padded_with(tmp.path(), 1, cut, true);
        let (_, replacement) = padded_with(other.path(), 2, cut, true);
        let before = snapshot_dir(tmp.path());
        let (path, original) = if pause == "after-journal" {
            before.last().unwrap()
        } else {
            &before[0]
        };
        let changed = if pause == "after-journal" {
            let mut bytes = original.clone();
            let at = bytes.len() - 10;
            bytes[at] ^= 1;
            bytes
        } else {
            fs::read(replacement).unwrap()
        };
        assert_eq!(original.len(), changed.len());
        assert!(*original != changed);
        let out = tmp.path().join("out");
        let mut child = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
            .arg("extract")
            .arg(&archive)
            .arg("-o")
            .arg(&out)
            .args(["--keep-free", "0", "--yes"])
            .env("HATCHZIP_STATE_DIR", state_dir())
            .env(STEP.0, STEP.1)
            .env("HATCHZIP_PAUSE_AT", pause)
            .stdout(Stdio::null())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(log.read_line(&mut line).unwrap(), 0, "no checkpoint");
            if !line.contains("PAUSED ") {
                continue;
            }
            if pause == "after-journal" {
                break;
            }
            let (v, at) = point(&archive, &before).unwrap();
            if v > 0 || (cut == Cut::One && out.join("game/pad1.bin").exists()) {
                let end = at.min(original.len());
                assert!(original[end..] == changed[end..]);
                break;
            }
            writeln!(child.stdin.as_mut().unwrap()).unwrap();
        }
        // Windows can deny a second writer while the archive is open.
        let write = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map(|mut file| {
                file.write_all(&changed).unwrap();
            });
        drop(child.stdin.take());
        let log = std::io::read_to_string(log).unwrap();
        let status = child.wait().unwrap();
        if write.is_err() {
            assert_eq!(path, &archive);
            assert!(status.success(), "{log}");
            assert_tree(&out, &files);
            continue;
        }
        assert_eq!(status.code(), Some(4), "{cut:?}: {log}");
        assert!(fs::read(path).unwrap() == changed);
        fs::write(path, original).unwrap();
        finished(
            &archive,
            &out,
            &files,
            "restored",
            &run(&archive, &out, &[]),
        );
    }
}
