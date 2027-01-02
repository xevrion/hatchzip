//! `hatchzip pack --remove-sources`: a folder packed while its files are
//! removed, killed at every step and resumed or restored, with every file
//! accounted for after each kill.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::OnceLock;

use tempfile::TempDir;

use common::{Node, assert_ok, extract, hatchzip, manifest, noise, sample, state_dir};

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// What a file or link in the folder held before anything ran.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Held {
    File(Vec<u8>),
    Link(PathBuf),
}

/// A sample folder next to a file that is none of pack's business.
struct Tree {
    tmp: TempDir,
    src: PathBuf,
    archive: PathBuf,
    work: PathBuf,
    journal: PathBuf,
    before: BTreeMap<String, Node>,
    held: BTreeMap<String, Held>,
}

const BYSTANDER: &[u8] = b"not in the folder being packed";

fn holdings(root: &Path) -> BTreeMap<String, Held> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Held>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let m = fs::symlink_metadata(&p).unwrap();
            if m.is_symlink() {
                out.insert(rel, Held::Link(fs::read_link(&p).unwrap()));
            } else if m.is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(rel, Held::File(fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn tree() -> Tree {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    fs::write(tmp.path().join("bystander.txt"), BYSTANDER).unwrap();
    let archive = tmp.path().join("site.zip");
    Tree {
        work: tmp.path().join("site.zip.hatchzip-packing"),
        journal: tmp.path().join("site.zip.hatchzip-pack"),
        before: manifest(&src),
        held: holdings(&src),
        archive,
        src,
        tmp,
    }
}

/// `pack --remove-sources --yes`, with nothing kept free so the size of the
/// disk the tests run on does not matter.
fn pack(t: &Tree, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec![
        "pack",
        s(&t.src),
        "-o",
        s(&t.archive),
        "--remove-sources",
        "--yes",
        "--keep-free",
        "0",
    ];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn restore(t: &Tree, env: &[(&str, &str)]) -> Output {
    hatchzip(
        &["pack", "--restore", s(&t.archive), "--keep-free", "0"],
        env,
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// One entry's data, decoded from the bytes of an archive that may have no
/// index yet, the way the journal describes it.
fn decode(archive: &[u8], e: &serde_json::Value) -> Option<Vec<u8>> {
    let at = e["offset"].as_u64()? as usize;
    let header = archive.get(at..at + 30)?;
    if header[..4] != [0x50, 0x4b, 0x03, 0x04] {
        return None;
    }
    let len = |i: usize| usize::from(u16::from_le_bytes([header[i], header[i + 1]]));
    let name = archive.get(at + 30..at + 30 + len(26))?;
    if name != e["name"].as_str()?.as_bytes() {
        return None;
    }
    let start = at + 30 + len(26) + len(28);
    let data = archive.get(start..start + e["compressed"].as_u64()? as usize)?;
    let mut out = Vec::new();
    match e["method"].as_u64()? {
        0 => out.extend_from_slice(data),
        8 => {
            flate2::read::DeflateDecoder::new(data)
                .read_to_end(&mut out)
                .ok()?;
        }
        _ => return None,
    }
    (out.len() as u64 == e["size"].as_u64()? && u64::from(crc32fast::hash(&out)) == e["crc"])
        .then_some(out)
}

/// The rule, checked after every kill: each file the folder held is still
/// there unchanged, or its exact bytes are in the archive below the length
/// the journal committed. Never neither. And nothing outside the folder,
/// the archive and the journal changed.
fn assert_nothing_lost(t: &Tree, when: &str) {
    let journal = t.journal.exists().then(|| journal_of(&t.journal).0);
    let archive = fs::read(&t.work)
        .or_else(|_| fs::read(&t.archive))
        .unwrap_or_default();
    let mut committed = BTreeMap::new();
    if let Some(j) = &journal {
        let len = j["committed_len"].as_u64().unwrap();
        assert!(
            archive.len() as u64 >= len,
            "{when}: the archive is {} bytes, the journal committed {len}",
            archive.len()
        );
        for e in j["entries"].as_array().unwrap() {
            let end = e["offset"].as_u64().unwrap() + e["compressed"].as_u64().unwrap();
            assert!(end <= len, "{when}: an entry reaches past the commit");
            committed.insert(e["name"].as_str().unwrap().to_owned(), e.clone());
        }
    }
    for (name, held) in &t.held {
        let path = t.src.join(name);
        let there = fs::symlink_metadata(&path).is_ok();
        let unchanged = match held {
            Held::File(bytes) => {
                fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
                    && fs::read(&path).is_ok_and(|b| b == *bytes)
            }
            Held::Link(target) => fs::read_link(&path).is_ok_and(|l| l == *target),
        };
        assert!(
            !there || unchanged,
            "{when}: {name} is in the folder but changed"
        );
        let want = match held {
            Held::File(bytes) => bytes.clone(),
            Held::Link(target) => target.to_string_lossy().replace('\\', "/").into_bytes(),
        };
        let packed = committed
            .get(name)
            .is_some_and(|e| decode(&archive, e).is_some_and(|got| got == want));
        assert!(
            unchanged || packed,
            "{when}: {name} is neither in the folder nor in the archive"
        );
    }
    assert_eq!(
        fs::read(t.tmp.path().join("bystander.txt")).unwrap(),
        BYSTANDER,
        "{when}"
    );
    for e in fs::read_dir(t.tmp.path()).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            [
                "site",
                "bystander.txt",
                "site.zip",
                "site.zip.hatchzip-pack",
                "site.zip.hatchzip-packing",
            ]
            .contains(&name.as_str()),
            "{when}: {name} appeared next to the folder"
        );
    }
}

/// The journal at `path` as one JSON value: its snapshot, which ends at the
/// first newline, with the records appended after it applied, and how many
/// bytes at its end were not a whole record. Each record is its length and
/// its CRC-32, 4 bytes each, little endian, then its JSON.
fn journal_of(path: &Path) -> (serde_json::Value, usize) {
    let bytes = fs::read(path).unwrap();
    let line = bytes.iter().position(|&b| b == b'\n');
    let mut j: serde_json::Value =
        serde_json::from_slice(&bytes[..line.unwrap_or(bytes.len())]).expect("the snapshot");
    let Some(line) = line else {
        return (j, 0);
    };
    let mut at = line + 1;
    while let Some(head) = bytes.get(at..at + 8) {
        let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(head[4..].try_into().unwrap());
        let Some(body) = bytes.get(at + 8..at + 8 + len) else {
            break;
        };
        if len == 0 || crc32fast::hash(body) != crc {
            break;
        }
        let r: serde_json::Value = serde_json::from_slice(body).unwrap();
        if let Some(c) = r.get("commit") {
            j["committed_len"] = c["committed_len"].clone();
            j["entries"]
                .as_array_mut()
                .unwrap()
                .push(c["entry"].clone());
        } else {
            let kept = j.as_object_mut().unwrap().entry("kept");
            let kept = kept.or_insert_with(|| serde_json::json!([]));
            kept.as_array_mut().unwrap().push(r["kept"].clone());
        }
        at += 8 + len;
    }
    (j, bytes.len() - at)
}

/// What makes two archives the same entry for entry: every entry's name,
/// kind, method, sizes, checksum, mode and place in the file, and a file's
/// time. Folders and links keep the times of the tree they came from.
type Entries = Vec<(
    String,
    u32,
    u64,
    u64,
    String,
    u64,
    Option<u32>,
    Option<String>,
)>;

fn entries_of(archive: &Path) -> Entries {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    (0..zip.len())
        .map(|i| {
            let e = zip.by_index_raw(i).unwrap();
            let time = (!e.is_dir() && !e.is_symlink())
                .then(|| e.last_modified().map(|t| t.to_string()).unwrap_or_default());
            (
                e.name().unwrap().into_owned(),
                e.crc32(),
                e.size(),
                e.compressed_size(),
                format!("{:?}", e.compression()),
                e.header_start(),
                e.unix_mode(),
                time,
            )
        })
        .collect()
}

/// The archive an uninterrupted run makes of the sample.
fn reference() -> &'static Entries {
    static WHOLE: OnceLock<Entries> = OnceLock::new();
    WHOLE.get_or_init(|| {
        let t = tree();
        assert_ok(&pack(&t, &[], &[]));
        entries_of(&t.archive)
    })
}

/// No record of a pack into `archive` is left in the profile.
fn assert_forgotten(archive: &Path) {
    let Ok(records) = fs::read_dir(state_dir().join("packs")) else {
        return;
    };
    let archive = fs::canonicalize(archive.parent().unwrap())
        .unwrap()
        .join(archive.file_name().unwrap());
    for r in records {
        let path = r.unwrap().path();
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        assert!(
            v["archive"].as_str() != archive.to_str(),
            "{} still records this pack",
            path.display()
        );
    }
}

/// Info-ZIP reads the archive, where it is installed.
fn unzip_tests(archive: &Path) {
    if let Ok(out) = std::process::Command::new("unzip")
        .arg("-tq")
        .arg(archive)
        .output()
    {
        assert!(
            out.status.success(),
            "unzip -t failed:\n{}\n{}",
            text(&out.stdout),
            text(&out.stderr)
        );
    }
}

/// A finished pack: the folder gone, the archive under its name and nothing
/// else, the same archive an uninterrupted run makes, and the folder back
/// byte for byte once it is extracted in place.
fn assert_packed(t: &Tree, when: &str) {
    assert!(!t.src.exists(), "{when}: the folder is still there");
    assert!(t.archive.is_file(), "{when}: no archive");
    assert!(!t.work.exists() && !t.journal.exists(), "{when}: leftovers");
    assert_forgotten(&t.archive);
    assert_eq!(&entries_of(&t.archive), reference(), "{when}");
    unzip_tests(&t.archive);
    assert_ok(&extract(&t.archive, &t.src, &[]));
    assert!(!t.archive.exists(), "{when}");
    assert_eq!(
        manifest(&t.src),
        t.before,
        "{when}: the tree came back changed"
    );
}

/// The folder as it was, with nothing of the pack left.
fn assert_restored(t: &Tree, when: &str) {
    assert_eq!(
        manifest(&t.src),
        t.before,
        "{when}: the tree came back changed"
    );
    for p in [
        &t.archive,
        &t.work,
        &t.journal,
        &t.tmp.path().join("site.zip.hatchzip"),
        &t.tmp.path().join("site.zip.hatchzip-tail"),
        &t.tmp.path().join("site.zip.hatchzip-folders"),
        &t.src.join(".hatchzip-replaced"),
    ] {
        assert!(!p.exists(), "{when}: {} is left", p.display());
    }
    assert_forgotten(&t.archive);
    assert_eq!(
        fs::read(t.tmp.path().join("bystander.txt")).unwrap(),
        BYSTANDER
    );
}

fn crashed(t: &Tree, point: &str, after: u32) {
    let out = pack(
        t,
        &[],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "3"),
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", &after.to_string()),
        ],
    );
    assert!(
        !out.status.success(),
        "{point}#{after} should have crashed\n{}",
        text(&out.stdout)
    );
    assert_nothing_lost(t, &format!("{point}#{after}"));
}

/// Kills a run at `point` after it passed that point `after` times, checks
/// that no file is lost, runs the same command again and checks the result.
fn crash_and_resume(point: &str, afters: &[u32]) {
    for &after in afters {
        let t = tree();
        crashed(&t, point, after);
        assert_ok(&pack(&t, &[], &[]));
        assert_packed(&t, &format!("{point}#{after}"));
    }
}

/// How many folders the sample holds, which is how often a run removes one
/// before it removes the folder itself.
fn folders(t: &Tree) -> u32 {
    t.before
        .values()
        .filter(|n| matches!(n, Node::Dir { .. }))
        .count() as u32
}

fn files_and_links(t: &Tree) -> u32 {
    t.held.len() as u32
}

#[test]
fn an_uninterrupted_pack_removes_the_folder_and_round_trips() {
    for extra in [&[][..], &["--store"][..], &["--level", "9"][..]] {
        let t = tree();
        let out = pack(&t, extra, &[]);
        assert_ok(&out);
        assert!(text(&out.stdout).contains("was removed"), "{out:?}");
        assert!(!t.src.exists());
        assert!(!t.work.exists() && !t.journal.exists());
        unzip_tests(&t.archive);
        let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
        for (name, held) in &t.held {
            let mut data = Vec::new();
            zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
            match held {
                Held::File(bytes) => assert!(data == *bytes, "{name} differs"),
                Held::Link(target) => assert_eq!(text(&data), target.to_string_lossy()),
            }
        }
        drop(zip);
        assert_ok(&extract(&t.archive, &t.src, &[]));
        assert_eq!(manifest(&t.src), t.before);
    }
}

/// The summary counts files, folders and links the same way whether the
/// sources are removed or kept: what the folder held, links included.
#[test]
fn the_summary_counts_as_a_pack_that_keeps_its_sources_does() {
    let t = tree();
    let tally = |kind: fn(&Node) -> bool| t.before.values().filter(|n| kind(n)).count();
    let files = tally(|n| matches!(n, Node::File { .. }));
    let folders = tally(|n| matches!(n, Node::Dir { .. }));
    let links = tally(|n| matches!(n, Node::Link(_)));
    // Packing a link where it cannot come back is refused, so the sample
    // holds links only where it can.
    if cfg!(unix) {
        assert!(links > 0, "the sample holds no link");
    }
    let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let counts = format!(
        "{}, {} and {}",
        plural(files, "file"),
        plural(folders, "folder"),
        plural(links, "link")
    );

    let copy = t.tmp.path().join("copy.zip");
    let kept = hatchzip(
        &[
            "pack",
            "--keep-source",
            s(&t.src),
            "-o",
            s(&copy),
            "--keep-free",
            "0",
        ],
        &[],
    );
    assert_ok(&kept);
    let removed = pack(&t, &[], &[]);
    assert_ok(&removed);
    let summary = |out: &Output| {
        text(&out.stdout)
            .lines()
            .find(|l| l.starts_with("Packed "))
            .unwrap_or_else(|| panic!("no summary: {out:?}"))
            .to_string()
    };
    // The path as the run shows it, which can be the canonical one, then
    // the archive's size and the rest of the line.
    let parts = |line: &str| -> (String, String) {
        let rest = line
            .strip_prefix(&format!("Packed {counts} into "))
            .unwrap_or_else(|| panic!("{line}\nexpected Packed {counts} into ..."));
        let (path, tail) = rest.split_once(" (").unwrap();
        (path.replace('\\', "/"), tail.to_string())
    };
    let size = |path: &Path| hatchzip_core::engine::human(fs::metadata(path).unwrap().len());

    let (path, tail) = parts(&summary(&kept));
    assert!(path.ends_with("/copy.zip"), "{path}");
    assert!(tail.starts_with(&format!("{}, ", size(&copy))), "{tail}");
    assert!(
        tail.ends_with("% of the files' size). The folder was not changed."),
        "{tail}"
    );

    let (path, tail) = parts(&summary(&removed));
    assert!(path.ends_with("/site.zip"), "{path}");
    let free = format!("{}). Free space went from ", size(&t.archive));
    assert!(tail.starts_with(&free), "{tail}");
    let (from, to) = tail[free.len()..].split_once(" to ").unwrap();
    assert!(!from.is_empty() && to.ends_with('.'), "{tail}");
}

/// Batches of one, of three and of everything write the same archive.
#[test]
fn the_batch_size_does_not_change_the_archive() {
    for batch in ["1", "3", "1000"] {
        let t = tree();
        assert_ok(&pack(&t, &[], &[("HATCHZIP_BATCH_ENTRIES", batch)]));
        assert_packed(&t, &format!("batches of {batch}"));
    }
}

/// ZIP64 records and fields on every entry, forced by the debug knob, and
/// kept across a crash by the journal.
#[test]
fn forced_zip64_survives_a_crash() {
    let t = tree();
    let zip64 = ("HATCHZIP_PACK_ZIP64", "1");
    let out = pack(
        &t,
        &[],
        &[
            zip64,
            ("HATCHZIP_BATCH_ENTRIES", "3"),
            ("HATCHZIP_CRASH_AT", "pack-after-journal"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!out.status.success());
    assert_nothing_lost(&t, "zip64");
    // Without the knob: the journal says how the archive was begun.
    assert_ok(&pack(&t, &[], &[]));
    let bytes = fs::read(&t.archive).unwrap();
    assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x06]));
    assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x07]));
    unzip_tests(&t.archive);
    assert_ok(&extract(&t.archive, &t.src, &[]));
    assert_eq!(manifest(&t.src), t.before);
}

/// Folders come back with the times they had before anything was removed
/// from them, though removing a file changes its folder's time.
#[test]
fn folder_times_come_back() {
    let t = tree();
    let times = |root: &Path| -> BTreeMap<String, u64> {
        t.before
            .iter()
            .filter(|(_, n)| matches!(n, Node::Dir { .. }))
            .map(|(name, _)| {
                let m = fs::metadata(root.join(name)).unwrap().modified().unwrap();
                let secs = m.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                (name.clone(), secs)
            })
            .collect()
    };
    // Old enough that a folder touched now would show.
    for name in t.before.keys().rev() {
        if matches!(t.before[name], Node::Dir { .. }) {
            set_folder_time(&t.src.join(name), 1_500_000_000);
        }
    }
    let before = times(&t.src);
    assert_ok(&pack(&t, &[], &[("HATCHZIP_BATCH_ENTRIES", "2")]));
    assert_ok(&extract(&t.archive, &t.src, &[]));
    assert_eq!(times(&t.src), before);
}

/// The index lists a folder ahead of what is in it, whether the pack ran
/// through, was resumed or was finished early.
#[test]
fn the_index_lists_a_folder_before_its_files() {
    let whole = tree();
    assert_ok(&pack(&whole, &[], &[]));
    let resumed = tree();
    crashed(&resumed, "pack-after-index", 0);
    assert_ok(&pack(&resumed, &[], &[]));
    let finished = tree();
    crashed(&finished, "pack-after-journal", 1);
    assert_ok(&finish(&finished));
    for t in [&whole, &resumed, &finished] {
        let names: Vec<String> = entries_of(&t.archive).into_iter().map(|e| e.0).collect();
        for (i, dir) in names.iter().enumerate().filter(|(_, n)| n.ends_with('/')) {
            let early = names[..i].iter().find(|n| n.starts_with(dir.as_str()));
            assert_eq!(early, None, "listed before {dir}");
        }
    }
}

