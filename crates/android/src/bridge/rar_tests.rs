//! RAR through the descriptors the app holds: UnRAR never gets a path, only
//! the name it asks the bridge back for (vendor/unrar-ng-sys/HATCHZIP.md).
//! Sets made by the real RAR come from the command line's fixtures; stored
//! archives are written here, as `crates/cli/tests/rar.rs` writes them.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::time::{Duration, Instant};

use super::*;

const URI: &str = "content://com.android.providers.downloads.documents/document/msf%3A77";
const TREE: &str = "content://com.android.externalstorage.documents/tree/primary%3ADownload%2FRar";

type Files = BTreeMap<String, Vec<u8>>;

/// The command line suite's `noise`: data that doesn't compress.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// What the `rar5` and `rar4` fixtures hold: `sample()` in
/// `crates/cli/tests/rar.rs`, which made them with RAR 6.24 (`-m3`).
fn sample() -> Files {
    let mut files = Files::new();
    files.insert("game/d.pak".into(), noise(6_000, 9));
    files.insert(
        "game/config/settings.ini".into(),
        b"volume=7\n".repeat(2_000),
    );
    files.insert("game/empty.txt".into(), Vec::new());
    files.insert(
        "game/naïve résumé/日本語.txt".into(),
        "unicode names survive\n".into(),
    );
    for i in 0..10 {
        files.insert(
            format!("game/many/file{i:02}.txt"),
            format!("file number {i}\n").into(),
        );
    }
    for (i, (name, len)) in [
        ("a.pak", 30_000),
        ("b.pak", 20_000),
        ("c.pak", 36_000),
        ("e.pak", 6_000),
    ]
    .into_iter()
    .enumerate()
    {
        files.insert(format!("game/{name}"), noise(len, i as u64 + 1));
    }
    files
}