/// Info-ZIP `unzip` goes by the index's order. It leaves a folder it made
/// for a file with default permissions and the time it was made.
#[cfg(unix)]
#[test]
fn unzip_gives_folders_their_permissions_and_times() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let (src, archive) = (tmp.path().join("src"), tmp.path().join("src.zip"));
    let dir = src.join("private");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("key"), b"key").unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    set_folder_time(&dir, 1_500_000_000);
    let args = ["pack", s(&src), "-o", s(&archive), "--remove-sources", "-y"];
    assert_ok(&hatchzip(&[&args[..], &["--keep-free", "0"]].concat(), &[]));

    let out = tmp.path().join("out");
    let unzip = std::process::Command::new("unzip")
        .args(["-q", s(&archive), "-d", s(&out)])
        .output();
    let Ok(run) = unzip else {
        return skipped("unzip_gives_folders", "no unzip", false);
    };
    assert_ok(&run);
    let dir = out.join("private");
    let mode = fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    assert_eq!(folder_time(&dir), 1_500_000_000);
}

#[cfg(unix)]
fn set_folder_time(dir: &Path, secs: u64) {
    fs::File::open(dir)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

/// Windows opens a folder only with backup semantics, and setting a time
/// needs the right to write attributes.
#[cfg(windows)]
fn set_folder_time(dir: &Path, secs: u64) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

fn folder_time(dir: &Path) -> u64 {
    let m = fs::metadata(dir).unwrap().modified().unwrap();
    m.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// CI sets this for every test run, on all three systems.
fn on_ci() -> bool {
    std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some()
}

/// Says in the test run's own output that a test did not run here, and
/// fails where it has to: a skip that nobody sees is a test that passes
/// without testing. Written to the stream itself, which the test harness
/// does not capture.
fn skipped(test: &str, why: &str, must_run: bool) {
    use std::io::Write;
    assert!(!must_run, "{test} has to run here, but: {why}");
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}

/// On APFS, btrfs and XFS, asking what a copy or a snapshot shares flushes a
/// file that is not on disk yet. The plan flushes the whole file system
/// first, once however many files there are, and nowhere else at all.
#[test]
fn the_plan_flushes_once_and_only_where_asking_needs_it() {
    let t = tree();
    let log = t.tmp.path().join("steps.log");
    let run = pack(&t, &["--check"], &[("HATCHZIP_STEP_LOG", s(&log))]);
    assert_ok(&run);
    // Without a step to note there is no file.
    let text = fs::read_to_string(&log).unwrap_or_default();
    let flushes = text.lines().filter(|l| l.starts_with("flush-to-ask "));
    let flushes = flushes.count();
    match std::env::consts::OS {
        "macos" => assert_eq!(flushes, 1, "{text}"),
        // `TMPDIR` can be on btrfs or XFS; set, this says that it is.
        "linux" if std::env::var_os("HATCHZIP_EXPECT_REFLINK").is_some() => {
            assert_eq!(flushes, 1, "{text}")
        }
        "linux" => assert!(flushes <= 1, "{text}"),
        _ => assert_eq!(flushes, 0, "{text}"),
    }
    assert_eq!(manifest(&t.src), t.before);
}

/// The folder that was packed has no entry in the archive, so its own
/// permissions and time are in the journal, and a restore gives them back:
/// whether the pack only took files out of it or removed it altogether.
#[test]
fn the_folders_own_permissions_and_time_come_back_with_a_restore() {
    let all = folders(&tree());
    for (point, after) in [("pack-after-folder-flush", 0), ("pack-after-rmdir", all)] {
        let t = tree();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&t.src, fs::Permissions::from_mode(0o700)).unwrap();
        }
        set_folder_time(&t.src, 1_400_000_000);
        assert_eq!(folder_time(&t.src), 1_400_000_000);
        crashed(&t, point, after);
        if after == all {
            assert!(!t.src.exists(), "the folder itself was to be removed");
        } else {
            assert_ne!(folder_time(&t.src), 1_400_000_000, "removing changes it");
        }
        assert_ok(&restore(&t, &[]));
        assert_restored(&t, point);
        assert_eq!(folder_time(&t.src), 1_400_000_000, "{point}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&t.src).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o700, "{point}");
        }
    }
}

#[test]
fn killed_before_the_journal_exists() {
    for point in ["pack-after-record", "pack-after-create", "pack-after-start"] {
        crash_and_resume(point, &[0]);
    }
}

/// This computer's record of the pack into `archive`, as saved.
fn record_of(archive: &Path) -> Option<Vec<u8>> {
    let archive = fs::canonicalize(archive.parent().unwrap())
        .unwrap()
        .join(archive.file_name().unwrap());
    fs::read_dir(state_dir().join("packs"))
        .ok()?
        .flatten()
        .filter_map(|r| fs::read(r.path()).ok())
        .find(|b| {
            serde_json::from_slice::<serde_json::Value>(b)
                .is_ok_and(|v| v["archive"].as_str() == archive.to_str())
        })
}

#[test]
fn a_run_that_finds_the_working_file_held_leaves_it_and_its_record() {
    let t = tree();
    // Another run recorded the pack and created and locked the working
    // file, and has not saved its journal yet.
    let out = pack(&t, &[], &[("HATCHZIP_CRASH_AT", "pack-after-record")]);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    let record = record_of(&t.archive).expect("the other run's record");
    let other = fs::File::create_new(&t.work).unwrap();
    other.try_lock().unwrap();

    let out = pack(&t, &[], &[]);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("another HatchZip run is packing into"),
        "{}",
        text(&out.stderr)
    );
    assert!(t.work.exists(), "the other run's working file was removed");
    assert_eq!(fs::metadata(&t.work).unwrap().len(), 0);
    assert_eq!(
        record_of(&t.archive).as_deref(),
        Some(record.as_slice()),
        "the other run's record was changed"
    );
    assert!(!t.journal.exists());
    assert_eq!(holdings(&t.src), t.held, "a file was removed");
    drop(other);
}

#[test]
fn a_resume_refuses_another_folder_put_at_the_path() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    // The interrupted folder is moved away and another one takes its name.
    let moved = t.tmp.path().join("site-moved");
    fs::rename(&t.src, &moved).unwrap();
    fs::create_dir(&t.src).unwrap();
    fs::write(t.src.join("index.html"), b"a different folder").unwrap();
    let other = holdings(&t.src);
    let kept = holdings(&moved);

    let out = pack(&t, &[], &[]);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("is not the folder this pack was taking files from"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(holdings(&t.src), other, "the other folder was changed");
    assert_eq!(holdings(&moved), kept, "the interrupted folder was changed");
    assert!(t.journal.exists() && t.work.exists());

    // With the original back at its path, the pack goes on.
    fs::remove_dir_all(&t.src).unwrap();
    fs::rename(&moved, &t.src).unwrap();
    assert_ok(&pack(&t, &[], &[]));
    assert_packed(&t, "after the original folder came back");
}

/// Linux can give a folder made at the path the file number of the one that
/// was there, once that is deleted. The journal is given the new folder's
/// number here, so this does not depend on which one the file system picks.
#[cfg(target_os = "linux")]
#[test]
fn a_resume_refuses_another_folder_with_the_old_file_number() {
    use std::os::unix::fs::MetadataExt;
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    fs::remove_dir_all(&t.src).unwrap();
    fs::create_dir(&t.src).unwrap();
    fs::write(t.src.join("letter.txt"), b"mine").unwrap();
    let number = fs::metadata(&t.src).unwrap().ino();
    common::edit_folder_id(&t.journal, |id| id["file"] = number.into());

    let out = pack(&t, &[], &[]);
    assert_eq!(
        fs::read(t.src.join("letter.txt")).ok().as_deref(),
        Some(&b"mine"[..]),
        "the letter is gone: {out:?}"
    );
    assert!(!out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("is not the folder this pack was taking files from"),
        "{out:?}"
    );
    assert!(t.journal.exists() && t.work.exists());
}

#[test]
fn killed_after_an_entry_is_compressed() {
    let last = files_and_links(&tree()) - 1;
    crash_and_resume("pack-after-entry", &[0, 3, last]);
}

#[test]
fn killed_after_a_batch_is_compressed() {
    crash_and_resume("pack-after-compress", &[0, 2]);
}

#[test]
fn killed_after_the_archive_is_flushed() {
    crash_and_resume("pack-after-flush", &[0, 2]);
}

#[test]
fn killed_after_a_batch_is_verified() {
    crash_and_resume("pack-after-verify", &[0, 2]);
}

#[test]
fn killed_while_pairing_a_journal_with_the_archive() {
    for point in ["pack-checkpoint-prepared", "pack-checkpoint-written"] {
        crash_and_resume(point, &[0, 1]);
    }
}

#[test]
fn killed_after_the_journal_commits_a_batch() {
    crash_and_resume("pack-after-journal", &[0, 1, 2]);
}

/// Killed with half of a batch's records on disk, as a power cut in the
/// middle of the append leaves them: the torn record and what follows it
/// are ignored, none of the batch's sources was removed, and the resume
/// writes its records after the last whole one.
#[test]
fn killed_in_the_middle_of_a_record() {
    for after in [0, 1, 2] {
        let t = tree();
        crashed(&t, "pack-torn-record", after);
        assert!(journal_of(&t.journal).1 > 0, "#{after}: nothing was torn");
        assert_ok(&pack(&t, &[], &[("HATCHZIP_BATCH_ENTRIES", "3")]));
        assert_packed(&t, &format!("pack-torn-record#{after}"));
    }
    // One file a batch: the torn append is the batch's only record, so the
    // journal commits only the batches before it. With none committed
    // (`after` 0) the resume appends over the torn bytes; with some, it
    // first saves the journal whole, which drops them.
    for (after, whole) in [(0, 0), (1, 1), (4, 4)] {
        let t = tree();
        let out = pack(
            &t,
            &[],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "pack-torn-record"),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ],
        );
        assert!(!out.status.success(), "#{after} should have crashed");
        let when = format!("pack-torn-record#{after}, one a batch");
        assert_nothing_lost(&t, &when);
        let (journal, torn) = journal_of(&t.journal);
        assert!(torn > 0, "{when}: nothing was torn");
        let committed = journal["entries"].as_array().unwrap().len();
        assert_eq!(committed, whole, "{when}");
        assert_ok(&pack(&t, &[], &[("HATCHZIP_BATCH_ENTRIES", "1")]));
        assert_packed(&t, &when);
    }
}

/// A resume removes the sources of committed entries only once the journal
/// that commits them is flushed. Records it read from the log may have been
/// in memory only, so it saves the journal whole first. Killed after the
/// first such removal, the records are dropped as a power cut would drop
/// them if they had never been flushed, and every file is still somewhere.
#[test]
fn a_resume_flushes_the_log_before_it_removes_anything() {
    let t = tree();
    crashed(&t, "pack-after-journal", 0);
    assert!(
        !journal_of(&t.journal).0["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let out = pack(
        &t,
        &[],
        &[
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!out.status.success());
    assert_ne!(manifest(&t.src), t.before, "nothing was removed");
    let mut bytes = fs::read(&t.journal).unwrap();
    let snapshot = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
    bytes.truncate(snapshot);
    fs::write(&t.journal, &bytes).unwrap();
    assert_nothing_lost(&t, "the log lost after a resume removed a file");
    assert_ok(&pack(&t, &[], &[]));
    assert_packed(&t, "after the log was lost");
}

/// Killed once the resume has made the log durable, before it removed
/// anything.
#[test]
fn killed_after_the_log_is_made_durable() {
    let t = tree();
    crashed(&t, "pack-after-journal", 0);
    crashed(&t, "pack-after-durable", 0);
    // The records are in the snapshot now.
    let bytes = fs::read(&t.journal).unwrap();
    assert_eq!(
        bytes.iter().position(|&b| b == b'\n'),
        Some(bytes.len() - 1)
    );
    assert!(
        !journal_of(&t.journal).0["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_ok(&pack(&t, &[], &[]));
    assert_packed(&t, "pack-after-durable#0");
}

/// Model a pack from before journal checkpoints. Replace the first
/// header's private field with padding so the original offsets still fit.
fn legacy_snapshot(t: &Tree) -> serde_json::Value {
    let mut j = journal_of(&t.journal).0;
    j.as_object_mut().unwrap().remove("paired");
    let mut work = fs::read(&t.work).unwrap();
    let n = |at| usize::from(u16::from_le_bytes([work[at], work[at + 1]]));
    let end = 30 + n(26) + n(28);
    let at = end - 108;
    assert_eq!(&work[at..at + 4], &[0x5a, 0x48, 104, 0]);
    work[at..at + 2].copy_from_slice(&0xffff_u16.to_le_bytes());
    work[at + 4..end].fill(0);
    fs::write(&t.work, work).unwrap();
    j
}

/// A journal written before the log, version 1, is resumed: the files it
/// commits are compared and removed, and the rest are packed.
#[test]
fn a_version_1_journal_is_resumed() {
    for point in ["pack-after-journal", "pack-after-remove"] {
        let t = tree();
        crashed(&t, point, 1);
        let mut journal = legacy_snapshot(&t);
        assert!(!journal["entries"].as_array().unwrap().is_empty());
        journal["version"] = 1.into();
        fs::write(&t.journal, serde_json::to_vec(&journal).unwrap()).unwrap();
        assert_nothing_lost(&t, point);
        assert_ok(&pack(&t, &[], &[]));
        assert_packed(&t, &format!("{point}, version 1"));
    }
}

#[test]
fn killed_after_each_source_is_removed() {
    let last = files_and_links(&tree()) - 1;
    crash_and_resume("pack-after-remove", &[0, 1, 4, last]);
}

#[test]
fn killed_after_the_folders_are_flushed() {
    crash_and_resume("pack-after-folder-flush", &[0, 2]);
}

#[test]
fn killed_around_the_index() {
    for point in ["pack-after-index", "pack-after-done", "pack-after-rename"] {
        crash_and_resume(point, &[0]);
    }
}

/// The last folder a run removes is the folder that was packed, so the
/// resume after that kill is given a folder that no longer exists.
#[test]
fn killed_after_each_folder_is_removed() {
    let all = folders(&tree());
    crash_and_resume("pack-after-rmdir", &[0, 3, all - 1, all]);
}

/// A resume that finds the folder already removed says it is gone, not
/// that it was kept.
#[test]
fn a_resume_after_the_folder_is_removed_says_it_is_gone() {
    let t = tree();
    crashed(&t, "pack-after-rmdir", folders(&t));
    assert!(!t.src.exists());
    let out = pack(&t, &[], &[]);
    assert_ok(&out);
    let said = text(&out.stdout);
    assert!(said.contains("was removed"), "{said}");
    assert!(!said.contains("it was kept"), "{said}");
    assert_packed(&t, "resumed after the folder was removed");
}

#[test]
fn a_resume_after_the_folder_is_removed_finds_the_archive_in_an_output_folder() {
    let t = tree();
    let out_dir = t.tmp.path().join("out_dir");
    fs::create_dir_all(&out_dir).unwrap();
    let archive = out_dir.join(format!(
        "{}.zip",
        t.src.file_name().unwrap().to_str().unwrap()
    ));
    let after = folders(&t).to_string();
    let crashed = hatchzip(
        &[
            "pack",
            s(&t.src),
            "-o",
            s(&out_dir),
            "--remove-sources",
            "--yes",
            "--keep-free",
            "0",
        ],
        &[
            ("HATCHZIP_CRASH_AT", "pack-after-rmdir"),
            ("HATCHZIP_CRASH_AFTER", &after),
        ],
    );
    assert!(!crashed.status.success(), "{}", text(&crashed.stderr));
    assert!(!t.src.exists());
    let resumed = hatchzip(
        &[
            "pack",
            s(&t.src),
            "-o",
            s(&out_dir),
            "--remove-sources",
            "--yes",
            "--keep-free",
            "0",
        ],
        &[],
    );
    assert_ok(&resumed);
    assert!(archive.exists());
    assert!(!PathBuf::from(format!("{}.hatchzip-pack", archive.display())).exists());
}

/// Killed again and again, at the removal of every second file, until a
/// run gets through.
#[test]
fn survives_being_killed_over_and_over() {
    let t = tree();
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "3"),
        ("HATCHZIP_CRASH_AT", "pack-after-remove"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];
    let mut kills = 0;
    while !pack(&t, &[], &env).status.success() {
        kills += 1;
        assert_nothing_lost(&t, &format!("kill {kills}"));
        assert!(kills < 50, "the pack never finished");
    }
    assert!(kills >= 2, "only {kills} kills");
    assert_packed(&t, "killed repeatedly");
}

/// `--restore` after a kill at any point puts every file back.
#[test]
fn restore_after_a_kill_returns_the_folder() {
    let t = tree();
    let all = folders(&t);
    for (point, after) in [
        ("pack-after-start", 0),
        ("pack-after-compress", 0),
        ("pack-after-journal", 0),
        ("pack-after-journal", 2),
        ("pack-after-remove", 3),
        ("pack-after-index", 0),
        ("pack-after-done", 0),
        ("pack-after-rename", 0),
        ("pack-after-rmdir", 2),
        ("pack-after-rmdir", all),
    ] {
        let t = tree();
        crashed(&t, point, after);
        let out = restore(&t, &[]);
        assert_ok(&out);
        assert_restored(&t, &format!("restore after {point}#{after}"));
    }
}

/// On FAT and exFAT a file gets its name by first taking it with an empty
/// file, then renaming its finished part file over that. A run stopped in
/// between leaves both. The restore takes them as its own, so the
/// archive's file ends up under its name with nothing kept beside it. An
/// empty file with no part file beside it may be another program's, and is
/// kept.
#[test]
fn an_empty_file_left_at_a_name_is_taken_back_by_the_restore() {
    for with_part in [true, false] {
        // A restore stopped after it wrote a file in a batch it never
        // committed: the first stop that leaves one of the files the pack
        // removed back in the folder.
        let (t, gone) = (0..)
            .find_map(|after: u32| {
                let t = tree();
                crashed(&t, "pack-after-remove", 3);
                let missing: Vec<String> = t
                    .before
                    .iter()
                    .filter(|(rel, n)| matches!(n, Node::File { .. }) && !t.src.join(rel).exists())
                    .map(|(rel, _)| rel.clone())
                    .collect();
                let killed = restore(
                    &t,
                    &[
                        ("HATCHZIP_BATCH_ENTRIES", "1"),
                        ("HATCHZIP_CRASH_AT", "after-extract"),
                        ("HATCHZIP_CRASH_AFTER", &after.to_string()),
                    ],
                );
                assert!(!killed.status.success(), "no stop left a file to take");
                let gone = missing
                    .into_iter()
                    .find(|r| fs::metadata(t.src.join(r)).is_ok_and(|m| m.len() > 0))?;
                Some((t, gone))
            })
            .unwrap();
        let gone = &gone;
        // What a stop between taking the name and the rename leaves.
        let mut part = t.src.join(gone).into_os_string();
        part.push(".hatchzip-part");
        if with_part {
            fs::rename(t.src.join(gone), &part).unwrap();
        } else {
            fs::remove_file(t.src.join(gone)).unwrap();
        }
        fs::File::create(t.src.join(gone)).unwrap();
        assert_ok(&restore(&t, &[]));
        if with_part {
            assert_restored(&t, &format!("an empty file left at {gone}"));
        } else {
            assert_eq!(fs::read(t.src.join(gone)).unwrap(), b"", "{gone}");
        }
    }
}

/// `--restore` itself killed at each of its steps, and at both commit
/// points of the extraction it runs, then run again.
#[test]
fn restore_killed_at_every_step_completes_on_the_next_run() {
    for (point, after) in [
        ("pack-restore-marked", 0),
        ("pack-after-remove", 0),
        ("pack-restore-settled", 0),
        ("pack-restore-after-index", 0),
        ("pack-restore-after-done", 0),
        ("pack-restore-named", 0),
        ("after-extract", 0),
        ("after-extract", 2),
        ("after-journal", 0),
        ("after-journal", 3),
        ("removed-journal", 0),
        ("pack-restore-extracted", 0),
    ] {
        let t = tree();
        // Two batches committed, the second one's sources not yet removed.
        crashed(&t, "pack-after-journal", 1);
        let killed = restore(
            &t,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ],
        );
        assert!(
            !killed.status.success(),
            "restore should have crashed at {point}#{after}"
        );
        // A pack can no longer go on once its restore began.
        let again = pack(&t, &[], &[]);
        assert!(!again.status.success(), "{point}#{after}");
        assert_ok(&restore(&t, &[]));
        assert_restored(&t, &format!("restore killed at {point}#{after}"));
    }
}

/// A batch of a restore that fills the disk is not taken back, since the
/// folder may hold other files: the restore stops for want of space, as
/// it did, rather than meeting its own files in the way, and the next run
/// finishes (#424).
#[test]
fn a_restore_batch_that_fills_the_disk_stops_for_space() {
    let t = tree();
    // Two batches committed, the second one's sources not yet removed.
    crashed(&t, "pack-after-journal", 1);
    let stopped = restore(&t, &[("HATCHZIP_FULL_ABOVE", "1")]);
    let said = format!("{}{}", text(&stopped.stdout), text(&stopped.stderr));
    assert!(!stopped.status.success(), "{said}");
    assert!(said.contains("not enough disk space to continue"), "{said}");
    assert!(!said.contains("in the way"), "{said}");
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "after a full disk");
}

/// The file that is there while a pack runs is named after the archive, so
/// a restore takes that name and the journal's too.
#[test]
fn restore_takes_the_archive_by_any_of_its_names() {
    for name in ["site.zip.hatchzip-packing", "site.zip.hatchzip-pack"] {
        let t = tree();
        crashed(&t, "pack-after-journal", 0);
        let given = t.tmp.path().join(name);
        assert_ok(&hatchzip(
            &["pack", "--restore", s(&given), "--keep-free", "0"],
            &[],
        ));
        assert_restored(&t, name);
    }
}

/// A file that changed in the folder after its batch was committed is not
/// removed by the restore, and the archive's copy comes back beside it.
#[test]
fn restore_keeps_a_file_that_changed_and_brings_its_copy_back_beside_it() {
    let t = tree();
    crashed(&t, "pack-after-journal", 0);
    // Committed in the opening batch and not yet removed.
    let name = "empty.txt";
    assert!(t.src.join(name).is_file());
    fs::write(t.src.join(name), b"written after it was packed").unwrap();
    let out = restore(&t, &[]);
    assert_ok(&out);
    assert!(text(&out.stdout).contains("had changed"), "{out:?}");
    assert_eq!(
        fs::read(t.src.join(name)).unwrap(),
        b"written after it was packed"
    );
    assert_eq!(fs::read(t.src.join("empty (2).txt")).unwrap(), b"");
    let mut now = manifest(&t.src);
    now.remove("empty (2).txt");
    now.remove(name);
    let mut before = manifest_without(&t, name);
    before.remove("empty (2).txt");
    assert_eq!(now, before);
}

/// The folder with `changed` holding what the test wrote there, the
/// archive's copy of each next to it under a numbered name, and everything
/// else as it was before the pack.
fn assert_restored_beside(t: &Tree, changed: &[(&str, &str, &[u8])], when: &str) {
    let mut now = manifest(&t.src);
    let mut before = manifest(&sample(TempDir::new().unwrap().path()));
    assert!(before == t.before, "two samples differ");
    for (name, beside, wrote) in changed {
        assert_eq!(
            fs::read(t.src.join(name)).unwrap(),
            *wrote,
            "{when}: {name} is not what was put in the folder"
        );
        let Held::File(packed) = &t.held[*name] else {
            panic!("{name} is not a file");
        };
        assert_eq!(
            &fs::read(t.src.join(beside)).unwrap(),
            packed,
            "{when}: {beside} is not the archive's copy"
        );
        now.remove(*name);
        before.remove(*name);
        assert!(now.remove(*beside).is_some());
    }
    assert_eq!(now, before, "{when}: the rest of the tree changed");
    for p in [
        &t.archive,
        &t.work,
        &t.journal,
        &t.tmp.path().join("site.zip.hatchzip"),
        &t.src.join(".hatchzip-replaced"),
    ] {
        assert!(!p.exists(), "{when}: {} is left", p.display());
    }
}

/// A restore that was interrupted goes on in a folder its person may have
/// used meanwhile. A file they put at the path of an entry not yet back is
/// theirs: it is never deleted or written over, and the archive's copy
/// comes back next to it. One that holds the entry's own bytes is no loss
/// either way and comes back once.
#[test]
fn a_resumed_restore_keeps_a_file_put_in_the_folder_meanwhile() {
    let t = tree();
    crashed(&t, "pack-after-journal", 2);
    let killed = restore(
        &t,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!killed.status.success(), "restore should have crashed");
    // Neither is back yet: the extraction goes from the last entry down.
    let (mine, same) = ("index.html", "deep/a/b/c/d/e/f/leaf.txt");
    assert!(!t.src.join(mine).exists() && !t.src.join(same).exists());
    fs::write(t.src.join(mine), b"written while the restore was stopped").unwrap();
    fs::create_dir_all(t.src.join(same).parent().unwrap()).unwrap();
    fs::write(t.src.join(same), b"leaf").unwrap();
    let out = restore(&t, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert_ok(&out);
    assert!(text(&out.stdout).contains("next to it"), "{out:?}");
    assert!(!t.src.join("deep/a/b/c/d/e/f/leaf (2).txt").exists());
    assert_restored_beside(
        &t,
        &[(
            mine,
            "index (2).html",
            b"written while the restore was stopped",
        )],
        "resumed restore",
    );
}

/// A file that turns up at an entry's path while the restore is writing
/// that entry is not written over: the run finds it and keeps both.
#[test]
fn a_file_that_appears_while_a_restore_runs_is_kept() {
    for point in ["pack-after-journal", "pack-after-rename"] {
        let t = tree();
        crashed(&t, point, 0);
        let out = restore(
            &t,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_APPEAR", "leaf.txt"),
            ],
        );
        assert_ok(&out);
        assert_restored_beside(
            &t,
            &[(
                "deep/a/b/c/d/e/f/leaf.txt",
                "deep/a/b/c/d/e/f/leaf (2).txt",
                b"appeared while the files were put back",
            )],
            point,
        );
    }
}

/// The files a restore finds in the way are moved aside and put back at the
/// end. Killed while it lists them, moves them or puts them back, and with
/// another file put in the folder before the next run, it loses none.
#[test]
fn a_restore_killed_while_it_moves_files_aside_keeps_every_one() {
    for (point, after) in [
        ("reconcile-journaled", 0),
        ("set-aside", 0),
        ("set-aside", 1),
        ("settle", 0),
        ("settle", 1),
    ] {
        let t = tree();
        // One batch is committed, and its three files are still here.
        crashed(&t, "pack-after-journal", 0);
        let (a, b, c) = (
            "empty.txt",
            "deep/a/b/c/d/e/f/leaf.txt",
            "emoji 🎉/Ünïcödé ñame.md",
        );
        fs::write(t.src.join(a), b"changed after it was packed").unwrap();
        fs::write(t.src.join(b), b"changed too").unwrap();
        let killed = restore(
            &t,
            &[
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &after.to_string()),
            ],
        );
        assert!(
            !killed.status.success(),
            "restore should have crashed at {point}#{after}"
        );
        let when = format!("killed at {point}#{after}");
        let mut changed: Vec<(&str, &str, &[u8])> = vec![
            (a, "empty (2).txt", b"changed after it was packed"),
            (b, "deep/a/b/c/d/e/f/leaf (2).txt", b"changed too"),
        ];
        // The restore removed this one, which the archive held byte for
        // byte. Until the end it is not back, and the name is free.
        if !point.starts_with("settle") {
            assert!(!t.src.join(c).exists(), "{when}");
            fs::write(t.src.join(c), b"put there between two runs").unwrap();
            changed.push((
                c,
                "emoji 🎉/Ünïcödé ñame (2).md",
                b"put there between two runs",
            ));
        }
        assert_ok(&restore(&t, &[]));
        assert_restored_beside(&t, &changed, &when);
    }
}

#[test]
fn restore_needs_a_pack_to_undo() {
    let t = tree();
    let before = manifest(t.tmp.path());
    let out = restore(&t, &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("nothing to put back"), "{out:?}");
    assert_eq!(manifest(t.tmp.path()), before);
}

/// The folder as it was before anything ran, without one of its files.
fn manifest_without(t: &Tree, name: &str) -> BTreeMap<String, Node> {
    // `Node` is not `Clone`; a second sample tree gives the same manifest.
    let again = TempDir::new().unwrap();
    let mut m = manifest(&sample(again.path()));
    assert!(m == t.before, "two samples differ");
    m.remove(name);
    m
}

/// What the test's change left in the file it touched.
fn touched(how: &str, was: &[u8]) -> Option<Vec<u8>> {
    match how {
        "grow" => Some([was, b"grown while packing"].concat()),
        "shrink" => Some(was[..1].to_vec()),
        "replace" => Some(vec![b'r'; was.len()]),
        _ => None,
    }
}

/// A file changed by another program at `moment`, in each way: nothing of
/// what it holds now is removed, every other file is packed and removed,
/// and the run says which file it left.
fn source_changes_at(moment: &str, packed: bool) {
    // The file the opening batch starts with.
    let name = "deep/a/b/c/d/e/f/leaf.txt";
    for how in ["grow", "shrink", "replace", "delete"] {
        let when = format!("{how} at {moment}");
        let t = tree();
        let Held::File(was) = t.held[name].clone() else {
            panic!("{name} is a file");
        };
        let spec = format!("{moment}:{how}:{name}");
        let out = pack(
            &t,
            &[],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "3"),
                ("HATCHZIP_PACK_TOUCH", &spec),
            ],
        );
        let now = touched(how, &was);
        match &now {
            Some(now) => {
                assert_eq!(
                    fs::read(t.src.join(name)).unwrap(),
                    *now,
                    "{when}: the changed file was not left as it is"
                );
                assert_eq!(out.status.code(), Some(1), "{when}: {out:?}");
                assert!(text(&out.stderr).contains(name), "{when}: {out:?}");
                assert_eq!(holdings(&t.src).len(), 1, "{when}: other files were left");
            }
            // Deleted by someone else: nothing is left to keep or to say,
            // unless the file never reached the archive.
            None => {
                assert!(!t.src.join(name).exists(), "{when}");
                assert_eq!(
                    out.status.code(),
                    Some(i32::from(!packed)),
                    "{when}: {out:?}"
                );
            }
        }
        assert!(!t.work.exists() && !t.journal.exists(), "{when}");
        unzip_tests(&t.archive);
        let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
        for (other, held) in &t.held {
            let Held::File(bytes) = held else {
                continue;
            };
            if other == name && !packed {
                assert!(zip.by_name(other).is_err(), "{when}: {other} was packed");
                continue;
            }
            // Packed as it was read, which is before it changed.
            let mut data = Vec::new();
            zip.by_name(other).unwrap().read_to_end(&mut data).unwrap();
            assert!(data == *bytes, "{when}: {other} differs in the archive");
            assert!(
                other == name || !t.src.join(other).exists(),
                "{when}: {other} was not removed"
            );
        }
    }
}

#[test]
fn a_source_changed_before_it_is_opened_is_left_out() {
    source_changes_at("listed", false);
}

/// On Linux and macOS nothing keeps another program from changing a file
/// pack is reading, so the change has to be noticed.
#[cfg(unix)]
#[test]
fn a_source_changed_while_it_is_read_is_left_out() {
    source_changes_at("reading", false);
}

/// Windows keeps other programs from writing to, replacing or deleting a
/// file pack has open, so there the same attempts are refused by the
/// system, and the file goes into the archive as it was.
#[cfg(windows)]
#[test]
fn a_source_cannot_be_changed_while_it_is_read() {
    let name = "deep/a/b/c/d/e/f/leaf.txt";
    for how in ["grow", "shrink", "delete", "replace"] {
        let t = tree();
        let spec = format!("reading:{how}:{name}");
        let out = pack(
            &t,
            &[],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "3"),
                ("HATCHZIP_PACK_TOUCH", &spec),
            ],
        );
        // The attempt was made, and it failed.
        let err = text(&out.stderr);
        assert!(
            err.contains("touching") && err.contains("failed"),
            "{how}: {err}"
        );
        if how != "replace" {
            assert_ok(&out);
            assert_packed(&t, how);
            continue;
        }
        // The file that was to take its place could not, and is still next
        // to where it was: something that appeared while the folder was
        // packed, which is left and listed.
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(err.contains("appeared while it was packed"), "{err}");
        let swap = t.src.join(format!("{name}.swap"));
        assert!(swap.is_file() && !t.src.join(name).exists());
        let Held::File(bytes) = &t.held[name] else {
            panic!("{name} is a file");
        };
        let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
        let mut data = Vec::new();
        zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
        assert!(data == *bytes, "{name} differs in the archive");
    }
}

#[test]
fn a_source_changed_before_it_is_compared_is_kept() {
    source_changes_at("flushed", true);
}

#[test]
fn a_source_changed_after_it_is_compared_is_kept() {
    source_changes_at("verified", true);
}

#[test]
fn a_source_changed_after_the_commit_is_kept() {
    source_changes_at("committed", true);
}

/// Every refusal leaves the folder and everything next to it as it was.
fn assert_refused(t: &Tree, out: &Output, says: &str) {
    let err = text(&out.stderr) + &text(&out.stdout);
    assert!(!out.status.success(), "should be refused:\n{err}");
    assert!(err.contains(says), "expected '{says}' in:\n{err}");
    assert_eq!(manifest(&t.src), t.before, "a refusal changed the folder");
    assert_eq!(holdings(&t.src), t.held);
    let left: Vec<String> = fs::read_dir(t.tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "site" && n != "bystander.txt")
        .collect();
    assert!(left.is_empty(), "a refusal left {left:?}");
}

#[test]
fn check_writes_nothing_and_says_what_it_needs() {
    let t = tree();
    let out = pack(&t, &["--check"], &[]);
    assert_ok(&out);
    let said = text(&out.stdout);
    for part in [
        "required",
        "keeping the folder needs",
        "Nothing was modified",
    ] {
        assert!(said.contains(part), "{said}");
    }
    assert_refused(
        &t,
        &pack(&t, &["--check"], &[("HATCHZIP_FREE", "1000")]),
        "Not enough free space",
    );
    assert_eq!(
        pack(&t, &["--check"], &[("HATCHZIP_FREE", "1000")])
            .status
            .code(),
        Some(3)
    );
}

#[test]
fn too_little_space_for_the_largest_file_is_refused() {
    let t = tree();
    let out = pack(&t, &[], &[("HATCHZIP_FREE", "200000")]);
    assert_eq!(out.status.code(), Some(3));
    assert_refused(&t, &out, "Not enough free space");
}

/// With room for the largest file and little more, the folder is packed in
/// several batches, each sized to what is free.
#[test]
fn a_disk_with_room_for_one_file_at_a_time_is_enough() {
    let t = tree();
    let whole: usize = t
        .held
        .values()
        .map(|h| match h {
            Held::File(b) => b.len(),
            Held::Link(_) => 0,
        })
        .sum();
    // The largest file is 1.5 MB; all of them would not fit.
    let free = "1700000";
    assert!(whole > 1_700_000);
    assert_ok(&pack(&t, &["--store"], &[("HATCHZIP_FREE", free)]));
    assert!(!t.src.exists());
    assert_ok(&extract(&t.archive, &t.src, &[]));
    assert_eq!(manifest(&t.src), t.before);
}

#[test]
fn outside_a_terminal_it_asks_for_yes() {
    let t = tree();
    let out = hatchzip(
        &["pack", s(&t.src), "-o", s(&t.archive), "--remove-sources"],
        &[],
    );
    assert_refused(&t, &out, "--yes");
}

#[test]
fn an_existing_archive_or_a_stray_file_is_never_written_over() {
    let t = tree();
    fs::write(&t.archive, b"someone's file").unwrap();
    let out = pack(&t, &[], &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("already exists"));
    assert_eq!(fs::read(&t.archive).unwrap(), b"someone's file");
    assert_eq!(manifest(&t.src), t.before);
    fs::remove_file(&t.archive).unwrap();

    fs::write(&t.work, b"someone's notes").unwrap();
    let out = pack(&t, &[], &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("has no journal"), "{out:?}");
    assert_eq!(fs::read(&t.work).unwrap(), b"someone's notes");
    assert_eq!(manifest(&t.src), t.before);
}

/// A journal next to the archive proves nothing: only a pack this computer
/// recorded starting is resumed or restored.
#[test]
fn a_journal_this_computer_did_not_write_is_refused() {
    // A real journal and archive, moved next to another folder.
    let made = tree();
    crashed(&made, "pack-after-journal", 1);
    let t = tree();
    let mut journal = legacy_snapshot(&made);
    journal["source"] = s(&fs::canonicalize(&t.src).unwrap()).into();
    journal["archive"] = s(&fs::canonicalize(t.tmp.path()).unwrap().join("site.zip")).into();
    fs::write(&t.journal, serde_json::to_vec(&journal).unwrap()).unwrap();
    fs::copy(&made.work, &t.work).unwrap();
    let planted = (fs::read(&t.journal).unwrap(), fs::read(&t.work).unwrap());
    for out in [pack(&t, &[], &[]), restore(&t, &[])] {
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("no record"), "{out:?}");
        assert_eq!(manifest(&t.src), t.before);
        assert_eq!(fs::read(&t.journal).unwrap(), planted.0);
        assert_eq!(fs::read(&t.work).unwrap(), planted.1);
    }
}