/// Copies the fixture set `set` into `to`.
fn copy_fixture(set: &str, to: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../cli/tests/fixtures/rar")
        .join(set);
    for e in fs::read_dir(&from).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

fn vint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn block5(body: &[u8]) -> Vec<u8> {
    let mut sized = Vec::new();
    vint(body.len() as u64, &mut sized);
    sized.extend(body);
    let mut b = crc32fast::hash(&sized).to_le_bytes().to_vec();
    b.extend(sized);
    b
}

/// A RAR 5 file header for `chunk` of `data`, stored, followed by it.
fn piece5(name: &str, data: &[u8], chunk: &[u8], before: bool, after: bool) -> Vec<u8> {
    let mut body = Vec::new();
    vint(2, &mut body);
    vint(
        0x02 | u64::from(before) << 3 | u64::from(after) << 4,
        &mut body,
    );
    vint(chunk.len() as u64, &mut body);
    vint(0x04, &mut body); // CRC-32 present
    vint(data.len() as u64, &mut body);
    vint(0x20, &mut body);
    body.extend(crc32fast::hash(data).to_le_bytes());
    vint(0, &mut body); // stored
    vint(0, &mut body); // Windows
    vint(name.len() as u64, &mut body);
    body.extend(name.as_bytes());
    let mut out = block5(&body);
    out.extend(chunk);
    out
}

/// `files` as a RAR 5 archive of stored files in volumes of about `cap`
/// bytes named `set.part1.rar`, ..., or one `set.rar` when they fit in one,
/// a file running on from one volume into the next as RAR splits it.
/// Returns the names, first to last.
fn write_stored(dir: &Path, files: &Files, cap: usize) -> Vec<String> {
    let mut volumes: Vec<Vec<u8>> = vec![Vec::new()];
    for (name, data) in files {
        let mut at = 0;
        let mut first = true;
        loop {
            let header = piece5(name, data, &[], false, false).len() + 4;
            let used = volumes.last().unwrap().len();
            if used + header + 1 > cap {
                volumes.push(Vec::new());
            }
            let room = cap - volumes.last().unwrap().len() - header;
            let take = (data.len() - at).min(room);
            let last = at + take == data.len();
            let piece = piece5(name, data, &data[at..at + take], !first, !last);
            volumes.last_mut().unwrap().extend(piece);
            at += take;
            first = false;
            if last {
                break;
            }
            volumes.push(Vec::new());
        }
    }
    let multi = volumes.len() > 1;
    let mut names = Vec::new();
    for (i, body) in volumes.iter().enumerate() {
        let mut file = b"Rar!\x1A\x07\x01\x00".to_vec();
        let mut main = Vec::new();
        vint(1, &mut main);
        vint(0, &mut main);
        if multi {
            vint(0x01 | 0x02, &mut main);
            vint(i as u64, &mut main);
        } else {
            vint(0, &mut main);
        }
        file.extend(block5(&main));
        file.extend(body);
        let mut end = Vec::new();
        vint(5, &mut end);
        vint(0, &mut end);
        vint(u64::from(i + 1 < volumes.len()), &mut end);
        file.extend(block5(&end));
        let name = if multi {
            format!("set.part{}.rar", i + 1)
        } else {
            "set.rar".to_string()
        };
        fs::write(dir.join(&name), file).unwrap();
        names.push(name);
    }
    names
}

fn stored_files(count: usize, len: usize) -> Files {
    (0..count)
        .map(|i| {
            (
                format!("data/f{i:04}.bin"),
                noise(len + i * 101, 100 + i as u64),
            )
        })
        .collect()
}

fn open_rw(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

fn part_uri(name: &str) -> String {
    format!("{TREE}/document/primary%3ADownload%2FRar%2F{name}")
}

fn parts(dir: &Path, names: &[String]) -> (Part, Vec<Part>) {
    let mut all = names.iter().map(|n| {
        let path = dir.join(n);
        Part {
            file: path.exists().then(|| open_rw(&path)),
            uri: part_uri(n),
            name: n.clone(),
        }
    });
    let first = all.next().unwrap();
    (first, all.collect())
}

fn listing(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn wait(bridge: &Bridge, run: &str) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = bridge.progress(run);
        if s.state != RunState::Running {
            return s;
        }
        assert!(Instant::now() < deadline, "the run never ended");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Every file under `out` is one of `files`, byte for byte, and every one
/// of `files` is there.
fn assert_tree(out: &Path, files: &Files) {
    fn walk(dir: &Path, root: &Path, found: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                walk(&path, root, found);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                found.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    let mut found = Vec::new();
    walk(out, out, &mut found);
    found.sort();
    let expected: Vec<String> = files.keys().cloned().collect();
    assert_eq!(found, expected);
    for (name, body) in files {
        assert_eq!(&fs::read(out.join(name)).unwrap(), body, "{name}");
    }
}

#[test]
fn finds_the_volumes_of_a_rar_set_by_name() {
    let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let folder = names(&[
        "set.part2.rar",
        "set.part1.rar",
        "set.part3.rar",
        "other.part1.rar",
        "notes.txt",
    ]);
    let all = Some(names(&["set.part1.rar", "set.part2.rar", "set.part3.rar"]));
    assert_eq!(volume_names("set.part2.rar", &folder).unwrap(), all);
    assert_eq!(volume_names("set.part1.rar", &folder).unwrap(), all);

    let old = names(&["set.r01", "set.rar", "set.r00"]);
    let all = Some(names(&["set.rar", "set.r00", "set.r01"]));
    assert_eq!(volume_names("set.r00", &old).unwrap(), all);
    assert_eq!(volume_names("set.rar", &old).unwrap(), all);
    // A .rar with no .r00 next to it is a whole archive.
    assert_eq!(volume_names("set.rar", &names(&["set.rar"])).unwrap(), None);

    let gap =
        volume_names("set.part1.rar", &names(&["set.part1.rar", "set.part3.rar"])).unwrap_err();
    assert_eq!(
        gap.detail,
        Some(Detail::MissingPart {
            name: "set.part2.rar".into()
        })
    );
    let no_first = volume_names("set.r01", &names(&["set.r00", "set.r01"])).unwrap_err();
    assert_eq!(
        no_first.detail,
        Some(Detail::MissingPart {
            name: "set.rar".into()
        })
    );
}

/// A `.rar` picked alone that is the first volume of a set in the old
/// naming: refused before anything is touched, naming the volume the set
/// goes on in, which the app says to pick instead.
#[test]
fn a_first_volume_picked_alone_says_where_its_set_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    copy_fixture("rar4", &folder);
    let archive = folder.join("set.rar");
    let before = fs::read(&archive).unwrap();
    let bridge = Bridge::new(dir.path().join("state"));
    let opened = bridge
        .open(open_rw(&archive), URI, "set.rar", true)
        .unwrap();
    let err = bridge
        .plan(opened.handle, &dir.path().join("out"), None, false)
        .unwrap_err();
    assert_eq!(
        err.detail,
        Some(Detail::NextVolume {
            name: "set.r00".into()
        }),
        "{err:?}"
    );
    bridge.release(opened.handle);
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// One stored RAR handed over as a picked document, extracted in place.
#[test]
fn extracts_a_stored_rar_through_its_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let files = stored_files(30, 20_000);
    let names = write_stored(&folder, &files, usize::MAX / 2);
    assert_eq!(names, ["set.rar"]);
    let archive = folder.join("set.rar");
    let size = fs::metadata(&archive).unwrap().len();
    let mut bridge = Bridge::new(dir.path().join("state"));
    bridge.in_place = true;

    let opened = bridge
        .open(open_rw(&archive), URI, "set.rar", true)
        .unwrap();
    let out = dir.path().join("out");
    let plan = bridge.plan(opened.handle, &out, None, false).unwrap();
    assert!(!plan.archive_kept_whole, "{plan:?}");
    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_eq!(end.bytes_freed, size);
    assert_eq!(fs::metadata(&archive).unwrap().len(), 0);
    assert_tree(&out, &files);
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}

/// A set RAR 6.24 compressed (`-m3`), seven volumes named `.partN.rar`,
/// and the same files as RAR 4 volumes named `.rar`, `.r00`, ...: every
/// volume read through its descriptor and emptied.
#[test]
fn extracts_compressed_rar_sets_through_descriptors() {
    for (set, picked, count) in [("rar5", "set.part4.rar", 7), ("rar4", "set.r02", 7)] {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Download");
        fs::create_dir_all(&folder).unwrap();
        copy_fixture(set, &folder);
        let total: u64 = listing(&folder)
            .iter()
            .map(|n| fs::metadata(folder.join(n)).unwrap().len())
            .sum();
        let names = volume_names(picked, &listing(&folder)).unwrap().unwrap();
        assert_eq!(names.len(), count, "{set}: {names:?}");
        let mut bridge = Bridge::new(dir.path().join("state"));
        bridge.in_place = true;
        let (first, later) = parts(&folder, &names);
        let opened = bridge.open_set(first, later, TREE, true).unwrap();
        assert_eq!(opened.size, total);
        let out = dir.path().join("out");
        let plan = bridge.plan(opened.handle, &out, None, false).unwrap();
        assert!(!plan.archive_kept_whole, "{set}: {plan:?}");
        let run = bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap();
        let end = wait(&bridge, &run);
        assert_eq!(end.state, RunState::Finished, "{set}: {:?}", end.error);
        assert!(end.archive_emptied, "{set}");
        assert_eq!(end.bytes_freed, total, "{set}");
        assert_tree(&out, &sample());
        for n in &names {
            assert_eq!(fs::metadata(folder.join(n)).unwrap().len(), 0, "{set}: {n}");
        }
        let emptied: Vec<_> = end.parts_emptied.iter().map(|p| p.uri.clone()).collect();
        let expected: Vec<_> = names[1..].iter().rev().map(|n| part_uri(n)).collect();
        assert_eq!(emptied, expected, "{set}");
        bridge.finish(&run).unwrap();
        bridge.release(opened.handle);
    }
}

/// What the `rar5-pw` and `rar5-hp-set` fixtures hold: `small()` in
/// `crates/cli/tests/rar.rs`.
fn small() -> Files {
    let mut files = sample();
    for big in ["a.pak", "b.pak", "c.pak", "e.pak"] {
        files.remove(&format!("game/{big}"));
    }
    files
}

/// Sets RAR 6.24 made with the password `secret` (`-p`, `-hp` for
/// encrypted names too): the plan asks for it, refuses a wrong one, and the
/// run decodes every volume through its descriptor with it.
#[test]
fn extracts_password_protected_rar_sets_through_descriptors() {
    for set in ["rar5-pw", "rar5-hp-set", "rar4-hp-set"] {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Download");
        fs::create_dir_all(&folder).unwrap();
        copy_fixture(set, &folder);
        let names = volume_names("set.part2.rar", &listing(&folder))
            .unwrap()
            .unwrap();
        let mut bridge = Bridge::new(dir.path().join("state"));
        bridge.in_place = true;
        let (first, later) = parts(&folder, &names);
        let opened = bridge.open_set(first, later, TREE, true).unwrap();
        let out = dir.path().join("out");
        let none = bridge.plan(opened.handle, &out, None, false).unwrap_err();
        assert_eq!(none.detail, Some(Detail::PasswordNeeded), "{set}: {none:?}");
        let wrong = bridge
            .plan(opened.handle, &out, Some("Secret"), false)
            .unwrap_err();
        assert_eq!(
            wrong.detail,
            Some(Detail::WrongPassword),
            "{set}: {wrong:?}"
        );
        bridge
            .plan(opened.handle, &out, Some("secret"), false)
            .unwrap();
        let run = bridge
            .start(opened.handle, &out, Some("secret"), None, false)
            .unwrap();
        let end = wait(&bridge, &run);
        assert_eq!(end.state, RunState::Finished, "{set}: {:?}", end.error);
        assert!(end.archive_emptied, "{set}");
        assert_tree(&out, &small());
        bridge.finish(&run).unwrap();
        bridge.release(opened.handle);
    }
}

/// The set is paused once a volume is emptied, the app deletes that volume
/// and is killed; a new process lists the run, hands over what is left and
/// finishes it, every file byte for byte. Stored files in many volumes, so
/// the run is still going when it is paused.
#[test]
fn a_rar_set_paused_resumes_after_a_restart_without_its_deleted_volumes() {
    paused_set_resumes(true);
}

/// The same, killed after the core emptied a volume and before the app
/// deleted it: the restarted run is handed the empty volume and goes on.
#[test]
fn a_rar_set_paused_resumes_after_a_restart_with_its_emptied_volumes_still_there() {
    paused_set_resumes(false);
}

fn paused_set_resumes(app_deleted: bool) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    // More files than the engine commits in one batch (512), so the run
    // is still going after its first commit cuts the set.
    let files = stored_files(1100, 2_000);
    let names = write_stored(&folder, &files, 256 << 10);
    assert!(names.len() > 6, "{names:?}");
    assert_eq!(
        volume_names("set.part2.rar", &listing(&folder))
            .unwrap()
            .unwrap(),
        names
    );
    let total: u64 = names
        .iter()
        .map(|n| fs::metadata(folder.join(n)).unwrap().len())
        .sum();
    let state = dir.path().join("state");
    let out = dir.path().join("out");

    let run = {
        let mut bridge = Bridge::new(state.clone());
        bridge.in_place = true;
        let (first, later) = parts(&folder, &names);
        let opened = bridge.open_set(first, later, TREE, true).unwrap();
        let run = bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while bridge.progress(&run).parts_emptied.is_empty() {
            assert!(Instant::now() < deadline, "no volume was ever emptied");
            thread::sleep(Duration::from_millis(1));
        }
        bridge.cancel(&run);
        let end = wait(&bridge, &run);
        assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
        assert!(end.bytes_freed < total, "{end:?}");
        // The app deletes each emptied volume while it is still that file,
        // unless it is killed first.
        for p in &end.parts_emptied {
            let name = names.iter().find(|n| part_uri(n) == p.uri).unwrap();
            let path = folder.join(name);
            assert_eq!(fs::metadata(&path).unwrap().len(), 0, "{name}");
            if app_deleted {
                fs::remove_file(path).unwrap();
            }
        }
        bridge.release(opened.handle);
        run
    };

    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let listed = bridge.list_runs();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].run, run);
    assert_eq!(listed[0].part_names, names);
    assert!(listed[0].bytes_done > 0 && listed[0].bytes_done < total);
    let (first, later) = parts(&folder, &listed[0].part_names);
    assert_eq!(later.iter().any(|p| p.file.is_none()), app_deleted);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    assert_eq!(
        bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap(),
        run
    );
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_tree(&out, &files);
    for n in &names {
        let path = folder.join(n);
        assert!(
            !path.exists() || fs::metadata(&path).unwrap().len() == 0,
            "{n}"
        );
    }
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}