/// Removes this computer's record of the pack into `archive`, as moving the
/// drive to another computer, another user or a reset profile would.
fn lose_record(archive: &Path) {
    let archive = fs::canonicalize(archive.parent().unwrap())
        .unwrap()
        .join(archive.file_name().unwrap());
    let mut lost = 0;
    for r in fs::read_dir(state_dir().join("packs")).unwrap() {
        let path = r.unwrap().path();
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if v["archive"].as_str() == archive.to_str() {
            fs::remove_file(&path).unwrap();
            lost += 1;
        }
    }
    assert_eq!(lost, 1, "this pack has one record");
}

fn finish(t: &Tree) -> Output {
    hatchzip(&["pack", "--finish", s(&t.archive)], &[])
}

/// A pack whose record is lost cannot go on: a resume removes files, and
/// the journal alone proves nothing. `--finish` is the way on that needs no
/// record. It makes the archive a normal ZIP of what was packed and touches
/// nothing in the folder.
#[test]
fn a_pack_whose_record_is_lost_can_be_finished_as_it_is() {
    for (point, after) in [
        ("pack-after-journal", 1),
        ("pack-after-remove", 4),
        ("pack-after-compress", 1),
        ("pack-after-index", 0),
        ("pack-after-done", 0),
    ] {
        let when = format!("{point}#{after}");
        let t = tree();
        crashed(&t, point, after);
        let journal = journal_of(&t.journal).0;
        let committed: Vec<String> = journal["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_owned())
            .collect();
        assert!(!committed.is_empty(), "{when}");
        lose_record(&t.archive);
        let folder = (manifest(&t.src), holdings(&t.src));

        // Neither the same command nor a restore follows the journal now.
        for out in [pack(&t, &[], &[]), restore(&t, &[])] {
            assert!(!out.status.success(), "{when}");
            let err = text(&out.stderr);
            assert!(err.contains("no record"), "{when}: {err}");
            assert!(err.contains("--finish") && err.contains("--into"), "{err}");
            assert_eq!((manifest(&t.src), holdings(&t.src)), folder, "{when}");
        }

        let out = finish(&t);
        assert_ok(&out);
        assert!(text(&out.stdout).contains("Nothing more was removed"));
        assert_eq!(
            (manifest(&t.src), holdings(&t.src)),
            folder,
            "{when}: --finish changed the folder"
        );
        assert!(!t.work.exists() && !t.journal.exists(), "{when}: leftovers");
        unzip_tests(&t.archive);
        // Every file is in the folder or in the archive, as it was.
        let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
        for (name, held) in &t.held {
            let packed = committed.contains(name);
            assert!(
                packed || t.src.join(name).symlink_metadata().is_ok(),
                "{when}: {name} is nowhere"
            );
            let Held::File(bytes) = held else {
                continue;
            };
            if packed {
                let mut data = Vec::new();
                zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
                assert!(data == *bytes, "{when}: {name} differs in the archive");
            } else {
                assert!(
                    zip.by_name(name).is_err(),
                    "{when}: {name} was not committed"
                );
            }
        }
        // And nothing is left that a later run would take for a pack.
        let again = finish(&t);
        assert!(!again.status.success());
        assert!(text(&again.stderr).contains("nothing to finish"));
    }
}

/// `--finish` killed at each of its steps completes on the next run, and
/// the folder is never touched.
#[test]
fn finish_killed_at_every_step_completes_on_the_next_run() {
    for point in [
        "pack-finish-after-index",
        "pack-finish-after-done",
        "pack-finish-named",
    ] {
        let t = tree();
        crashed(&t, "pack-after-journal", 1);
        let folder = (manifest(&t.src), holdings(&t.src));
        let killed = hatchzip(
            &["pack", "--finish", s(&t.archive)],
            &[("HATCHZIP_CRASH_AT", point)],
        );
        assert!(!killed.status.success(), "{point} should have crashed");
        assert_nothing_lost(&t, point);
        assert_ok(&finish(&t));
        assert_eq!((manifest(&t.src), holdings(&t.src)), folder, "{point}");
        assert!(
            !t.work.exists() && !t.journal.exists(),
            "{point}: leftovers"
        );
        assert_forgotten(&t.archive);
        unzip_tests(&t.archive);
        let zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
        assert!(zip.len() >= 6, "{point}: {} entries", zip.len());
    }
}

/// A batch the extraction wrote and never committed leaves its files in
/// the folder. The next run compares each with the archive and removes the
/// ones that hold the entry's bytes, which the entry then brings back.
/// Killed right after such a removal, it still loses nothing.
#[test]
fn a_restore_killed_while_it_clears_an_uncommitted_batch_completes() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    // The folder entries are the last in the archive, so they are the
    // batches that come out ahead of any file.
    let dirs = folders(&t).to_string();
    for (point, after) in [("after-extract", dirs.as_str()), ("reconcile-removed", "0")] {
        let killed = restore(
            &t,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ],
        );
        assert!(!killed.status.success(), "{point} should have crashed");
    }
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "an uncommitted batch cleared");
}

/// `--restore` without a record only goes ahead into a folder the person
/// names. It removes nothing there: what the pack had not removed yet is
/// found by the extraction, compared, and kept. Killed before or after it
/// records itself, it goes on: with the folder named again before, as any
/// restore after.
#[test]
fn a_pack_whose_record_is_lost_is_put_back_into_a_folder_that_is_named() {
    for (point, after, kill) in [
        ("pack-after-journal", 1, None),
        ("pack-after-remove", 4, None),
        ("pack-after-journal", 1, Some("pack-restore-after-done")),
        ("pack-after-journal", 1, Some("pack-restore-recorded")),
        ("pack-after-journal", 1, Some("pack-restore-begun")),
    ] {
        let when = format!("{point}#{after}, killed at {kill:?}");
        let t = tree();
        crashed(&t, point, after);
        lose_record(&t.archive);
        // A file that changed since it was packed is the person's. In the
        // second batch, so one of the two kills leaves it in the folder.
        let changed = "index.html";
        let still_there = t.src.join(changed).exists();
        if still_there {
            fs::write(t.src.join(changed), b"changed, and the record is lost").unwrap();
        }
        let refused = restore(&t, &[]);
        assert!(!refused.status.success(), "{when}");
        assert!(text(&refused.stderr).contains("--into"), "{refused:?}");

        let into = |env: &[(&str, &str)]| {
            hatchzip(
                &[
                    "pack",
                    "--restore",
                    s(&t.archive),
                    "--into",
                    s(&t.src),
                    "--keep-free",
                    "0",
                ],
                env,
            )
        };
        let out = match kill {
            None => into(&[]),
            Some(kill) => {
                let killed = into(&[("HATCHZIP_CRASH_AT", kill)]);
                assert!(!killed.status.success(), "{when}: should have crashed");
                match kill {
                    // Not recorded yet, so the folder is named again.
                    "pack-restore-after-done" => {
                        assert!(!restore(&t, &[]).status.success(), "{when}");
                        into(&[])
                    }
                    _ => restore(&t, &[]),
                }
            }
        };
        assert_ok(&out);
        if still_there {
            assert_restored_beside(
                &t,
                &[(
                    changed,
                    "index (2).html",
                    b"changed, and the record is lost",
                )],
                &when,
            );
        } else {
            assert_restored(&t, &when);
        }
        assert_forgotten(&t.archive);
    }
}

/// The same after the drive was moved: the archive and the folder are at
/// other paths than the journal names, and the person names both.
#[test]
fn a_pack_moved_elsewhere_is_put_back_where_the_person_says() {
    let t = tree();
    crashed(&t, "pack-after-remove", 4);
    lose_record(&t.archive);
    let moved = TempDir::new().unwrap();
    for name in [
        "site",
        "site.zip.hatchzip-pack",
        "site.zip.hatchzip-packing",
    ] {
        fs::rename(t.tmp.path().join(name), moved.path().join(name)).unwrap();
    }
    let (archive, src) = (moved.path().join("site.zip"), moved.path().join("site"));
    let refused = hatchzip(&["pack", "--restore", s(&archive), "--keep-free", "0"], &[]);
    assert!(!refused.status.success());
    let out = hatchzip(
        &[
            "pack",
            "--restore",
            s(&archive),
            "--into",
            s(&src),
            "--keep-free",
            "0",
        ],
        &[],
    );
    assert_ok(&out);
    assert_eq!(manifest(&src), t.before, "the tree came back changed");
    let left: Vec<_> = fs::read_dir(moved.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "site")
        .collect();
    assert!(left.is_empty(), "left next to the folder: {left:?}");
    assert_forgotten(&archive);
}

/// A journal that is older than the archive, as a drive that did not keep
/// its writes in order can leave after a power cut: the archive holds
/// files past what the journal records, and they are gone from the folder.
/// Cutting the archive back to the journal would lose them, so nothing is
/// cut and nothing removed, by a resume, a restore or `--finish`.
#[test]
fn a_journal_older_than_the_archive_cuts_nothing() {
    let t = tree();
    crashed(&t, "pack-after-journal", 0);
    let old = fs::read(&t.journal).unwrap();
    // The second batch is committed and its files are removed.
    let out = pack(
        &t,
        &[],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "3"),
            ("HATCHZIP_CRASH_AT", "pack-after-folder-flush"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!out.status.success());
    let new = fs::read(&t.journal).unwrap();
    assert_ne!(old, new);
    fs::write(&t.journal, &old).unwrap();
    let before = (fs::read(&t.work).unwrap(), manifest(&t.src));
    for out in [pack(&t, &[], &[]), restore(&t, &[]), finish(&t)] {
        assert!(!out.status.success(), "{out:?}");
        let err = text(&out.stderr);
        assert!(err.contains("older than the archive"), "{err}");
        assert!(err.contains("nothing was cut"), "{err}");
        assert!(
            fs::read(&t.work).unwrap() == before.0,
            "the archive changed"
        );
        assert_eq!(manifest(&t.src), before.1, "the folder changed");
    }
    assert!(fs::read(&t.journal).unwrap() == old, "the journal changed");
    // With the journal that belongs to it, the pack goes on and loses
    // nothing.
    fs::write(&t.journal, &new).unwrap();
    assert_nothing_lost(&t, "after the journal was put back");
    assert_ok(&pack(&t, &[], &[]));
    assert_packed(&t, "after the journal was put back");
}

/// A save of the journal can fail after the new journal is in place. The
/// run cannot know which one is on disk, so it cuts nothing, and the next
/// run goes by the journal it finds: at every save a pack makes, no file
/// is lost and the same command completes it. The count includes the
/// appends of each commit as well as the saves of the whole journal.
#[test]
fn a_journal_save_that_fails_once_written_loses_nothing() {
    let mut failed = 0;
    for nth in 0..40 {
        let t = tree();
        let out = pack(
            &t,
            &[],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "3"),
                ("HATCHZIP_PACK_FAIL_SAVE", &nth.to_string()),
            ],
        );
        if out.status.success() {
            // Fewer saves than that: every one of them was failed above.
            assert_packed(&t, "no save failed");
            break;
        }
        failed += 1;
        let when = format!("save {nth} failed");
        assert!(
            text(&out.stderr).contains("asked for this save to fail"),
            "{when}: {out:?}"
        );
        assert_nothing_lost(&t, &when);
        assert_ok(&pack(&t, &[], &[]));
        assert_packed(&t, &when);
    }
    assert!(failed >= 4, "only {failed} saves were failed");
}

/// Outside `--yes`, the folder's name has to be typed: an answer that does
/// not name it changes nothing.
#[test]
fn the_folders_name_confirms_a_pack_and_nothing_else_does() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let answering = |t: &Tree, answer: &str| -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
            .args(["pack", s(&t.src), "-o", s(&t.archive), "--remove-sources"])
            .args(["--keep-free", "0"])
            .env("HATCHZIP_STATE_DIR", state_dir())
            .env("HATCHZIP_ASK_ANYWAY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    for answer in ["y\n", "yes\n", "\n", "Site\n", "site.zip\n", " site\n", ""] {
        let t = tree();
        let out = answering(&t, answer);
        assert_refused(&t, &out, "not the folder's name");
        let asked = text(&out.stdout);
        assert!(asked.contains("This is not a backup"), "{asked}");
        assert!(asked.contains("permanently removed"), "{asked}");
        assert!(asked.contains("the only copy"), "{asked}");
    }
    for answer in ["site\n", "site\r\n", "site"] {
        let t = tree();
        assert_ok(&answering(&t, answer));
        assert_packed(&t, "confirmed by name");
    }
}

/// A journal that claims what the archive does not hold removes nothing.
#[test]
fn a_journal_that_does_not_match_the_archive_removes_nothing() {
    type Edit = fn(&mut serde_json::Value);
    let edits: [(&str, Edit); 4] = [
        // An entry the archive does not hold as described.
        ("checksum", |j| j["entries"][0]["crc"] = 12345.into()),
        // Another file's bytes under an entry's path.
        ("name", |j| {
            let other = j["entries"][1]["name"].clone();
            let name = j["entries"][0]["name"].clone();
            j["entries"][0]["name"] = other;
            j["entries"][1]["name"] = name;
        }),
        ("no entry starts there", |j| {
            let at = j["entries"][0]["offset"].as_u64().unwrap();
            j["entries"][0]["offset"] = (at + 1).into();
            let size = j["entries"][0]["compressed"].as_u64().unwrap();
            j["entries"][0]["compressed"] = (size - 1).into();
        }),
        ("does not describe an archive", |j| {
            j["entries"][0]["name"] = "../bystander.txt".into();
        }),
    ];
    for (says, edit) in edits {
        let t = tree();
        // One batch committed, none of its sources removed yet.
        crashed(&t, "pack-after-journal", 0);
        let folder = manifest(&t.src);
        let mut journal = legacy_snapshot(&t);
        edit(&mut journal);
        fs::write(&t.journal, serde_json::to_vec(&journal).unwrap()).unwrap();
        let out = pack(&t, &[], &[]);
        assert!(!out.status.success(), "{says}");
        assert!(text(&out.stderr).contains(says), "{says}: {out:?}");
        assert_eq!(manifest(&t.src), folder, "{says}: something was removed");
        assert_eq!(
            fs::read(t.tmp.path().join("bystander.txt")).unwrap(),
            BYSTANDER
        );
    }
}

/// An archive shorter than the journal committed is not the one this pack
/// wrote.
#[test]
fn an_archive_cut_short_removes_nothing() {
    let t = tree();
    crashed(&t, "pack-after-journal", 0);
    let folder = manifest(&t.src);
    let len = fs::metadata(&t.work).unwrap().len();
    fs::File::options()
        .write(true)
        .open(&t.work)
        .unwrap()
        .set_len(len / 2)
        .unwrap();
    let out = pack(&t, &[], &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("shorter than"), "{out:?}");
    assert_eq!(manifest(&t.src), folder);
}

/// While a pack is interrupted, nothing else takes its archive: not a pack
/// that keeps the folder, not a pack of another folder, not an extraction
/// of the unfinished file.
#[test]
fn an_interrupted_pack_is_not_mistaken_for_anything_else() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let folder = manifest(&t.src);
    let state = (fs::read(&t.journal).unwrap(), fs::read(&t.work).unwrap());

    let keep = hatchzip(
        &["pack", s(&t.src), "-o", s(&t.archive), "--keep-source"],
        &[],
    );
    assert!(!keep.status.success());
    assert!(text(&keep.stderr).contains("--restore"), "{keep:?}");

    // The same folder into another archive, as a resume without `-o` or
    // with another one would be.
    let second = t.tmp.path().join("bystander.zip");
    let split = hatchzip(
        &[
            "pack",
            s(&t.src),
            "-o",
            s(&second),
            "--remove-sources",
            "--yes",
        ],
        &[],
    );
    assert!(!split.status.success());
    assert!(
        text(&split.stderr).contains("already being packed into"),
        "{split:?}"
    );
    assert!(!second.exists());

    let other = t.tmp.path().join("bystander-folder");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("x.txt"), b"x").unwrap();
    let elsewhere = hatchzip(
        &[
            "pack",
            s(&other),
            "-o",
            s(&t.archive),
            "--remove-sources",
            "--yes",
        ],
        &[],
    );
    assert!(!elsewhere.status.success());
    assert!(
        text(&elsewhere.stderr).contains("already being packed"),
        "{elsewhere:?}"
    );
    assert!(other.join("x.txt").is_file());
    fs::remove_dir_all(&other).unwrap();

    for command in ["extract", "list", "test", "check"] {
        let out = hatchzip(&[command, s(&t.work), "--yes"], &[]);
        let out = if out.status.code() == Some(2) {
            hatchzip(&[command, s(&t.work)], &[])
        } else {
            out
        };
        assert!(!out.status.success(), "{command}");
        assert!(text(&out.stderr).contains("has not finished"), "{out:?}");
    }

    assert_eq!(manifest(&t.src), folder);
    assert_eq!(fs::read(&t.journal).unwrap(), state.0);
    assert_eq!(fs::read(&t.work).unwrap(), state.1);
    assert_ok(&pack(&t, &[], &[]));
    assert_packed(&t, "after the refusals");
}

#[test]
fn a_file_with_another_hard_link_is_refused_or_kept() {
    let t = tree();
    let twin = t.tmp.path().join("twin.html");
    fs::hard_link(t.src.join("index.html"), &twin).unwrap();
    let out = pack(&t, &[], &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("hard links"), "{out:?}");
    assert!(text(&out.stderr).contains("index.html"), "{out:?}");
    assert_eq!(manifest(&t.src), t.before);
    assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());

    // Packed and kept: both names still hold the file, also when the run
    // is killed between the commit and the removals and resumed.
    let killed = pack(
        &t,
        &["--keep-hard-links"],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "100"),
            ("HATCHZIP_CRASH_AT", "pack-after-journal"),
        ],
    );
    assert!(!killed.status.success());
    let out = pack(&t, &["--keep-hard-links"], &[]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("another hard link"), "{out:?}");
    let Held::File(bytes) = &t.held["index.html"] else {
        panic!()
    };
    assert_eq!(fs::read(t.src.join("index.html")).unwrap(), *bytes);
    assert_eq!(fs::read(&twin).unwrap(), *bytes);
    assert_eq!(holdings(&t.src).len(), 1);
    let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
    let mut data = Vec::new();
    zip.by_name("index.html")
        .unwrap()
        .read_to_end(&mut data)
        .unwrap();
    assert!(data == *bytes);
}

/// A file that stays in the folder gives nothing back, so the archive needs
/// its own room for it.
#[test]
fn the_space_check_counts_files_kept_for_their_hard_links() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("site");
    fs::create_dir(&src).unwrap();
    for i in 0..6u64 {
        fs::write(src.join(format!("{i}.jpg")), noise(500_000, i + 1)).unwrap();
    }
    let archive = tmp.path().join("site.zip");
    // Room for any one file four times over, and not for all six.
    let run = |extra: &[&str]| {
        let mut args = vec!["pack", s(&src), "-o", s(&archive), "--remove-sources"];
        args.extend(["--yes", "--store", "--keep-free", "0", "--keep-hard-links"]);
        args.extend(extra);
        hatchzip(&args, &[("HATCHZIP_FREE", "2000000")])
    };
    assert_ok(&run(&["--check"]));

    // One kept file fits next to the largest of the others.
    let link = |i: u64| {
        let name = format!("{i}.jpg");
        fs::hard_link(src.join(&name), tmp.path().join(&name)).unwrap();
    };
    link(0);
    assert_ok(&run(&["--check"]));

    (1..6).for_each(link);
    let before = manifest(&src);
    for extra in [&["--check"][..], &[]] {
        let out = run(extra);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert_eq!(manifest(&src), before);
        assert!(!archive.exists());
    }
}

/// A restore leaves a file with another hard link as it is: still the same
/// file under both names, with no second copy next to it.
#[test]
fn restore_leaves_a_kept_hard_link_as_it_is() {
    let t = tree();
    let twin = t.tmp.path().join("twin.html");
    fs::hard_link(t.src.join("index.html"), &twin).unwrap();
    let before = manifest(&t.src);
    let killed = pack(
        &t,
        &["--keep-hard-links"],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "100"),
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ("HATCHZIP_CRASH_AFTER", "5"),
        ],
    );
    assert!(!killed.status.success());
    let out = restore(&t, &[]);
    assert_ok(&out);
    assert!(!text(&out.stdout).contains("had changed"), "{out:?}");
    assert_eq!(manifest(&t.src), before);
    // One file under two names: what is written through one is read
    // through the other.
    fs::write(&twin, b"still one file").unwrap();
    assert_eq!(
        fs::read(t.src.join("index.html")).unwrap(),
        b"still one file"
    );
    assert!(!t.archive.exists() && !t.work.exists() && !t.journal.exists());
}

/// A network or FUSE mount is refused, and so is exFAT, which cannot tell a
/// changed file from an unchanged one; the knob stands in for each.
#[test]
fn file_systems_whose_flush_cannot_be_relied_on_are_refused() {
    for (kind, says) in [
        ("network", "network file system"),
        ("fuse", "FUSE"),
        ("exfat", "exFAT"),
    ] {
        let t = tree();
        let out = pack(&t, &[], &[("HATCHZIP_PACK_FS", kind)]);
        assert_refused(&t, &out, says);
    }
}

/// The archive may only go on the folder's own drive. `/dev/shm` is a drive
/// of its own on Linux.
#[cfg(target_os = "linux")]
#[test]
fn an_archive_on_another_drive_is_refused() {
    use std::os::unix::fs::MetadataExt;
    let t = tree();
    let shm = Path::new("/dev/shm");
    let other = |p: &Path| fs::metadata(p).map(|m| m.dev()).ok();
    if other(shm).is_none() || other(shm) == other(t.tmp.path()) {
        // CI's runner has it as a drive of its own.
        skipped(
            "an_archive_on_another_drive_is_refused",
            "/dev/shm is missing or on the drive the tests run on",
            on_ci(),
        );
        return;
    }
    let archive = shm.join(format!("hatchzip-test-{}.zip", std::process::id()));
    let out = hatchzip(
        &[
            "pack",
            s(&t.src),
            "-o",
            s(&archive),
            "--remove-sources",
            "--yes",
        ],
        &[],
    );
    assert_refused(&t, &out, "another drive");
    assert!(!archive.exists());
}

/// A folder holding one file large enough to be streamed back by a
/// restore with `HATCHZIP_STREAM_STEP`, packed and removed by a pack that
/// was killed right after.
fn packed_lone_file(tmp: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
    let src = tmp.join("site");
    fs::create_dir_all(&src).unwrap();
    // More than the run reads at a time, or no point falls inside it.
    let bytes = common::noise(3_000_000, 11);
    fs::write(src.join("big.bin"), &bytes).unwrap();
    let archive = tmp.join("site.zip");
    let killed = hatchzip(
        &[
            "pack",
            s(&src),
            "-o",
            s(&archive),
            "--remove-sources",
            "--yes",
            "--keep-free",
            "0",
            "--store",
        ],
        &[
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!killed.status.success(), "the pack should have crashed");
    assert!(!src.join("big.bin").exists());
    (src, archive, bytes)
}

const STREAMED: &[(&str, &str)] = &[
    ("HATCHZIP_STREAM_STEP", "65536"),
    ("HATCHZIP_BATCH_ENTRIES", "1"),
];

/// A streamed entry's file gets its real name before the run commits it.
/// A restore killed in between and run again takes that file back to go
/// on, but in the person's folder something else may be there by then:
/// a longer file, a shorter one, a folder. None of them is the restore's,
/// so each is left exactly as it is and the run says why. The file as the
/// restore left it is taken back and the restore completes.
#[test]
fn a_streamed_file_replaced_before_its_commit_is_left_alone() {
    type Put = fn(&Path, &[u8]);
    let cases: [(&str, Put); 4] = [
        ("longer", |p, b| {
            fs::write(p, [b, b"more of the person's own".as_slice()].concat()).unwrap()
        }),
        ("shorter", |p, b| fs::write(p, &b[..2_000_000]).unwrap()),
        ("folder", |p, _| {
            fs::create_dir(p).unwrap();
            fs::write(p.join("inside.txt"), b"the person's").unwrap();
        }),
        ("as the restore left it", |_, _| {}),
    ];
    for (case, put) in cases {
        let tmp = TempDir::new().unwrap();
        let (src, archive, bytes) = packed_lone_file(tmp.path());
        let restore = |extra: &[(&str, &str)]| {
            let mut env = STREAMED.to_vec();
            env.extend_from_slice(extra);
            hatchzip(
                &["pack", "--restore", s(&archive), "--keep-free", "0"],
                &env,
            )
        };
        let killed = restore(&[
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ]);
        assert!(!killed.status.success(), "{case}: should have crashed");
        let (dest, part) = (src.join("big.bin"), src.join("big.bin.hatchzip-part"));
        assert!(
            fs::read(&dest).unwrap() == bytes,
            "{case}: not under its name"
        );
        assert!(!part.exists(), "{case}");
        // The run journaled a point inside the file: it was streamed.
        let journal = tmp.path().join("site.zip.hatchzip");
        let j: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert!(
            j["resume"]["written"].as_u64().is_some_and(|w| w > 0),
            "{case}: {j}"
        );

        if case != "as the restore left it" {
            fs::remove_file(&dest).unwrap();
            put(&dest, &bytes);
            let theirs = manifest(&src);
            let out = restore(&[]);
            assert!(!out.status.success(), "{case}: {out:?}");
            let err = text(&out.stderr);
            assert!(!err.contains("HATCHZIP_NO_READ_BACK"), "{case}: {err}");
            assert_eq!(manifest(&src), theirs, "{case}: {err}");
            assert!(!part.exists(), "{case}: {err}");
            continue;
        }
        assert_ok(&restore(&[]));
        assert!(fs::read(&dest).unwrap() == bytes, "{case}");
        assert!(!archive.exists() && !journal.exists() && !part.exists());
        assert_forgotten(&archive);
    }
}

/// A file saved under a streamed entry's name while the restore reads the
/// one there, after the read and before the rename that takes it back,
/// is not the one read: it is put back under its name untouched, neither
/// cut nor written to, and the run says so.
#[test]
fn a_file_saved_while_a_restore_compares_it_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let (src, archive, bytes) = packed_lone_file(tmp.path());
    let restore = |extra: &[(&str, &str)]| {
        let mut env = STREAMED.to_vec();
        env.extend_from_slice(extra);
        hatchzip(
            &["pack", "--restore", s(&archive), "--keep-free", "0"],
            &env,
        )
    };
    let killed = restore(&[
        ("HATCHZIP_CRASH_AT", "after-extract"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ]);
    assert!(!killed.status.success(), "should have crashed");
    let (dest, part) = (src.join("big.bin"), src.join("big.bin.hatchzip-part"));
    assert!(fs::read(&dest).unwrap() == bytes && !part.exists());

    // As long as the restore's own file, so only which file it is tells
    // them apart.
    let theirs_bytes = common::noise(bytes.len(), 12);
    assert_ne!(theirs_bytes, bytes);
    let theirs = src.join("big.bin.theirs");
    fs::write(&theirs, &theirs_bytes).unwrap();
    let before = fs::metadata(&theirs).unwrap();
    let out = restore(&[("HATCHZIP_SWAP_BEFORE_TAKE", "big.bin")]);
    assert!(!out.status.success(), "{out:?}");
    let err = text(&out.stderr);
    assert!(
        err.contains("replaced by another file while this restore compared it"),
        "{err}"
    );
    assert!(!theirs.exists(), "the swap did not happen: {err}");
    assert!(!part.exists(), "{err}");
    let after = fs::metadata(&dest).unwrap();
    assert!(after.is_file(), "{err}");
    assert_eq!(after.len(), before.len(), "{err}");
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            (after.ino(), after.dev()),
            (before.ino(), before.dev()),
            "{err}"
        );
    }
    assert!(fs::read(&dest).unwrap() == theirs_bytes, "{err}");
}

/// A pack killed in the middle of a batch whose folder and archive were
/// then moved, and whose record is lost: the journal is not older than the
/// archive, the folder is somewhere else. `--finish` says so instead of
/// calling the journal stale, and finishes once told where the folder is.
#[test]
fn finish_asks_where_a_moved_folder_is() {
    let t = tree();
    crashed(&t, "pack-after-compress", 1);
    lose_record(&t.archive);
    let moved = TempDir::new().unwrap();
    for name in [
        "site",
        "site.zip.hatchzip-pack",
        "site.zip.hatchzip-packing",
    ] {
        fs::rename(t.tmp.path().join(name), moved.path().join(name)).unwrap();
    }
    let (archive, src) = (moved.path().join("site.zip"), moved.path().join("site"));
    let work = moved.path().join("site.zip.hatchzip-packing");
    let before = (fs::read(&work).unwrap(), manifest(&src));

    let out = hatchzip(&["pack", "--finish", s(&archive)], &[]);
    assert!(!out.status.success(), "{out:?}");
    let err = text(&out.stderr);
    assert!(!err.contains("older than the archive"), "{err}");
    assert!(
        err.contains("is not there") && err.contains("--into"),
        "{err}"
    );
    assert!(fs::read(&work).unwrap() == before.0, "the archive changed");
    assert_eq!(manifest(&src), before.1);

    let out = hatchzip(&["pack", "--finish", s(&archive), "--into", s(&src)], &[]);
    assert_ok(&out);
    assert_eq!(manifest(&src), before.1, "--finish changed the folder");
    assert!(!work.exists() && archive.is_file());
    unzip_tests(&archive);
    let mut zip = zip::ZipArchive::new(fs::File::open(&archive).unwrap()).unwrap();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        if entry.is_dir() || entry.is_symlink() {
            continue;
        }
        let name = entry.name().unwrap().into_owned();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        assert!(
            t.held.get(&name) == Some(&Held::File(data)),
            "{name} differs in the archive"
        );
    }
}

/// Once the files are back, any of them may be moved or deleted at once.
/// A restore killed after the extraction completed finishes on the next
/// run whatever happened to them since, and leaves no pack behind.
#[test]
fn a_restore_killed_once_the_files_are_back_completes_whatever_was_done_to_them() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let killed = restore(&t, &[("HATCHZIP_CRASH_AT", "pack-restore-extracted")]);
    assert!(!killed.status.success(), "should have crashed");
    assert_eq!(manifest(&t.src), t.before, "the files are not back");
    fs::remove_file(t.src.join("index.html")).unwrap();
    fs::remove_file(t.src.join("media/noise.bin")).unwrap();
    let out = restore(&t, &[]);
    assert_ok(&out);
    assert!(!t.src.join("index.html").exists());
    assert!(!t.journal.exists() && !t.work.exists() && !t.archive.exists());
    assert_forgotten(&t.archive);
    // Nothing is left that a pack of the folder would stop at.
    assert_ok(&pack(&t, &[], &[]));
    assert!(!t.src.exists() && t.archive.is_file());
}

/// A folder where a file of the archive goes back cannot be moved aside or
/// written over. The restore says so at once and leaves the folder as it
/// is, and goes on once the folder is out of the way.
#[test]
fn a_folder_where_a_file_goes_back_is_refused_at_once() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let journal = journal_of(&t.journal).0;
    let gone = journal["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_owned())
        .find(|n| !n.contains('/') && !t.src.join(n).exists())
        .expect("a file at the top that was removed");
    let folder = t.src.join(&gone);
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("inside.txt"), b"the person's").unwrap();
    let theirs = manifest(&folder);
    // Before the extraction begins, opening the archive refuses it.
    let out = restore(&t, &[]);
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("is a folder"), "{out:?}");
    assert_eq!(manifest(&folder), theirs, "the folder changed");

    // Once it has begun, it is found when the run goes on.
    fs::remove_dir_all(&folder).unwrap();
    let killed = restore(&t, &[("HATCHZIP_CRASH_AT", "pack-restore-begun")]);
    assert!(!killed.status.success(), "should have crashed");
    assert!(!folder.exists());
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("inside.txt"), b"the person's").unwrap();
    let theirs = manifest(&folder);
    let out = restore(&t, &[]);
    assert!(!out.status.success(), "{out:?}");
    let err = text(&out.stderr);
    assert!(err.contains("is a folder"), "{err}");
    assert!(err.contains("Move or rename that folder"), "{err}");
    assert_eq!(manifest(&folder), theirs, "the folder changed");

    fs::remove_dir_all(&folder).unwrap();
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "with the folder moved out of the way");
}

/// The extraction a restore runs keeps whatever it finds in the person's
/// folder, which `hatchzip extract` does not know to do. So `extract` does
/// not go on with it, and says which command does.
#[test]
fn extract_leaves_a_restore_to_pack() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let killed = restore(
        &t,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!killed.status.success(), "should have crashed");
    let before = manifest(&t.src);
    // By the names the journal holds, which are canonical.
    let (archive, src) = (
        fs::canonicalize(&t.archive).unwrap(),
        fs::canonicalize(&t.src).unwrap(),
    );
    let out = extract(&archive, &src, &[]);
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("pack --restore"), "{out:?}");
    assert_eq!(manifest(&t.src), before);
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "after extract was refused");
}

#[test]
fn restore_leaves_a_pack_restore_to_pack() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let killed = restore(
        &t,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!killed.status.success(), "should have crashed");
    let before = manifest(&t.src);
    let archive_before = fs::read(&t.archive).unwrap();
    let mut extraction = t.archive.as_os_str().to_os_string();
    extraction.push(".hatchzip");
    let journal = fs::read(&extraction).unwrap();
    let archive = fs::canonicalize(&t.archive).unwrap();
    let out = hatchzip(&["restore", s(&archive)], &[]);
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("pack --restore"), "{out:?}");
    assert_eq!(manifest(&t.src), before);
    assert_eq!(fs::read(&t.archive).unwrap(), archive_before);
    assert_eq!(fs::read(&extraction).unwrap(), journal);
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "after restore was refused");
}

/// A restore never goes past damage: a damaged file saved under another
/// name would leave the folder without it. Asking for that on a restore
/// that stopped changes nothing, and the restore still completes.
#[test]
fn skip_damaged_is_refused_on_a_restore() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let killed = restore(
        &t,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!killed.status.success(), "should have crashed");
    let before = manifest(&t.src);
    let mut name = t.archive.clone().into_os_string();
    name.push(".hatchzip");
    let extraction = PathBuf::from(name);
    let journal = fs::read(&extraction).unwrap();
    let (archive, src) = (
        fs::canonicalize(&t.archive).unwrap(),
        fs::canonicalize(&t.src).unwrap(),
    );
    let out = hatchzip(
        &[
            "extract",
            s(&archive),
            "-o",
            s(&src),
            "--keep-free",
            "0",
            "--skip-damaged",
            "--yes",
        ],
        &[],
    );
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("pack --restore"), "{out:?}");
    assert_eq!(manifest(&t.src), before);
    assert_eq!(fs::read(&extraction).unwrap(), journal);
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "after --skip-damaged was refused");
}

#[cfg(unix)]
mod unix {
    use super::*;

    /// A journal with no record proves nothing, so a restore into a folder
    /// the person names only adds to it, whatever the journal says. Here
    /// the journal says the folder and a folder already in it are open to
    /// everyone and from 1970, and a private file already there holds the
    /// bytes of an entry: none of the three is changed, deleted or made
    /// again.
    #[test]
    fn a_restore_with_no_record_changes_nothing_already_in_the_folder() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let t = tree();
        crashed(&t, "pack-after-journal", 1);
        lose_record(&t.archive);
        let mut journal = legacy_snapshot(&t);
        let (name, bytes) = journal["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_owned())
            .find_map(|n| match t.held.get(&n) {
                Some(Held::File(b)) if !b.is_empty() => Some((n, b.clone())),
                _ => None,
            })
            .expect("a packed file");
        journal["own"] = serde_json::json!({"mode": 0o40777, "mtime": 0});
        let folders = journal["folders"].as_array_mut().unwrap();
        for f in folders.iter_mut() {
            f["mode"] = 0o40777.into();
            f["mtime"] = 0.into();
        }
        folders.push(serde_json::json!({"name": ".ssh", "mode": 0o40777, "mtime": 0}));
        fs::write(&t.journal, serde_json::to_vec(&journal).unwrap()).unwrap();

        let victim = t.tmp.path().join("victim");
        let ssh = victim.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(ssh.join("id"), b"private").unwrap();
        let same = victim.join(&name);
        fs::create_dir_all(same.parent().unwrap()).unwrap();
        fs::write(&same, &bytes).unwrap();
        fs::set_permissions(&same, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o750)).unwrap();
        let meta = |p: &Path| {
            let m = fs::symlink_metadata(p).unwrap();
            (m.mode(), m.ino(), m.mtime())
        };
        let (victim_mode, ssh_was, same_was) = (meta(&victim).0, meta(&ssh), meta(&same));