/// A volume the run reported emptied is the app's from then on: the run
/// never cuts it again, which on Android's shared storage fails with EIO
/// once the app deleted the document. Here the app writes into it instead,
/// and the bytes are still there when the run ends.
#[test]
fn an_emptied_volume_is_never_cut_again() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let files = stored_files(1100, 2_000);
    let names = write_stored(&folder, &files, 256 << 10);
    let mut bridge = Bridge::new(dir.path().join("state"));
    bridge.in_place = true;
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    let out = dir.path().join("out");
    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let emptied = loop {
        let p = bridge.progress(&run);
        if let Some(e) = p.parts_emptied.first() {
            break e.uri.clone();
        }
        assert_eq!(p.state, RunState::Running, "{:?}", p.error);
        assert!(Instant::now() < deadline, "no volume was ever emptied");
        thread::sleep(Duration::from_millis(1));
    };
    let name = names.iter().find(|n| part_uri(n) == emptied).unwrap();
    let path = folder.join(name);
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    fs::write(&path, b"the app's now").unwrap();
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert_tree(&out, &files);
    assert_eq!(fs::read(&path).unwrap(), b"the app's now");
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}

/// The compressed set paused as early as it can be and continued by a new
/// process. A compressed file has no resume point inside it, so the run
/// goes on from the last file it committed.
#[test]
fn a_compressed_rar_set_paused_resumes_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    copy_fixture("rar5", &folder);
    let names = volume_names("set.part1.rar", &listing(&folder))
        .unwrap()
        .unwrap();
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    let run = {
        let mut bridge = Bridge::new(state.clone());
        bridge.in_place = true;
        let (first, later) = parts(&folder, &names);
        let opened = bridge.open_set(first, later, TREE, true).unwrap();
        let run = bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while bridge.progress(&run).files_done == 0 {
            assert!(Instant::now() < deadline, "no file was ever committed");
            thread::sleep(Duration::from_micros(200));
        }
        bridge.cancel(&run);
        let end = wait(&bridge, &run);
        // Paused before its one batch of files was committed, or after:
        // either way the run did not end, and a new process continues it.
        assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
        assert!(!end.archive_emptied, "{end:?}");
        for p in &end.parts_emptied {
            let name = names.iter().find(|n| part_uri(n) == p.uri).unwrap();
            fs::remove_file(folder.join(name)).unwrap();
        }
        bridge.release(opened.handle);
        run
    };
    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let listed = bridge.list_runs();
    assert_eq!(listed.len(), 1);
    let (first, later) = parts(&folder, &listed[0].part_names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    assert_eq!(
        bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap(),
        run
    );
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_tree(&out, &sample());
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}