        let out = hatchzip(
            &[
                "pack",
                "--restore",
                s(&t.archive),
                "--into",
                s(&victim),
                "--keep-free",
                "0",
            ],
            &[],
        );
        assert_ok(&out);
        assert_eq!(meta(&victim).0, victim_mode, "the folder's mode changed");
        assert_eq!(meta(&ssh), ssh_was, "a folder already there changed");
        assert_eq!(meta(&same), same_was, "a file already there was made again");
        assert!(fs::read(&same).unwrap() == bytes);
        assert_eq!(fs::read(ssh.join("id")).unwrap(), b"private");
        assert!(!t.journal.exists() && !t.work.exists() && !t.archive.exists());
    }

    /// A link is packed as a link and only the link is removed, never what
    /// it points to, in the folder or outside it.
    #[test]
    fn what_a_link_points_to_is_never_removed() {
        let t = tree();
        let outside = t.tmp.path().join("bystander-folder");
        fs::create_dir_all(outside.join("inner")).unwrap();
        fs::write(outside.join("inner/kept.txt"), b"outside the folder").unwrap();
        std::os::unix::fs::symlink(&outside, t.src.join("out-folder")).unwrap();
        std::os::unix::fs::symlink(outside.join("inner/kept.txt"), t.src.join("deep/out-file"))
            .unwrap();
        let before = manifest(&t.src);
        let out = pack(&t, &[], &[]);
        assert_ok(&out);
        assert!(text(&out.stderr).contains("outside the folder"), "{out:?}");
        assert!(!t.src.exists());
        assert_eq!(
            fs::read(outside.join("inner/kept.txt")).unwrap(),
            b"outside the folder"
        );
        assert_ok(&extract(&t.archive, &t.src, &[]));
        assert_eq!(manifest(&t.src), before);
        fs::remove_dir_all(&outside).unwrap();
    }

    /// A folder swapped for a link to a copy of itself between two runs:
    /// nothing is removed through the link.
    #[test]
    fn nothing_is_removed_through_a_folder_that_became_a_link() {
        let t = tree();
        crashed(&t, "pack-after-journal", 0);
        // Committed and still in the folder.
        let name = "emoji 🎉/Ünïcödé ñame.md";
        assert!(t.src.join(name).is_file());
        let moved = t.tmp.path().join("bystander-folder");
        fs::rename(t.src.join("emoji 🎉"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, t.src.join("emoji 🎉")).unwrap();
        let out = pack(&t, &[], &[]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("was a folder"), "{out:?}");
        assert!(moved.join("Ünïcödé ñame.md").is_file());
        // The restore does not go through it either.
        let _ = restore(&t, &[]);
        assert!(moved.join("Ünïcödé ñame.md").is_file());
    }

    fn set_xattr(path: &Path) -> bool {
        let mac = std::process::Command::new("xattr")
            .args(["-w", "user.hatchzip.test", "kept"])
            .arg(path)
            .status();
        if mac.is_ok_and(|s| s.success()) {
            return true;
        }
        let linux = std::process::Command::new("setfattr")
            .args(["-n", "user.hatchzip.test", "-v", "kept"])
            .arg(path)
            .status();
        if linux.is_ok_and(|s| s.success()) {
            return true;
        }
        // Neither tool is installed everywhere; Python's call is Linux only.
        std::process::Command::new("python3")
            .args([
                "-c",
                "import os, sys; os.setxattr(sys.argv[1], 'user.hatchzip.test', b'kept')",
            ])
            .arg(path)
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Extended attributes are not in a ZIP, so a file that has one is
    /// refused, unless losing them is asked for.
    #[test]
    fn extended_attributes_are_refused_unless_dropped() {
        let t = tree();
        if !set_xattr(&t.src.join("index.html")) || !set_xattr(&t.src.join("media")) {
            // CI's runners have a tool for it, so there a skip would hide
            // the refusal going untested.
            assert!(
                std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_none(),
                "no tool set an extended attribute"
            );
            return;
        }
        let out = pack(&t, &[], &[]);
        assert!(!out.status.success());
        let err = text(&out.stderr);
        assert!(err.contains("extended attributes"), "{err}");
        assert!(err.contains("user.hatchzip.test"), "{err}");
        assert!(
            err.contains("index.html") && err.contains("media:"),
            "{err}"
        );
        assert_eq!(manifest(&t.src), t.before);
        assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());

        // Losing them is said before anything goes, by kind and by count,
        // in the check and in the run.
        for extra in [&["--drop-metadata", "--check"][..], &["--drop-metadata"]] {
            let out = pack(&t, extra, &[]);
            assert_ok(&out);
            let err = text(&out.stderr);
            assert!(err.contains("gone for good"), "{err}");
            assert!(err.contains("2 items: other extended attributes"), "{err}");
        }
        assert!(!t.src.exists());
        assert_ok(&extract(&t.archive, &t.src, &[]));
        assert_eq!(manifest(&t.src), t.before);
    }

    /// The folder that is packed is removed too, and no entry of the
    /// archive stands for it, so what it carries itself is looked at like
    /// what is inside it.
    #[test]
    fn what_the_folder_itself_carries_is_refused_unless_dropped() {
        let t = tree();
        if !set_xattr(&t.src) {
            skipped(
                "what_the_folder_itself_carries_is_refused_unless_dropped",
                "no tool set an extended attribute",
                on_ci(),
            );
            return;
        }
        let out = pack(&t, &[], &[]);
        assert_refused(&t, &out, "the folder itself");
        assert!(text(&out.stderr).contains("user.hatchzip.test"), "{out:?}");
        let out = pack(&t, &["--drop-metadata"], &[]);
        assert_ok(&out);
        assert!(
            text(&out.stderr).contains("1 item: other extended attributes"),
            "{out:?}"
        );
        assert_packed(&t, "the folder's own attribute dropped");
    }

    /// The files go back into the folder they were in. A link put where
    /// that folder was is not it: nothing is written through it, and no
    /// folder behind it has its permissions or time set.
    #[test]
    fn a_restore_does_not_go_through_a_link_at_the_folders_path() {
        use std::os::unix::fs::PermissionsExt;
        for point in ["pack-after-journal", "pack-after-rename"] {
            let t = tree();
            crashed(&t, point, 0);
            let moved = t.tmp.path().join("bystander-folder");
            fs::rename(&t.src, &moved).unwrap();
            let elsewhere = t.tmp.path().join("elsewhere");
            fs::create_dir_all(elsewhere.join("media")).unwrap();
            fs::set_permissions(elsewhere.join("media"), fs::Permissions::from_mode(0o700))
                .unwrap();
            std::os::unix::fs::symlink(&elsewhere, &t.src).unwrap();
            let before = (manifest(&elsewhere), fs::read(&t.journal).unwrap());

            let out = restore(&t, &[]);
            assert!(!out.status.success(), "{point}: {out:?}");
            let err = text(&out.stderr);
            assert!(err.contains("not the folder that was packed"), "{err}");
            assert_eq!(manifest(&elsewhere), before.0, "{point}: written through");
            assert!(fs::read(&t.journal).unwrap() == before.1, "{point}");

            // With the folder back in its place, the restore completes.
            fs::remove_file(&t.src).unwrap();
            fs::rename(&moved, &t.src).unwrap();
            fs::remove_dir_all(&elsewhere).unwrap();
            assert_ok(&restore(&t, &[]));
            assert_restored(&t, point);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn access_control_lists_and_flags_are_refused() {
        let t = tree();
        let acl = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone deny delete"])
            .arg(t.src.join("index.html"))
            .status();
        assert!(acl.is_ok_and(|s| s.success()));
        let out = pack(&t, &[], &[]);
        assert!(text(&out.stderr).contains("access control list"), "{out:?}");
        let cleared = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(t.src.join("index.html"))
            .status();
        assert!(cleared.is_ok_and(|s| s.success()));
        assert_refused(&t, &out, "index.html");

        let hidden = std::process::Command::new("/usr/bin/chflags")
            .arg("hidden")
            .arg(t.src.join("empty.txt"))
            .status();
        assert!(hidden.is_ok_and(|s| s.success()));
        let out = pack(&t, &[], &[]);
        assert_refused(&t, &out, "file flags");
    }

    /// A file that takes far less room than it holds extracts back in
    /// full, so the way back may not fit.
    #[test]
    fn sparse_files_are_refused_unless_allowed() {
        let t = tree();
        let hole = t.src.join("media/disk.img");
        fs::File::create(&hole).unwrap().set_len(8 << 20).unwrap();
        // Only where the file system made a hole of it.
        use std::os::unix::fs::MetadataExt;
        if fs::metadata(&hole).unwrap().blocks() * 512 > 1 << 20 {
            assert!(
                std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_none(),
                "ext4 and APFS make a hole of a file that is only given a length"
            );
            return;
        }
        let out = pack(&t, &[], &[]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("--allow-sparse"), "{out:?}");
        assert!(hole.is_file());
        assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());
        let before = manifest(&t.src);

        assert_ok(&pack(&t, &["--allow-sparse"], &[]));
        assert_ok(&extract(&t.archive, &t.src, &[]));
        assert_eq!(manifest(&t.src), before);
    }

    /// FAT holds no file over 4 GiB, so an archive that could pass that is
    /// refused there. The knob stands in for the file system, and a file
    /// that is all hole for the 5 GiB.
    #[test]
    fn an_archive_too_large_for_the_file_system_is_refused() {
        let t = tree();
        let big = t.src.join("media/big.img");
        fs::File::create(&big).unwrap().set_len(5 << 30).unwrap();
        let out = pack(&t, &["--allow-sparse"], &[("HATCHZIP_PACK_FS", "fat")]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("holds no file over"), "{out:?}");
        assert!(big.is_file());
        assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());
    }

    /// Names that differ only in case come back as one file where names are
    /// folded, and extraction refuses them unless the folder is known to
    /// keep them apart, so a pack that could not be undone here is refused.
    #[test]
    fn names_that_differ_only_in_case_are_refused_where_they_would_not_come_back() {
        let t = tree();
        fs::write(t.src.join("deep/Readme.txt"), b"one").unwrap();
        fs::write(t.src.join("deep/README.TXT"), b"two").unwrap();
        // One file on a file system that ignores case: nothing to test.
        if fs::read(t.src.join("deep/Readme.txt")).unwrap() != b"one" {
            return;
        }
        let out = pack(&t, &[], &[("HATCHZIP_IGNORE_CASE", "1")]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("only in case"), "{out:?}");
        assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());
        assert_eq!(fs::read(t.src.join("deep/README.TXT")).unwrap(), b"two");
    }

    /// A folder iCloud Drive or a File Provider keeps in sync is refused,
    /// since removing a file there removes it everywhere.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_cloud_synced_folder_is_refused() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let cloud = home.join("Library/CloudStorage/Drive");
        fs::create_dir_all(&cloud).unwrap();
        let src = sample(&cloud);
        let before = manifest(&src);
        let archive = cloud.join("site.zip");
        let out = hatchzip(
            &[
                "pack",
                s(&src),
                "-o",
                s(&archive),
                "--remove-sources",
                "--yes",
            ],
            &[("HOME", s(&home))],
        );
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("cloud service"), "{out:?}");
        assert_eq!(manifest(&src), before);
        assert!(!archive.exists());

        // A folder elsewhere in the home folder that iCloud Drive's own
        // folder links to, as Desktop and Documents kept in iCloud are
        // expected to be. This only shows what a link there leads to; no
        // Mac with that setting on was at hand.
        let documents = home.join("Documents");
        let drive = home.join("Library/Mobile Documents/com~apple~CloudDocs");
        fs::create_dir_all(&documents).unwrap();
        fs::create_dir_all(&drive).unwrap();
        std::os::unix::fs::symlink(&documents, drive.join("Documents")).unwrap();
        let src = sample(&documents);
        let before = manifest(&src);
        let archive = documents.join("site.zip");
        let run = |home: &Path| {
            hatchzip(
                &[
                    "pack",
                    s(&src),
                    "-o",
                    s(&archive),
                    "--remove-sources",
                    "--yes",
                    "--check",
                ],
                &[("HOME", s(home))],
            )
        };
        let out = run(&home);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("cloud service"), "{out:?}");
        assert!(text(&out.stderr).contains("iCloud Drive"), "{out:?}");
        assert_eq!(manifest(&src), before);
        // The same folder under a home whose iCloud Drive has no such link
        // is an ordinary one.
        let other = tmp.path().join("other-home");
        fs::create_dir_all(&other).unwrap();
        assert_ok(&run(&other));
    }

    /// A real file past 4 GiB, all hole: about 4.3 GB is written when it
    /// is extracted back, so run it by hand with `--ignored`.
    #[test]
    #[ignore]
    fn a_file_over_4_gib_is_packed_removed_and_comes_back() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("big");
        fs::create_dir_all(&src).unwrap();
        fs::File::create(src.join("zeros.bin"))
            .unwrap()
            .set_len((4u64 << 30) + 12_345)
            .unwrap();
        fs::write(src.join("small.txt"), b"next to it").unwrap();
        let before = manifest(&src);
        let archive = tmp.path().join("big.zip");
        let out = hatchzip(
            &[
                "pack",
                s(&src),
                "-o",
                s(&archive),
                "--remove-sources",
                "--yes",
                "--allow-sparse",
                "--level",
                "1",
                "--keep-free",
                "0",
            ],
            &[],
        );
        assert_ok(&out);
        assert!(!src.exists());
        assert_ok(&extract(&archive, &src, &[]));
        assert_eq!(manifest(&src), before);
    }
}

#[cfg(windows)]
mod windows {
    use super::*;

    fn refused_for(change: impl Fn(&Tree), says: &str) {
        let t = tree();
        change(&t);
        let out = pack(&t, &[], &[]);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "should be refused: {says}");
        assert!(err.contains(says), "expected '{says}' in:\n{err}");
        assert!(err.contains("index.html"), "{err}");
        assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());
        assert_eq!(holdings(&t.src).len(), t.held.len());
    }

    /// The mark of a downloaded file is an alternate data stream, which a
    /// ZIP does not hold.
    #[test]
    fn alternate_data_streams_are_refused() {
        refused_for(
            |t| {
                let stream = format!("{}:Zone.Identifier", s(&t.src.join("index.html")));
                fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
            },
            "alternate data stream",
        );
    }

    #[test]
    fn hidden_and_read_only_files_are_refused() {
        for (flag, says) in [("+h", "hidden"), ("+r", "read-only")] {
            refused_for(
                |t| {
                    let set = std::process::Command::new("attrib")
                        .arg(flag)
                        .arg(t.src.join("index.html"))
                        .status();
                    assert!(set.is_ok_and(|s| s.success()));
                },
                says,
            );
        }
    }

    #[test]
    fn permissions_of_a_files_own_are_refused() {
        refused_for(
            |t| {
                let set = std::process::Command::new("icacls")
                    .arg(t.src.join("index.html"))
                    .args(["/grant", "Everyone:R"])
                    .output();
                assert!(set.is_ok_and(|o| o.status.success()));
            },
            "permissions of its own",
        );
    }

    /// Extraction writes a link back as a text file here, so a link would
    /// not survive the round trip.
    #[test]
    fn symbolic_links_are_refused() {
        let t = tree();
        let link = t.src.join("link.html");
        // Needs Developer Mode or an elevated prompt, which CI's runner is.
        if let Err(e) = std::os::windows::fs::symlink_file(t.src.join("index.html"), &link) {
            skipped(
                "symbolic_links_are_refused",
                &format!("no link could be made ({e})"),
                on_ci(),
            );
            return;
        }
        let out = pack(&t, &[], &[]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("symbolic link"), "{out:?}");
        assert!(fs::symlink_metadata(&link).is_ok());
        assert!(!t.work.exists() && !t.journal.exists() && !t.archive.exists());
    }

    /// The folder that is packed is removed too, so what it carries itself
    /// is looked at like what is inside it.
    #[test]
    fn what_the_folder_itself_carries_is_refused_unless_dropped() {
        let t = tree();
        let set = std::process::Command::new("attrib")
            .arg("+h")
            .arg(&t.src)
            .status();
        assert!(set.is_ok_and(|s| s.success()));
        let out = pack(&t, &[], &[]);
        assert_refused(&t, &out, "the folder itself");
        assert!(text(&out.stderr).contains("hidden"), "{out:?}");
        let out = pack(&t, &["--drop-metadata"], &[]);
        assert_ok(&out);
        let err = text(&out.stderr);
        assert!(err.contains("gone for good"), "{err}");
        assert!(err.contains("1 item: the read-only, hidden"), "{err}");
        assert_packed(&t, "the folder's own attribute dropped");
    }

    /// Opens `path` in another process and keeps it open, sharing it with
    /// other programs as `share` says (`None`, `Read`), until the process
    /// is killed.
    fn hold_open(path: &Path, share: &str) -> std::process::Child {
        use std::io::BufRead;
        let script = format!(
            "$f = [System.IO.File]::Open('{}', 'Open', 'Read', '{share}'); \
             [Console]::Out.WriteLine('held'); Start-Sleep -Seconds 300",
            path.display()
        );
        let mut child = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("powershell runs");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(
            line.trim(),
            "held",
            "the other process did not open the file"
        );
        child
    }

    /// A file another program holds open does not stop the plan. One that
    /// is not shared at all cannot be read, so it is not packed. One that
    /// may be read is packed and compared, and cannot be removed. Either
    /// way it stays in the folder as it is and is listed.
    #[test]
    fn a_file_another_program_holds_open_is_left_and_listed() {
        let name = "index.html";
        for (share, packed, says) in [
            ("None", false, "not packed and are still in the folder"),
            (
                "Read",
                true,
                "in the archive and were also left in the folder",
            ),
        ] {
            let t = tree();
            let Held::File(bytes) = t.held[name].clone() else {
                panic!("{name} is a file");
            };
            let mut holder = hold_open(&t.src.join(name), share);
            // While it is held, another open that would write is refused,
            // so the test is holding what it says it holds.
            assert!(
                fs::OpenOptions::new()
                    .append(true)
                    .open(t.src.join(name))
                    .is_err(),
                "{share}: the file is not held"
            );
            let out = pack(&t, &[], &[]);
            holder.kill().unwrap();
            holder.wait().unwrap();
            let err = text(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{share}: {out:?}");
            assert!(!err.contains("cannot be counted"), "{share}: {err}");
            assert!(err.contains(says) && err.contains(name), "{share}: {err}");
            assert_eq!(fs::read(t.src.join(name)).unwrap(), bytes, "{share}");
            assert_eq!(holdings(&t.src).len(), 1, "{share}: other files were left");
            assert!(!t.work.exists() && !t.journal.exists(), "{share}");
            let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
            if packed {
                let mut data = Vec::new();
                zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
                assert!(data == bytes, "{share}: {name} differs in the archive");
            } else {
                assert!(zip.by_name(name).is_err(), "{share}: {name} was packed");
            }
        }
    }

    /// The files go back into the folder they were in, never through a
    /// link put where it was.
    #[test]
    fn a_restore_does_not_go_through_a_link_at_the_folders_path() {
        let t = tree();
        crashed(&t, "pack-after-journal", 0);
        let moved = t.tmp.path().join("bystander-folder");
        fs::rename(&t.src, &moved).unwrap();
        let elsewhere = t.tmp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        if let Err(e) = std::os::windows::fs::symlink_dir(&elsewhere, &t.src) {
            fs::rename(&moved, &t.src).unwrap();
            skipped(
                "a_restore_does_not_go_through_a_link_at_the_folders_path",
                &format!("no link could be made ({e})"),
                on_ci(),
            );
            return;
        }
        let journal = fs::read(&t.journal).unwrap();
        let out = restore(&t, &[]);
        assert!(!out.status.success(), "{out:?}");
        let err = text(&out.stderr);
        assert!(err.contains("not the folder that was packed"), "{err}");
        assert_eq!(
            fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "written through"
        );
        assert!(fs::read(&t.journal).unwrap() == journal);

        fs::remove_dir(&t.src).unwrap();
        fs::rename(&moved, &t.src).unwrap();
        fs::remove_dir_all(&elsewhere).unwrap();
        assert_ok(&restore(&t, &[]));
        assert_restored(&t, "the folder back in its place");
    }

    /// A folder OneDrive keeps in sync is refused.
    #[test]
    fn a_onedrive_folder_is_refused() {
        let t = tree();
        let out = pack(&t, &[], &[("OneDrive", s(t.tmp.path()))]);
        assert_refused(&t, &out, "cloud service");
    }

    /// So is a folder below one that carries a mark cloud files carry, here
    /// "free up space", whatever its path. `attrib` sets it on an ordinary
    /// folder where the system allows; no sync client is at hand to set it.
    /// It does on the NTFS volumes CI runs on, so there it has to run.
    #[test]
    fn a_folder_below_one_marked_as_cloud_files_is_refused() {
        let t = tree();
        let set = std::process::Command::new("attrib")
            .arg("+u")
            .arg(t.tmp.path())
            .output();
        let marked = {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_UNPINNED: u32 = 0x10_0000;
            fs::metadata(t.tmp.path()).unwrap().file_attributes() & FILE_ATTRIBUTE_UNPINNED != 0
        };
        if !marked {
            skipped(
                "a_folder_below_one_marked_as_cloud_files_is_refused",
                &format!("attrib +u did not mark the folder ({set:?})"),
                on_ci(),
            );
            return;
        }
        let out = pack(&t, &[], &[]);
        assert_refused(&t, &out, "cloud service");
    }
}

/// A folder holding two folders, a file and a file no pack is asked for.
/// `pack a b c.txt` takes the three items and leaves the folder and
/// `keep.txt`.
struct Items {
    tmp: TempDir,
    archive: PathBuf,
    held: BTreeMap<String, Held>,
}

const ITEMS: &[&str] = &["a", "b", "c.txt"];

fn items_tree() -> Items {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("a/d")).unwrap();
    fs::create_dir(root.join("b")).unwrap();
    fs::write(root.join("a/x.txt"), b"x in a").unwrap();
    fs::write(root.join("a/d/y.txt"), vec![7u8; 100_000]).unwrap();
    fs::write(root.join("b/z.txt"), b"z in b").unwrap();
    fs::write(root.join("b/w.txt"), b"w in b").unwrap();
    fs::write(root.join("c.txt"), b"a loose file").unwrap();
    fs::write(root.join("keep.txt"), BYSTANDER).unwrap();
    let mut held = holdings(root);
    held.remove("keep.txt");
    Items {
        archive: root.join("out.zip"),
        held,
        tmp,
    }
}

fn pack_items(t: &Items, items: &[&str], extra: &[&str], env: &[(&str, &str)]) -> Output {
    let paths: Vec<PathBuf> = items.iter().map(|i| t.tmp.path().join(i)).collect();
    let mut args = vec!["pack"];
    args.extend(paths.iter().map(|p| s(p)));
    args.extend_from_slice(&["-o", s(&t.archive)]);
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn removing<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["--remove-sources", "--yes", "--keep-free", "0"];
    args.extend_from_slice(extra);
    args
}

/// The archive holds every item at its top level, each file whole.
fn assert_items_archived(t: &Items) {
    let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
    let mut names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().unwrap().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "a/",
            "a/d/",
            "a/d/y.txt",
            "a/x.txt",
            "b/",
            "b/w.txt",
            "b/z.txt",
            "c.txt"
        ]
    );
    for (name, held) in &t.held {
        let Held::File(bytes) = held else {
            panic!("{name} is a link")
        };
        let mut data = Vec::new();
        zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
        assert!(data == *bytes, "{name} differs");
    }
}

/// The folder and the file nobody asked for are as they were.
fn assert_bystander(t: &Items) {
    assert!(t.tmp.path().is_dir());
    assert_eq!(fs::read(t.tmp.path().join("keep.txt")).unwrap(), BYSTANDER);
}

/// Every file of the items is in its place, or committed to the archive.
fn assert_items_kept(t: &Items, when: &str) {
    assert_bystander(t);
    let now = holdings(t.tmp.path());
    let journal = t.tmp.path().join("out.zip.hatchzip-pack");
    let committed: Vec<String> = if journal.exists() {
        let (j, _) = journal_of(&journal);
        j["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_owned())
            .collect()
    } else {
        Vec::new()
    };
    for (name, held) in &t.held {
        match now.get(name) {
            Some(h) => assert_eq!(h, held, "{when}: {name} changed"),
            None => assert!(committed.contains(name), "{when}: {name} is lost"),
        }
    }
}

#[test]
fn several_items_are_packed_into_one_archive_and_removed() {
    let t = items_tree();
    let out = pack_items(&t, ITEMS, &removing(&[]), &[]);
    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("Every item was packed and removed"),
        "{out:?}"
    );
    for item in ITEMS {
        assert!(!t.tmp.path().join(item).exists(), "{item} is still there");
    }
    assert_bystander(&t);
    assert!(!t.tmp.path().join("out.zip.hatchzip-pack").exists());
    assert!(!t.tmp.path().join("out.zip.hatchzip-packing").exists());
    assert_items_archived(&t);
}

#[test]
fn several_items_are_packed_and_kept_with_keep_source() {
    let t = items_tree();
    assert_ok(&pack_items(&t, ITEMS, &["--keep-source"], &[]));
    let mut now = holdings(t.tmp.path());
    now.remove("keep.txt");
    now.remove("out.zip");
    assert_eq!(now, t.held);
    assert_items_archived(&t);
}

#[test]
fn a_pack_of_several_items_killed_at_each_step_resumes() {
    for (point, after) in [
        ("pack-after-entry", 2),
        ("pack-after-compress", 1),
        ("pack-after-flush", 1),
        ("pack-after-verify", 1),
        ("pack-after-journal", 1),
        ("pack-after-rename", 0),
        ("pack-after-rmdir", 1),
    ] {
        let t = items_tree();
        let when = format!("{point}#{after}");
        let env = [
            ("HATCHZIP_BATCH_ENTRIES", "2"),
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", &after.to_string()),
        ];
        let out = pack_items(&t, ITEMS, &removing(&[]), &env);
        assert!(!out.status.success(), "{when} should have crashed");
        assert_items_kept(&t, &when);
        assert_ok(&pack_items(&t, ITEMS, &removing(&[]), &[]));
        for item in ITEMS {
            assert!(
                !t.tmp.path().join(item).exists(),
                "{when}: {item} is still there"
            );
        }
        assert_bystander(&t);
        assert_items_archived(&t);
    }
}

#[test]
fn a_killed_pack_of_several_items_is_restored() {
    let t = items_tree();
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "2"),
        ("HATCHZIP_CRASH_AT", "pack-after-journal"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];
    assert!(!pack_items(&t, ITEMS, &removing(&[]), &env).status.success());
    assert_ok(&hatchzip(
        &["pack", "--restore", s(&t.archive), "--keep-free", "0"],
        &[],
    ));
    let mut now = holdings(t.tmp.path());
    now.remove("keep.txt");
    assert_eq!(now, t.held);
    assert_bystander(&t);
    assert!(!t.archive.exists());
}

#[test]
fn a_pack_of_several_items_resumes_only_with_the_same_items() {
    let t = items_tree();
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "2"),
        ("HATCHZIP_CRASH_AT", "pack-after-journal"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];
    assert!(!pack_items(&t, ITEMS, &removing(&[]), &env).status.success());
    let before = holdings(t.tmp.path());
    for other in [&["a", "b"][..], &["a", "b", "c.txt", "keep.txt"][..]] {
        let out = pack_items(&t, other, &removing(&[]), &[]);
        assert!(!out.status.success(), "{other:?} went on");
        assert!(
            text(&out.stderr).contains("is already being packed"),
            "{out:?}"
        );
        assert_eq!(
            holdings(t.tmp.path()),
            before,
            "{other:?} changed something"
        );
    }
    let (j, _) = journal_of(&t.tmp.path().join("out.zip.hatchzip-pack"));
    assert_eq!(j["version"], 4);
    assert_eq!(j["items"], serde_json::json!(ITEMS));
}

#[test]
fn several_items_are_refused_where_one_archive_cannot_take_them() {
    let t = items_tree();
    let root = t.tmp.path();
    let before = holdings(root);
    let (a, b, d) = (root.join("a"), root.join("b"), root.join("a/d"));
    let inside = root.join("a/out.zip");
    let cases: [(Vec<&str>, &str); 3] = [
        // Items of two folders.
        (
            vec!["pack", s(&b), s(&d), "-o", s(&t.archive)],
            "where the other items are",
        ),
        // No name for the archive.
        (vec!["pack", s(&a), s(&b)], "-o NAME.zip"),
        // The archive inside an item.
        (
            vec!["pack", s(&a), s(&b), "-o", s(&inside)],
            "inside the folder being packed",
        ),
    ];
    for (mut args, says) in cases {
        args.extend_from_slice(&removing(&[]));
        let out = hatchzip(&args, &[]);
        assert!(!out.status.success(), "{args:?} was not refused");
        assert!(text(&out.stderr).contains(says), "{args:?}: {out:?}");
        assert_eq!(holdings(root), before, "{args:?} changed something");
    }
}

/// Kills a pack of [`ITEMS`] once `a` is committed and nothing else is.
fn kill_after_a(t: &Items) {
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "2"),
        ("HATCHZIP_CRASH_AT", "pack-after-journal"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    assert!(!pack_items(t, ITEMS, &removing(&[]), &env).status.success());
}

/// A resume does not take an item someone moved away for one the pack
/// removed: the archive has nothing of it.
#[test]
fn an_item_moved_away_stops_the_resume() {
    for item in ["b", "c.txt"] {
        let t = items_tree();
        kill_after_a(&t);
        let there = t.tmp.path().join(item);
        let moved = TempDir::new().unwrap();
        let away = moved.path().join("away");
        fs::rename(&there, &away).unwrap();
        let before = holdings(t.tmp.path());
        let out = pack_items(&t, ITEMS, &removing(&[]), &[]);
        assert!(!out.status.success(), "{item}: {out:?}");
        assert!(
            text(&out.stderr).contains("this pack did not remove it"),
            "{out:?}"
        );
        assert_eq!(holdings(t.tmp.path()), before, "{item}");
        fs::rename(&away, &there).unwrap();
        assert_ok(&pack_items(&t, ITEMS, &removing(&[]), &[]));
        assert_items_archived(&t);
        assert_bystander(&t);
    }
}

/// On a disk that ignores case an item is packed under the name its folder
/// lists, however it is typed, and a resume finds it by any of them, also
/// once the pack removed it.
#[test]
fn items_are_packed_under_their_names_on_disk() {
    let typed = &["A", "B", "C.TXT"];
    let t = items_tree();
    if !t.tmp.path().join("A").exists() {
        return;
    }
    assert_ok(&pack_items(&t, typed, &["--keep-source"], &[]));
    assert_items_archived(&t);
    for (point, after) in [("pack-after-journal", "1"), ("pack-after-rmdir", "1")] {
        let t = items_tree();
        let env = [
            ("HATCHZIP_BATCH_ENTRIES", "2"),
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", after),
        ];
        let out = pack_items(&t, typed, &removing(&[]), &env);
        assert!(!out.status.success(), "{point} should have crashed");
        assert_items_kept(&t, point);
        assert_ok(&pack_items(&t, ITEMS, &removing(&[]), &[]));
        assert_items_archived(&t);
        assert_bystander(&t);
    }
}

/// So is an accented name typed in the other Unicode form, and the archive
/// does not get inside an item that way.
#[test]
fn an_item_typed_in_another_unicode_form_is_the_one_on_disk() {
    let (on_disk, typed) = ("caf\u{e9}", "cafe\u{301}");
    let t = items_tree();
    let root = t.tmp.path();
    fs::rename(root.join("b"), root.join(on_disk)).unwrap();
    if !root.join(typed).exists() {
        return;
    }
    let inside = root.join(typed).join("out.zip");
    let (a, b) = (root.join("a"), root.join(typed));
    let mut args = vec!["pack", s(&a), s(&b), "-o", s(&inside)];
    args.extend_from_slice(&removing(&[]));
    let out = hatchzip(&args, &[]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("inside the folder being packed"),
        "{out:?}"
    );
    let listed = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .find(|n| n.starts_with("caf"))
        .unwrap();
    assert_ok(&pack_items(&t, &["a", typed], &["--keep-source"], &[]));
    let zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
    assert!(
        zip.file_names()
            .any(|n| n.unwrap() == format!("{listed}/z.txt")),
        "not packed as {listed:?}"
    );
}

/// The folder several items are in can have no name to type, as `/` and
/// `D:\` have none, so the archive's name confirms them.
#[test]
fn the_archives_name_confirms_a_pack_of_several_items() {
    let answering = |t: &Items, answer: &str| -> Output {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new(env!("CARGO_BIN_EXE_hatchzip"))
            .arg("pack")
            .args(ITEMS.iter().map(|i| t.tmp.path().join(i)))
            .args(["-o", s(&t.archive), "--remove-sources"])
            .args(["--keep-free", "0"])
            .env("HATCHZIP_STATE_DIR", state_dir())
            .env("HATCHZIP_ASK_ANYWAY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let t = items_tree();
    let folder = t.tmp.path().file_name().unwrap().to_str().unwrap();
    let before = holdings(t.tmp.path());
    for answer in ["y", "", "out", folder] {
        let out = answering(&t, &format!("{answer}\n"));
        assert!(!out.status.success(), "{answer:?}: {out:?}");
        assert!(
            text(&out.stderr).contains("not the archive's name"),
            "{out:?}"
        );
        assert_eq!(holdings(t.tmp.path()), before, "{answer:?}");
    }
    assert_ok(&answering(&t, "out.zip\n"));
    assert_items_archived(&t);
    assert_bystander(&t);
}

#[test]
fn check_names_the_items() {
    let t = items_tree();
    for mode in ["--keep-source", "--remove-sources"] {
        let out = pack_items(&t, ITEMS, &[mode, "--check"], &[]);
        assert!(text(&out.stdout).contains("a, b, c.txt in "), "{out:?}");
    }
}

/// `Documents` kept in iCloud is a cloud folder in a home folder that is
/// not one, so every item is looked at.
#[cfg(target_os = "macos")]
#[test]
fn an_item_that_is_a_cloud_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let drive = home.join("Library/Mobile Documents/com~apple~CloudDocs");
    let (music, documents) = (home.join("Music"), home.join("Documents"));
    for dir in [&drive, &music, &documents] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(music.join("a.txt"), b"a").unwrap();
    fs::write(documents.join("b.txt"), b"b").unwrap();
    std::os::unix::fs::symlink(&documents, drive.join("Documents")).unwrap();
    let before = holdings(&home);
    let archive = home.join("out.zip");
    let typed = home.join("documents");
    for item in [&documents, &typed] {
        if !item.exists() {
            continue;
        }
        let mut args = vec!["pack", s(&music), s(item), "-o", s(&archive)];
        args.extend_from_slice(&removing(&[]));
        let out = hatchzip(&args, &[("HOME", s(&home))]);
        assert!(!out.status.success(), "{out:?}");
        assert!(text(&out.stderr).contains("cloud service"), "{out:?}");
        assert_eq!(holdings(&home), before);
    }
}

/// OneDrive's folder in a Windows home folder is the same.
#[cfg(windows)]
#[test]
fn an_item_that_is_a_cloud_folder_is_refused() {
    let t = items_tree();
    let before = holdings(t.tmp.path());
    let cloud = t.tmp.path().join("b");
    let out = pack_items(&t, ITEMS, &removing(&[]), &[("OneDrive", s(&cloud))]);
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("cloud service"), "{out:?}");
    assert_eq!(holdings(t.tmp.path()), before);
}

#[test]
fn finish_requires_journal_continuity() {
    let t = tree();
    crashed(&t, "pack-after-start", 0);
    let initial = fs::read(&t.journal).unwrap();
    crashed(&t, "pack-after-remove", 0);
    for name in t.held.keys() {
        let file = t.src.join(name);
        if fs::symlink_metadata(&file).is_err() {
            fs::write(file, b"another photo").unwrap();
        }
    }
    fs::write(&t.journal, &initial).unwrap();
    let work = fs::read(&t.work).unwrap();
    assert!(!finish(&t).status.success());
    assert_eq!(fs::read(t.work).unwrap(), work);
    assert_eq!(fs::read(t.journal).unwrap(), initial);
}

#[test]
fn finish_checks_the_index_after_restart() {
    let t = tree();
    crashed(&t, "pack-after-done", 0);
    let mut bytes = fs::read(&t.work).unwrap();
    let at = bytes.windows(4).position(|b| b == b"PK\x01\x02").unwrap();
    bytes[at] = 0;
    fs::write(&t.work, &bytes).unwrap();
    assert!(!finish(&t).status.success());
    assert_eq!(fs::read(t.work).unwrap(), bytes);
    assert!(t.journal.exists());
    assert!(!t.archive.exists());
}

#[cfg(unix)]
#[test]
fn recovery_checks_work_name_before_removal() {
    for resumed in [false, true] {
        let t = tree();
        let moment = if resumed {
            crashed(&t, "pack-after-journal", 0);
            "settling"
        } else {
            "committed"
        };
        let touch = format!("{moment}:replace:../site.zip.hatchzip-packing");
        let out = pack(&t, &[], &[("HATCHZIP_PACK_TOUCH", &touch)]);
        assert!(!out.status.success());
        assert_eq!(manifest(&t.src), t.before);
    }
}

fn recovery_pair() -> Tree {
    let mut t = tree();
    fs::remove_dir_all(&t.src).unwrap();
    fs::create_dir(&t.src).unwrap();
    fs::write(t.src.join("a"), b"").unwrap();
    fs::write(t.src.join("b"), b"photo").unwrap();
    t.before = manifest(&t.src);
    t.held = holdings(&t.src);
    t
}

#[test]
fn recovery_checks_legacy_empty_entries() {
    let t = recovery_pair();
    crashed(&t, "pack-after-start", 0);
    let mut initial = journal_of(&t.journal).0;
    initial.as_object_mut().unwrap().remove("paired");
    crashed(&t, "pack-after-remove", 1);
    legacy_snapshot(&t);
    fs::write(&t.journal, serde_json::to_vec(&initial).unwrap()).unwrap();
    fs::write(t.src.join("a"), b"new").unwrap();
    let work = fs::read(&t.work).unwrap();
    assert!(!finish(&t).status.success());
    assert_eq!(fs::read(t.work).unwrap(), work);
    assert!(t.journal.exists());
}

#[test]
fn recovery_salvages_a_verified_prefix() {
    let t = recovery_pair();
    fs::write(t.src.join("a"), b"first").unwrap();
    let killed = pack(
        &t,
        &[],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
        ],
    );
    assert!(!killed.status.success());
    assert!(!t.src.join("a").exists());
    let mut bytes = fs::read(&t.work).unwrap();
    bytes.extend_from_slice(b"PK\x03\x04abcdefghij");
    fs::write(&t.work, &bytes).unwrap();
    let j = fs::read(&t.journal).unwrap();
    let source = manifest(&t.src);
    assert!(!finish(&t).status.success());
    assert!(!pack(&t, &[], &[]).status.success());
    assert!(!restore(&t, &[]).status.success());
    let dest = t.tmp.path().join("saved.zip");
    let save = || {
        hatchzip(
            &["pack", "--finish", s(&t.archive), "--salvage", s(&dest)],
            &[],
        )
    };
    let mut damaged = bytes.clone();
    let last = damaged.len() - 15;
    damaged[last] ^= 1;
    fs::write(&t.work, &damaged).unwrap();
    assert!(!save().status.success());
    assert!(!dest.exists());
    fs::write(&t.work, &bytes).unwrap();
    assert_ok(&save());
    assert!(!save().status.success());
    let mut zip = zip::ZipArchive::new(fs::File::open(&dest).unwrap()).unwrap();
    let mut actual = Vec::new();
    zip.by_name("a").unwrap().read_to_end(&mut actual).unwrap();
    assert_eq!(actual, b"first");
    assert!(zip.by_name("b").is_err());
    assert_eq!(manifest(&t.src), source);
    assert_eq!(fs::read(&t.work).unwrap(), bytes);
    assert_eq!(fs::read(&t.journal).unwrap(), j);
}

#[test]
fn recovery_advice_requires_the_original_file() {
    let t = recovery_pair();
    crashed(&t, "pack-after-compress", 0);
    fs::remove_file(t.src.join("a")).unwrap();
    fs::remove_file(t.src.join("b")).unwrap();
    let out = finish(&t);
    assert!(!out.status.success());
    let msg = text(&out.stderr);
    assert!(
        msg.contains("original") && !msg.contains("empty file"),
        "{msg}"
    );
}

#[test]
fn removal_checks_each_committed_range() {
    for resumed in [false, true] {
        for how in ["truncate", "overwrite"] {
            let t = recovery_pair();
            if resumed {
                crashed(&t, "pack-after-journal", 0);
            }
            let out = pack(&t, &[], &[("HATCHZIP_PACK_CHANGE_TAIL", how)]);
            assert!(!out.status.success(), "{how}, resumed={resumed}");
            assert!(!t.src.join("a").exists());
            assert_eq!(fs::read(t.src.join("b")).unwrap(), b"photo");
            assert!(t.work.exists() && t.journal.exists());
        }
    }
}

#[test]
fn recovery_validates_directory_headers() {
    let mut t = recovery_pair();
    fs::rename(t.src.join("b"), t.src.join("photo")).unwrap();
    t.before = manifest(&t.src);
    t.held = holdings(&t.src);
    crashed(&t, "pack-after-start", 0);
    let mut initial = journal_of(&t.journal).0;
    initial.as_object_mut().unwrap().remove("paired");
    crashed(&t, "pack-after-remove", 1);
    let j = legacy_snapshot(&t);
    let offset = j["entries"][1]["offset"].as_u64().unwrap() as usize;
    let mut bytes = fs::read(&t.work).unwrap();
    assert_eq!(&bytes[offset + 30..offset + 35], b"photo");
    bytes[offset + 34] = b'/';
    fs::write(&t.work, &bytes).unwrap();
    fs::write(&t.journal, serde_json::to_vec(&initial).unwrap()).unwrap();
    fs::write(t.src.join("a"), b"").unwrap();
    assert!(!finish(&t).status.success());
    assert_eq!(fs::read(t.work).unwrap(), bytes);
    assert!(t.journal.exists());
}

#[test]
fn recovery_requires_independent_legacy_entry_boundaries() {
    let mut t = recovery_pair();
    fs::remove_file(t.src.join("b")).unwrap();
    fs::write(t.src.join("photo"), [7; 20]).unwrap();
    t.before = manifest(&t.src);
    t.held = holdings(&t.src);
    let run = |point, after| {
        pack(
            &t,
            &["--store"],
            &[
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ],
        )
    };
    assert!(!run("pack-after-start", "0").status.success());
    let mut initial = journal_of(&t.journal).0;
    initial.as_object_mut().unwrap().remove("paired");
    assert!(!run("pack-after-remove", "1").status.success());
    assert!(!t.src.join("photo").exists());
    let mut work = fs::read(&t.work).unwrap();
    // Recreate the pre-checkpoint layout with no private extra field.
    let extra = u16::from_le_bytes(work[28..30].try_into().unwrap()) as usize;
    assert_eq!(extra, 9 + 108);
    work.drain(31 + 9..31 + extra);
    assert_eq!(&work[40..44], b"PK\x03\x04");
    assert_eq!(work.len(), 40 + 64);
    work[28] = 9 ^ 64;
    let journal = serde_json::to_vec(&initial).unwrap();
    fs::write(&t.work, &work).unwrap();
    fs::write(&t.journal, &journal).unwrap();
    fs::write(t.src.join("a"), b"").unwrap();
    assert!(!finish(&t).status.success());
    assert_eq!(fs::read(&t.work).unwrap(), work);
    assert_eq!(fs::read(&t.journal).unwrap(), journal);
}

#[test]
fn recovery_matches_the_legacy_index_to_the_journal() {
    let t = tree();
    crashed(&t, "pack-after-index", 0);
    let journal = serde_json::to_vec(&legacy_snapshot(&t)).unwrap();
    fs::write(&t.journal, &journal).unwrap();
    let good = fs::read(&t.work).unwrap();
    let mut index = zip::ZipArchive::new(std::io::Cursor::new(&good)).unwrap();
    let i = (0..index.len())
        .find(|&i| !index.by_index_raw(i).unwrap().is_dir())
        .unwrap();
    let at = index.by_index_raw(i).unwrap().central_header_start() as usize;
    let mut changed = good.clone();
    changed[at + 16] ^= 1;
    fs::write(&t.work, &changed).unwrap();
    assert!(!finish(&t).status.success());
    assert_eq!(fs::read(&t.work).unwrap(), changed);
    assert_eq!(fs::read(&t.journal).unwrap(), journal);
    fs::write(&t.work, &good).unwrap();
    assert_ok(&finish(&t));
    assert!(t.archive.exists());
}

#[test]
fn recovery_checks_entries_after_an_empty_file() {
    for op in ["resume", "finish", "restore"] {
        let t = recovery_pair();
        fs::rename(t.src.join("b"), t.src.join("photo")).unwrap();
        fs::write(t.src.join("0"), b"zero").unwrap();
        fs::write(t.src.join("1"), b"one").unwrap();
        let killed = pack(
            &t,
            &["--store"],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "2"),
                ("HATCHZIP_CRASH_AT", "pack-after-verify"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ],
        );
        assert!(!killed.status.success());
        let work = fs::read(&t.work).unwrap();
        assert!(work.ends_with(b"photo"));
        let journal = fs::read(&t.journal).unwrap();
        fs::write(t.src.join("a"), b"new").unwrap();
        fs::remove_file(t.src.join("photo")).unwrap();
        let out = match op {
            "resume" => pack(&t, &["--store"], &[]),
            "finish" => finish(&t),
            _ => restore(&t, &[]),
        };
        assert!(!out.status.success(), "{op}");
        assert_eq!(fs::read(&t.work).unwrap(), work);
        assert_eq!(fs::read(&t.journal).unwrap(), journal);
    }
}

#[test]
fn recovery_checks_legacy_flags_and_methods() {
    for delta in [8, 10] {
        for resume in [false, true] {
            let t = recovery_pair();
            let out = pack(
                &t,
                &["--store"],
                &[("HATCHZIP_CRASH_AT", "pack-after-done")],
            );
            assert!(!out.status.success());
            let journal = serde_json::to_vec(&legacy_snapshot(&t)).unwrap();
            fs::write(&t.journal, &journal).unwrap();
            let mut work = fs::read(&t.work).unwrap();
            let cd = work.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
            work[cd + delta] ^= if delta == 8 { 1 } else { 8 };
            fs::write(&t.work, &work).unwrap();
            let out = if resume {
                pack(&t, &["--store"], &[])
            } else {
                finish(&t)
            };
            assert!(!out.status.success(), "delta={delta}, resume={resume}");
            assert_eq!(fs::read(&t.work).unwrap(), work);
            assert_eq!(fs::read(&t.journal).unwrap(), journal);
            assert!(!t.archive.exists());
        }
    }
}

#[test]
fn recovery_stops_at_the_writers_provisional_header() {
    for zip64 in [false, true] {
        let t = recovery_pair();
        let data = b"PK\x03\x04a nested archive header is just data";
        fs::write(t.src.join("b"), data).unwrap();
        let mut env = vec![
            ("HATCHZIP_CRASH_AT", "pack-before-patch"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ];
        if zip64 {
            env.push(("HATCHZIP_PACK_ZIP64", "1"));
        }
        let killed = pack(&t, &["--store"], &env);
        assert!(!killed.status.success());
        assert!(fs::read(&t.work).unwrap().ends_with(data));
        assert_ok(&pack(&t, &["--store"], &[]));
        let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
        let mut actual = Vec::new();
        zip.by_name("b").unwrap().read_to_end(&mut actual).unwrap();
        assert_eq!(actual, data);
    }
}

fn verified_tail(encrypted: bool) -> Tree {
    interrupted_tail(encrypted, "pack-after-verify", "1")
}

fn interrupted_tail(encrypted: bool, point: &str, after: &str) -> Tree {
    let t = recovery_pair();
    fs::remove_file(t.src.join("b")).unwrap();
    fs::write(t.src.join("0"), b"zero").unwrap();
    fs::write(t.src.join("1"), b"one").unwrap();
    fs::write(t.src.join("photo"), [b'P'; 20]).unwrap();
    let args: &[&str] = if encrypted {
        &["--store", "--password", "test"]
    } else {
        &["--store"]
    };
    let killed = pack(
        &t,
        args,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "2"),
            ("HATCHZIP_CRASH_AT", point),
            ("HATCHZIP_CRASH_AFTER", after),
        ],
    );
    assert!(!killed.status.success());
    assert!(!t.src.join("1").exists());
    t
}

fn assert_tail_preserved(t: &Tree, encrypted: bool) {
    let work = fs::read(&t.work).unwrap();
    let journal = fs::read(&t.journal).unwrap();
    let password: &[(&str, &str)] = if encrypted {
        &[("HATCHZIP_PASSWORD", "test")]
    } else {
        &[]
    };
    for op in ["resume", "finish", "restore"] {
        let out = match op {
            "resume" => pack(t, &["--store"], password),
            "finish" => finish(t),
            _ => restore(t, password),
        };
        assert!(!out.status.success(), "{op}");
        assert_eq!(fs::read(&t.work).unwrap(), work);
        assert_eq!(fs::read(&t.journal).unwrap(), journal);
    }
}

#[test]
fn recovery_compares_encrypted_tail_contents() {
    for replacement in [&b""[..], &[b'X'; 20]] {
        let t = verified_tail(true);
        fs::write(t.src.join("photo"), replacement).unwrap();
        assert_tail_preserved(&t, true);
    }
}

#[test]
fn recovery_checks_the_entire_extra_field() {
    let t = verified_tail(false);
    let mut work = fs::read(&t.work).unwrap();
    let at = journal_of(&t.journal).0["committed_len"].as_u64().unwrap() as usize;
    assert_eq!(&work[at + 28..at + 31], &[9, 0, b'a']);
    work[at + 28] ^= 64;
    fs::write(&t.work, work).unwrap();
    fs::remove_file(t.src.join("photo")).unwrap();
    assert_tail_preserved(&t, false);
}

#[test]
fn provisional_entries_require_matching_bytes() {
    for encrypted in [false, true] {
        let t = interrupted_tail(encrypted, "pack-before-patch", "3");
        fs::write(t.src.join("photo"), [b'X'; 20]).unwrap();
        assert_tail_preserved(&t, encrypted);
    }
}

#[test]
fn restore_retries_extraction_cleanup() {
    let t = tree();
    crashed(&t, "pack-after-journal", 1);
    let killed = restore(&t, &[("HATCHZIP_CRASH_AT", "forgot-extraction")]);
    assert!(!killed.status.success());
    assert_ok(&restore(&t, &[]));
    assert_restored(&t, "extraction cleanup");
}

#[test]
fn retry_reclaims_the_first_snapshot() {
    let t = tree();
    let other = t
        .tmp
        .path()
        .join("site.zip.hatchzip-pack.1234567890abcdef1234567890abcdef.tmp");
    fs::write(&other, b"unrelated").unwrap();
    let killed = pack(&t, &[], &[("HATCHZIP_CRASH_AT", "pack-snapshot-written")]);
    assert!(!killed.status.success());
    let temp = fs::read_dir(t.tmp.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p != &other && p.extension().is_some_and(|s| s == "tmp"))
        .unwrap();
    assert_ok(&pack(&t, &[], &[]));
    assert!(!temp.exists());
    assert_eq!(fs::read(other).unwrap(), b"unrelated");
}

#[test]
fn restore_cleanup_leaves_unrelated_files() {
    for encrypted in [false, true] {
        let t = recovery_pair();
        let args: &[&str] = if encrypted {
            &["--password", "test"]
        } else {
            &[]
        };
        let killed = pack(
            &t,
            args,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ],
        );
        assert!(!killed.status.success());
        let killed = restore(
            &t,
            &[
                ("HATCHZIP_PASSWORD", "test"),
                ("HATCHZIP_CRASH_AT", "removed-journal"),
            ],
        );
        assert!(!killed.status.success());
        let files = ["folders", "state-0", "state-1"]
            .map(|suffix| t.tmp.path().join(format!("site.zip.hatchzip-{suffix}")));
        for p in &files {
            assert!(!p.exists());
            fs::write(p, BYSTANDER).unwrap();
        }
        let tail = t.tmp.path().join("site.zip.hatchzip-tail");
        assert!(tail.exists());
        if encrypted {
            fs::write(&tail, BYSTANDER).unwrap();
        }
        let out = restore(&t, &[("HATCHZIP_PASSWORD", "test")]);
        assert_ok(&out);
        for p in files {
            assert_eq!(fs::read(&p).unwrap(), BYSTANDER);
            assert!(text(&out.stderr).contains(p.file_name().unwrap().to_str().unwrap()));
        }
        if encrypted {
            assert_eq!(fs::read(tail).unwrap(), BYSTANDER);
            assert!(text(&out.stderr).contains("site.zip.hatchzip-tail"));
        } else {
            assert!(!tail.exists());
        }
    }
}

#[test]
fn recovery_retries_a_partial_provisional_entry() {
    for encrypted in [false, true] {
        for op in ["resume", "restore", "finish"] {
            let t = interrupted_tail(encrypted, "pack-before-patch", "3");
            let file = fs::OpenOptions::new().write(true).open(&t.work).unwrap();
            file.set_len(file.metadata().unwrap().len() - if encrypted { 21 } else { 11 })
                .unwrap();
            drop(file);
            let env: &[(&str, &str)] = if encrypted {
                &[("HATCHZIP_PASSWORD", "test")]
            } else {
                &[]
            };
            if encrypted && op == "finish" {
                let before = fs::read(&t.work).unwrap();
                let wrong = hatchzip(
                    &["pack", "--finish", s(&t.archive), "--password", "wrong"],
                    &[],
                );
                assert!(!wrong.status.success());
                assert_eq!(fs::read(&t.work).unwrap(), before);
            }
            let out = match op {
                "resume" => pack(&t, &["--store"], env),
                "restore" => restore(&t, env),
                _ => hatchzip(&["pack", "--finish", s(&t.archive)], env),
            };
            assert_ok(&out);
            if op == "resume" {
                assert_ok(&hatchzip(&["test", s(&t.archive)], env));
            } else {
                assert_eq!(fs::read(t.src.join("photo")).unwrap(), [b'P'; 20]);
            }
        }
    }
}

#[test]
fn a_partial_deflate_stream_must_match_the_original_prefix() {
    for encrypted in [false, true] {
        let t = recovery_pair();
        fs::remove_file(t.src.join("a")).unwrap();
        let original = vec![b'P'; 128 * 1024];
        fs::write(t.src.join("b"), &original).unwrap();
        let args: &[&str] = if encrypted {
            &["--password", "test"]
        } else {
            &[]
        };
        let killed = pack(&t, args, &[("HATCHZIP_CRASH_AT", "pack-before-patch")]);
        assert!(!killed.status.success());
        let mut bytes = fs::read(&t.work).unwrap();
        bytes.truncate(bytes.len() - 60);
        fs::write(&t.work, &bytes).unwrap();
        fs::write(t.src.join("b"), vec![b'X'; original.len()]).unwrap();
        assert!(!pack(&t, args, &[]).status.success());
        assert_eq!(fs::read(&t.work).unwrap(), bytes);
        fs::write(t.src.join("b"), &original).unwrap();
        assert_ok(&pack(&t, args, &[]));
    }
}
