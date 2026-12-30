//! Helpers shared by the end to end suites: sample content, running the real
//! binary, and checking what landed on disk.

// Each suite is its own crate and uses a different subset.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub type Files = BTreeMap<String, Vec<u8>>;

/// Every builder also adds this as an explicit directory entry.
pub const EMPTY_DIR: &str = "game/saves";

/// A password for a test, made when the tests run: each run gets a fresh
/// random part, so none is written in the source, and a run never reuses
/// another's.
pub struct Secret {
    base: &'static str,
    made: std::sync::OnceLock<String>,
}

impl Secret {
    pub const fn new(base: &'static str) -> Self {
        Self {
            base,
            made: std::sync::OnceLock::new(),
        }
    }

    /// The random part added to the base, which a journal must not hold
    /// either.
    pub fn tail(&self) -> &str {
        &self[self.base.len()..]
    }
}

impl std::ops::Deref for Secret {
    type Target = str;

    fn deref(&self) -> &str {
        self.made.get_or_init(|| {
            use std::hash::{BuildHasher, Hasher};
            let n = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            format!("{}{n:016x}", self.base)
        })
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    // xorshift, so the data doesn't compress and tests stay deterministic.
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

pub fn sample_files() -> Files {
    let mut files = Files::new();
    files.insert("game/data/big.pak".into(), noise(3_000_000, 1));
    files.insert("game/data/small.pak".into(), noise(70_000, 2));
    files.insert(
        "game/config/settings.ini".into(),
        b"volume=7\n".repeat(20_000),
    );
    files.insert("game/empty.txt".into(), Vec::new());
    files.insert(
        "game/naïve résumé/日本語.txt".into(),
        "unicode names survive\n".into(),
    );
    for i in 0..40 {
        files.insert(
            format!("game/many/file{i:02}.txt"),
            format!("file number {i}\n").into(),
        );
    }
    files
}

/// Where runs note the folders chosen for them, instead of the profile of
/// whoever runs the tests. Records are per archive path, and every test has
/// its own folder, so the suites can share it.
pub fn state_dir() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("chosen-outputs")
}

/// Puts a link at `path` that points nowhere. Windows can only make one with
/// Developer Mode on or as admin, so tests step aside when this returns
/// false.
pub fn dangling_link(target: &Path, path: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, path).is_ok();
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, path).is_ok();
    #[cfg(not(any(unix, windows)))]
    return false;
}

/// Changes the id of the folder that a conversion's or a pack's journal
/// holds. The file is JSON on its first line, for a pack's with records
/// after it.
pub fn edit_folder_id(journal: &Path, edit: impl Fn(&mut serde_json::Value)) {
    let bytes = fs::read(journal).unwrap();
    let end = bytes
        .iter()
        .position(|&b| b == b'\n')
        .unwrap_or(bytes.len());
    let mut json: serde_json::Value = serde_json::from_slice(&bytes[..end]).unwrap();
    let key = ["work_id", "source_id"]
        .into_iter()
        .find(|k| json.get(k).is_some())
        .unwrap_or_else(|| panic!("no folder id in {}", journal.display()));
    edit(&mut json[key]);
    let mut out = serde_json::to_vec(&json).unwrap();
    out.extend_from_slice(&bytes[end..]);
    if json["paired"] == true {
        // Model a journal written with that folder id. Keep its checkpoint
        // consistent so the test reaches the folder identity check.
        use sha2::{Digest, Sha256};
        let work = journal.with_extension("hatchzip-packing");
        let mut zip = fs::read(&work).unwrap();
        if !zip.is_empty() {
            let word = |i: usize| usize::from(u16::from_le_bytes([zip[i], zip[i + 1]]));
            let end = 30 + word(26) + word(28);
            assert_eq!(&zip[end - 108..end - 104], &[0x5a, 0x48, 104, 0]);
            let old = Sha256::digest(&bytes);
            let slot = zip[end - 104..end]
                .chunks_exact_mut(52)
                .find(|s| s[16..48] == old[..])
                .expect("matching checkpoint");
            slot[8..16].copy_from_slice(&(out.len() as u64).to_le_bytes());
            slot[16..48].copy_from_slice(&Sha256::digest(&out));
            let crc = crc32fast::hash(&slot[..48]);
            slot[48..].copy_from_slice(&crc.to_le_bytes());
            fs::write(work, zip).unwrap();
        }
    }
    fs::write(journal, out).unwrap();
}

#[derive(Debug, PartialEq, Eq)]
pub enum Node {
    Dir {
        mode: Option<u32>,
    },
    File {
        sha256: Vec<u8>,
        mode: Option<u32>,
        mtime: u64,
    },
    Link(PathBuf),
    Other,
}

/// Every item under `root` by relative path: each file's SHA-256, mode and
/// modification time in whole seconds (what ZIP keeps), each folder's mode
/// and each link's target.
pub fn manifest(root: &Path) -> BTreeMap<String, Node> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Node>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let m = fs::symlink_metadata(&p).unwrap();
            let node = if m.is_symlink() {
                Node::Link(fs::read_link(&p).unwrap())
            } else if m.is_dir() {
                walk(root, &p, out);
                Node::Dir { mode: mode(&m) }
            } else if !m.is_file() {
                // A pipe: reading it would wait for a writer.
                Node::Other
            } else {
                Node::File {
                    sha256: {
                        use sha2::Digest;
                        sha2::Sha256::digest(fs::read(&p).unwrap()).to_vec()
                    },
                    mode: mode(&m),
                    mtime: m
                        .modified()
                        .unwrap()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                }
            };
            out.insert(rel, node);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[cfg(unix)]
pub fn mode(m: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
pub fn mode(_m: &fs::Metadata) -> Option<u32> {
    None
}

pub fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

/// A folder with compressible and incompressible files, an empty file,
/// empty folders, deep paths, names outside ASCII, odd modes and old times.
pub fn sample(root: &Path) -> PathBuf {
    let src = root.join("site");
    let files: [(&str, Vec<u8>); 8] = [
        ("index.html", b"<p>hello</p>\n".repeat(20_000)),
        ("media/noise.bin", noise(1_500_000, 7)),
        ("media/small.bin", noise(3_000, 8)),
        ("empty.txt", Vec::new()),
        ("naïve résumé/日本語.txt", "unicode names survive\n".into()),
        ("emoji 🎉/Ünïcödé ñame.md", b"# title\n".to_vec()),
        ("deep/a/b/c/d/e/f/leaf.txt", b"leaf".to_vec()),
        ("scripts/run.sh", b"#!/bin/sh\necho hi\n".to_vec()),
    ];
    for (i, (name, data)) in files.iter().enumerate() {
        let p = src.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        set_mtime(&p, 1_000_000_000 + i as u64 * 86_400 * 31);
    }
    fs::create_dir_all(src.join("empty folder")).unwrap();
    fs::create_dir_all(src.join("deep/also empty/inner")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let set = |p: &str, m| fs::set_permissions(src.join(p), fs::Permissions::from_mode(m));
        set("scripts/run.sh", 0o755).unwrap();
        set("media/small.bin", 0o600).unwrap();
        set("empty folder", 0o700).unwrap();
        std::os::unix::fs::symlink("../index.html", src.join("scripts/index-link")).unwrap();
        std::os::unix::fs::symlink("deep/a", src.join("folder-link")).unwrap();
    }
    src
}

/// 7-Zip's command, where it is installed.
pub fn seven_zip() -> Option<&'static str> {
    ["7zz", "7z"].into_iter().find(|c| {
        std::process::Command::new(c)
            .arg("i")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

pub fn hatchzip(args: &[&str], env: &[(&str, &str)]) -> Output {
    command(args, env).output().unwrap()
}

/// [`hatchzip`] with `input` on its standard input.
pub fn hatchzip_input(args: &[&str], env: &[(&str, &str)], input: &str) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = command(args, env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A run that exits before reading closes the pipe; that is its answer.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn command(args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
    cmd.args(args);
    cmd.env("HATCHZIP_STATE_DIR", state_dir());
    // `check` searches a large 7z block for one second at most. No test may
    // depend on a clock, so here the search ends after a number of reads
    // instead: more than any fixture takes, unless a test sets its own.
    cmd.env("HATCHZIP_RESTART_READS", "4000000000");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

pub fn extract(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    hatchzip(&["extract", a, "-o", o, "--keep-free", "0", "--yes"], env)
}

/// Whether the run was stopped by `std::process::abort`, as the crash knobs
/// stop it: by a signal on Unix, and on Windows with the status
/// `__fastfail` gives, STATUS_STACK_BUFFER_OVERRUN.
pub fn aborted(out: &Output) -> bool {
    match out.status.code() {
        None => true,
        Some(code) => code as u32 == 0xC000_0409,
    }
}

/// What `cleanup` says of the one archive in `dir`: `identical`, or the
/// reason it was skipped, or its status.
pub fn cleanup_verdict(dir: &Path) -> String {
    let out = hatchzip(&["cleanup", dir.to_str().unwrap(), "--json"], &[]);
    assert_ok(&out);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let all = v["archives"].as_array().unwrap();
    assert_eq!(all.len(), 1, "{v}");
    let one = &all[0];
    assert_eq!(one["removable"], one["status"] == "identical", "{one}");
    let said = one["reason"].as_str().or(one["status"].as_str());
    said.unwrap().to_string()
}

/// Checks what was said of each case against what should have been, and
/// names every case that is wrong rather than the first.
#[track_caller]
pub fn assert_verdicts(cases: &[(String, String, &str)]) {
    let wrong: Vec<_> = cases
        .iter()
        .filter(|(_, said, right)| said != right)
        .map(|(case, said, right)| format!("{case}: {said}, not {right}"))
        .collect();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

pub fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "hatchzip failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

pub fn assert_json_listing(input: &Path, expected_archive_path: &Path) {
    let run = hatchzip(&["list", input.to_str().unwrap(), "--json"], &[]);
    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON: {e}\nstdout:\n{}",
            String::from_utf8_lossy(&run.stdout)
        )
    });

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];

    assert_eq!(
        result["archive_path"],
        expected_archive_path.to_string_lossy().to_string()
    );
    assert_eq!(result["state"], "fresh");
    assert!(result["format"].as_str().is_some());
    assert!(result["archive_size_bytes"].as_u64().is_some());
    assert!(
        result["remaining_uncompressed_size_bytes"]
            .as_u64()
            .is_some()
    );
    assert!(result["error"].is_null());

    let entries = result["entries"].as_array().unwrap();

    assert_eq!(result["entry_count"].as_u64(), Some(entries.len() as u64));

    for entry in entries {
        assert!(entry["path"].as_str().is_some());
        assert!(entry["kind"].as_str().is_some());
        assert!(entry["size_bytes"].as_u64().is_some());
        assert!(entry["encrypted"].is_boolean());
        assert!(entry.get("mode").is_some());
        assert!(entry.get("modified_at").is_some());
        assert!(entry.get("hard_link_target").is_some());
    }
}

pub fn assert_tree(out: &Path, files: &Files) {
    for (name, data) in files {
        let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(got == *data, "{name} differs from the archive");
    }
    assert!(out.join(EMPTY_DIR).is_dir(), "{EMPTY_DIR} is missing");
    let mut stray = Vec::new();
    for entry in walk(out) {
        let rel = entry
            .strip_prefix(out)
            .unwrap()
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if entry.is_file() && !files.contains_key(&rel) {
            stray.push(rel);
        }
    }
    assert!(stray.is_empty(), "unexpected files left behind: {stray:?}");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() && !p.is_symlink() {
            all.extend(walk(&p));
        }
        all.push(p);
    }
    all
}

pub fn side_files(archive: &Path) -> [PathBuf; 2] {
    let s = archive.as_os_str().to_string_lossy();
    [
        PathBuf::from(format!("{s}.hatchzip")),
        PathBuf::from(format!("{s}.hatchzip-tail")),
    ]
}

/// The saved folder entries, written only when the archive has some.
pub fn folders_file(archive: &Path) -> PathBuf {
    PathBuf::from(format!("{}.hatchzip-folders", archive.display()))
}

pub fn assert_consumed(archive: &Path) {
    assert!(!archive.exists(), "the archive should be gone");
    for p in side_files(archive)
        .into_iter()
        .chain([folders_file(archive)])
    {
        assert!(!p.exists(), "{} should be cleaned up", p.display());
    }
}

/// Kills a run at both crash points after `after` commits, resumes it, and
/// checks the result. `build` makes a fresh archive in the given folder and
/// returns the path to pass to `extract`.
pub fn crash_and_resume(build: impl Fn(&Path) -> PathBuf, files: &Files, afters: &[u32]) {
    for point in ["after-extract", "after-journal"] {
        for after in afters {
            let tmp = tempfile::TempDir::new().unwrap();
            let archive = build(tmp.path());
            let out = tmp.path().join("out");
            let after = after.to_string();

            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ],
            );
            assert!(
                !crashed.status.success(),
                "{point}#{after} should have crashed"
            );
            for p in side_files(&archive) {
                assert!(p.exists(), "{point}#{after}: {} is missing", p.display());
            }

            assert_ok(&extract(&archive, &out, &[]));
            assert_tree(&out, files);
            assert_consumed(&archive);
        }
    }
}

/// A ZIP of `files` and the `EMPTY_DIR` entry at `<dir>/<name>`, cycling
/// through stored, deflate and bzip2.
pub fn zip_of(dir: &Path, name: &str, files: &Files) -> PathBuf {
    use std::io::Write;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    let methods = [
        CompressionMethod::Stored,
        CompressionMethod::Deflated,
        CompressionMethod::Bzip2,
    ];
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (i, (n, data)) in files.iter().enumerate() {
        let opts = SimpleFileOptions::default().compression_method(methods[i % methods.len()]);
        w.start_file(n, opts).unwrap();
        w.write_all(data).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, w.finish().unwrap().into_inner()).unwrap();
    path
}

/// A ZIP of `files` with every entry stored, so the byte layout is exactly
/// the sizes written. Used where a test needs to know where a cut lands.
pub fn zip_of_stored(dir: &Path, name: &str, files: &Files) -> PathBuf {
    use std::io::Write;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (n, data) in files {
        w.start_file(
            n,
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        w.write_all(data).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, w.finish().unwrap().into_inner()).unwrap();
    path
}

/// A 7z at `<dir>/<name>`. Solid ones get three blocks, so there is
/// something to commit between them.
pub fn sevenz_of(dir: &Path, name: &str, files: &Files, solid: bool) -> PathBuf {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

    let path = dir.join(name);
    let mut w = ArchiveWriter::create(&path).unwrap();
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    let all: Vec<_> = files.iter().collect();
    if solid {
        for chunk in all.chunks(all.len().div_ceil(3)) {
            let entries = chunk
                .iter()
                .map(|(n, _)| ArchiveEntry::new_file(n))
                .collect();
            let readers = chunk
                .iter()
                .map(|(_, d)| SourceReader::new(std::io::Cursor::new(d.to_vec())))
                .collect();
            w.push_archive_entries(entries, readers).unwrap();
        }
    } else {
        for (n, data) in all {
            w.push_archive_entry(ArchiveEntry::new_file(n), Some(data.as_slice()))
                .unwrap();
        }
    }
    w.finish().unwrap();
    path
}

pub fn tar_bytes_of(files: &Files) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_size(0);
    b.append_data(&mut dir, EMPTY_DIR, std::io::empty())
        .unwrap();
    for (n, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        b.append_data(&mut h, n, data.as_slice()).unwrap();
    }
    b.into_inner().unwrap()
}

/// [`tar_bytes_of`] behind a label, as `tar --label=backup` writes it: a
/// header of type `V` with a name and a time, and every other field blank,
/// the size and the magic too.
pub fn labelled_tar_of(files: &Files) -> Vec<u8> {
    let mut h = tar::Header::new_gnu();
    h.as_mut_bytes().fill(0);
    h.set_path("backup").unwrap();
    h.set_entry_type(tar::EntryType::new(b'V'));
    h.set_mtime(1_700_000_000);
    h.set_cksum();
    [h.as_bytes().to_vec(), tar_bytes_of(files)].concat()
}

/// A tar with a file, then an entry of `kind` whose header gives it `size`
/// bytes that are not there, as some writers do for a hard link, then the
/// files returned with it. It is filled with zeros to a whole 10 KiB record,
/// as tar does, so skipping 8,000 bytes from the link ends in those zeros.
pub fn tar_with_sized(kind: tar::EntryType, size: u64) -> (Vec<u8>, Files) {
    let mut files = Files::from([("a.bin".to_string(), noise(8_000, 1))]);
    let mut b = tar::Builder::new(Vec::new());
    let add = |b: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8]| {
        let mut h = tar::Header::new_ustar();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, name, data).unwrap();
    };
    add(&mut b, "a.bin", &files["a.bin"]);
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(kind);
    h.set_mode(0o755);
    h.set_size(size);
    b.append_link(&mut h, "sized", "a.bin").unwrap();
    for i in 0..4 {
        let (name, data) = (format!("after{i}.bin"), noise(700, 10 + i));
        add(&mut b, &name, &data);
        files.insert(name, data);
    }
    let mut bytes = b.into_inner().unwrap();
    bytes.resize(bytes.len().next_multiple_of(10_240), 0);
    (bytes, files)
}

pub fn tar_of(dir: &Path, name: &str, files: &Files) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, tar_bytes_of(files)).unwrap();
    path
}

pub fn targz_of(dir: &Path, name: &str, files: &Files) -> PathBuf {
    use std::io::Write;

    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(&tar_bytes_of(files)).unwrap();
    let path = dir.join(name);
    fs::write(&path, e.finish().unwrap()).unwrap();
    path
}

/// In two frames, since a single frame can't be extracted in place.
pub fn tarzst_of(dir: &Path, name: &str, files: &Files) -> PathBuf {
    use std::io::Write;

    let tar = tar_bytes_of(files);
    let half = tar.len() / 2 / 512 * 512;
    let mut out = Vec::new();
    for part in [&tar[..half], &tar[half..]] {
        let mut e = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        e.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
            .unwrap();
        e.write_all(part).unwrap();
        out.extend_from_slice(&e.finish().unwrap());
    }
    let path = dir.join(name);
    fs::write(&path, out).unwrap();
    path
}

/// In blocks small enough to make several of a tiny tree, since a single one
/// can't be extracted in place. A block is never smaller than the dictionary.
pub fn tarxz_of(dir: &Path, name: &str, files: &Files) -> PathBuf {
    use std::io::Write;
    use std::num::NonZeroU64;

    use lzma_rust2::{XzOptions, XzWriter};

    let mut opts = XzOptions::with_preset(0);
    opts.lzma_options.dict_size = 4096;
    opts.set_block_size(NonZeroU64::new(4096));
    let mut w = XzWriter::new(Vec::new(), opts).unwrap();
    w.write_all(&tar_bytes_of(files)).unwrap();
    let path = dir.join(name);
    fs::write(&path, w.finish().unwrap()).unwrap();
    path
}

/// Replaces `archive` with `parts` volumes next to it and returns the first.
pub fn split_up(archive: &Path, parts: usize) -> PathBuf {
    let bytes = fs::read(archive).unwrap();
    fs::remove_file(archive).unwrap();
    split(&bytes, archive, parts).remove(0)
}

/// Every volume of the archive `first` names, as it is now.
pub fn snapshot(first: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let name = first.to_string_lossy();
    if name.ends_with(".z01") || name.ends_with(".Z01") {
        return split_zip_snapshot(first);
    }
    let Some(base) = name.strip_suffix(".001") else {
        return vec![(first.to_path_buf(), fs::read(first).unwrap())];
    };
    (1..)
        .map(|i| PathBuf::from(format!("{base}.{i:03}")))
        .take_while(|p| p.exists())
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

/// Every volume is byte for byte what `before` recorded.
pub fn assert_unchanged(before: &[(PathBuf, Vec<u8>)]) {
    for (p, bytes) in before {
        let now = fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert!(now == *bytes, "{} changed", p.display());
    }
}

/// The two snapshot files a point inside an xz block keeps its decoder
/// state in.
pub fn state_files(archive: &Path) -> [PathBuf; 2] {
    let s = archive.as_os_str().to_string_lossy();
    [
        PathBuf::from(format!("{s}.hatchzip-state-0")),
        PathBuf::from(format!("{s}.hatchzip-state-1")),
    ]
}

pub fn assert_no_side_files(archive: &Path) {
    for p in side_files(archive)
        .into_iter()
        .chain([folders_file(archive)])
        .chain(state_files(archive))
    {
        assert!(!p.exists(), "{} should be cleaned up", p.display());
    }
}

/// Cuts `bytes` into `parts` volumes named `<base>.001`, `<base>.002`, ...
pub fn split(bytes: &[u8], base: &Path, parts: usize) -> Vec<PathBuf> {
    let size = bytes.len().div_ceil(parts);
    bytes
        .chunks(size)
        .enumerate()
        .map(|(i, chunk)| {
            let mut name = base.as_os_str().to_owned();
            name.push(format!(".{:03}", i + 1));
            let p = PathBuf::from(name);
            fs::write(&p, chunk).unwrap();
            p
        })
        .collect()
}

/// How [`split_zip_segments`] cuts a ZIP into a native split ZIP.
#[derive(Clone, Copy, Debug)]
pub struct Split {
    /// Bytes per segment; the last one takes what is left, and always holds
    /// the whole end record.
    pub size: usize,
    /// What the first segment starts with: the split marker `PK\x07\x08`
    /// that `zip -s` writes, `PK00`, or nothing.
    pub marker: &'static [u8],
    /// Every record's offset and disk only in its ZIP64 extra field, and
    /// ZIP64 end records with every 16- and 32-bit value saturated.
    pub zip64: bool,
    /// A new segment at every local header and at the central directory,
    /// instead of every `size` bytes, so every cut lands on a boundary.
    pub at_headers: bool,
    /// `GAME.Z01`, ..., `GAME.ZIP`.
    pub upper: bool,
}

impl Default for Split {
    fn default() -> Self {
        Self {
            size: 200_000,
            marker: b"PK\x07\x08",
            zip64: false,
            at_headers: false,
            upper: false,
        }
    }
}

/// The segments of a native split ZIP holding what `zip`, a ZIP that is one
/// file without a comment or ZIP64 records, holds: `.z01`, `.z02`, ..., and
/// the `.zip` last, as `zip -s` writes them. Every offset in the index
/// becomes a disk and an offset from the start of that segment file, the
/// marker included, and entries, local headers and the central directory
/// run across segment boundaries wherever the cuts fall.
pub fn split_zip_segments(zip: &[u8], s: &Split) -> Vec<Vec<u8>> {
    let u16_at = |b: &[u8], i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let eocd = zip.len() - 22;
    assert_eq!(u32_at(zip, eocd), 0x0605_4b50, "a ZIP without a comment");
    let (count, cd_len, cd_at) = (
        u16_at(zip, eocd + 10),
        u32_at(zip, eocd + 12),
        u32_at(zip, eocd + 16),
    );
    let shift = s.marker.len();
    let mut joined = s.marker.to_vec();
    joined.extend_from_slice(&zip[..cd_at]);
    let mut records = Vec::new();
    let mut at = cd_at;
    for _ in 0..count {
        let len = 46 + u16_at(zip, at + 28) + u16_at(zip, at + 30) + u16_at(zip, at + 32);
        records.push((zip[at..at + len].to_vec(), u32_at(zip, at + 42) + shift));
        at += len;
    }
    assert_eq!(at, cd_at + cd_len);
    let grow = if s.zip64 { 16 } else { 0 };
    let cd_size: usize = records.iter().map(|(r, _)| r.len() + grow).sum();
    let cd_start = joined.len();
    let total = cd_start + cd_size + if s.zip64 { 56 + 20 } else { 0 } + 22;
    let starts: Vec<usize> = if s.at_headers {
        let mut v: Vec<usize> = records.iter().map(|(_, h)| *h).collect();
        v.push(cd_start);
        v.sort_unstable();
        v[0] = 0;
        v.dedup();
        v
    } else {
        (0..)
            .map(|i| i * s.size)
            .take_while(|&p| p + 22 <= total)
            .collect()
    };
    let place = |p: usize| {
        let d = starts.partition_point(|&x| x <= p) - 1;
        (d, p - starts[d])
    };
    for (record, header) in &records {
        let (disk, off) = place(*header);
        let mut r = record.clone();
        if s.zip64 {
            r[34..36].copy_from_slice(&0xFFFFu16.to_le_bytes());
            r[42..46].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            let name_end = 46 + u16_at(&r, 28);
            let extra = u16_at(&r, 30) + 16;
            r[30..32].copy_from_slice(&(extra as u16).to_le_bytes());
            let mut field = vec![1, 0, 12, 0];
            field.extend((off as u64).to_le_bytes());
            field.extend((disk as u32).to_le_bytes());
            r.splice(name_end..name_end, field);
        } else {
            r[34..36].copy_from_slice(&(disk as u16).to_le_bytes());
            r[42..46].copy_from_slice(&(off as u32).to_le_bytes());
        }
        joined.extend(r);
    }
    let (cd_disk, cd_off) = place(cd_start);
    let last = starts.len() - 1;
    if s.zip64 {
        let (rec_disk, rec_off) = place(joined.len());
        joined.extend(0x0606_4b50u32.to_le_bytes());
        joined.extend(44u64.to_le_bytes());
        joined.extend(45u16.to_le_bytes());
        joined.extend(45u16.to_le_bytes());
        joined.extend((last as u32).to_le_bytes());
        joined.extend((cd_disk as u32).to_le_bytes());
        joined.extend((count as u64).to_le_bytes());
        joined.extend((count as u64).to_le_bytes());
        joined.extend((cd_size as u64).to_le_bytes());
        joined.extend((cd_off as u64).to_le_bytes());
        joined.extend(0x0706_4b50u32.to_le_bytes());
        joined.extend((rec_disk as u32).to_le_bytes());
        joined.extend((rec_off as u64).to_le_bytes());
        joined.extend((last as u32 + 1).to_le_bytes());
        joined.extend(0x0605_4b50u32.to_le_bytes());
        for _ in 0..4 {
            joined.extend(0xFFFFu16.to_le_bytes());
        }
        joined.extend(0xFFFF_FFFFu32.to_le_bytes());
        joined.extend(0xFFFF_FFFFu32.to_le_bytes());
    } else {
        joined.extend(0x0605_4b50u32.to_le_bytes());
        joined.extend((last as u16).to_le_bytes());
        joined.extend((cd_disk as u16).to_le_bytes());
        joined.extend((count as u16).to_le_bytes());
        joined.extend((count as u16).to_le_bytes());
        joined.extend((cd_size as u32).to_le_bytes());
        joined.extend((cd_off as u32).to_le_bytes());
    }
    joined.extend(0u16.to_le_bytes());
    assert_eq!(joined.len(), total);
    starts
        .iter()
        .enumerate()
        .map(|(i, &a)| joined[a..starts.get(i + 1).copied().unwrap_or(total)].to_vec())
        .collect()
}

/// The name of segment `i` of `n` of the split ZIP `<dir>/<stem>`.
pub fn split_zip_name(dir: &Path, stem: &str, i: usize, n: usize, upper: bool) -> PathBuf {
    let ext = if i + 1 == n {
        "zip".to_string()
    } else {
        format!("z{:02}", i + 1)
    };
    let ext = if upper { ext.to_uppercase() } else { ext };
    dir.join(format!("{stem}.{ext}"))
}

/// Writes `segments` as the split ZIP `<dir>/<stem>.z01`, ..., `.zip`, and
/// returns the `.z01`.
pub fn write_split_zip(dir: &Path, stem: &str, segments: &[Vec<u8>], upper: bool) -> PathBuf {
    let n = segments.len();
    assert!(n > 1, "a split ZIP needs two segments or more");
    for (i, seg) in segments.iter().enumerate() {
        fs::write(split_zip_name(dir, stem, i, n, upper), seg).unwrap();
    }
    split_zip_name(dir, stem, 0, n, upper)
}

/// A native split ZIP of `files` and `EMPTY_DIR`, as [`zip_of`] makes it,
/// at `<dir>/game.z01`, ..., `game.zip`. Returns the `.z01`.
pub fn split_zip_of(dir: &Path, files: &Files, s: &Split) -> PathBuf {
    let whole = zip_of(dir, "whole.zip", files);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    write_split_zip(dir, "game", &split_zip_segments(&bytes, s), s.upper)
}

/// Every segment of the split ZIP whose `.z01` is `first` that is there now:
/// `.z01` upwards until one is missing, then the `.zip`.
pub fn split_zip_parts(first: &Path) -> Vec<PathBuf> {
    let name = first.file_name().unwrap().to_str().unwrap();
    let upper = name.ends_with(".Z01");
    let stem = &name[..name.len() - 4];
    let dir = first.parent().unwrap();
    let ext = |e: String| if upper { e.to_uppercase() } else { e };
    let mut parts: Vec<PathBuf> = (1..)
        .map(|i| dir.join(format!("{stem}.{}", ext(format!("z{i:02}")))))
        .take_while(|p| p.exists())
        .collect();
    let last = dir.join(format!("{stem}.{}", ext("zip".into())));
    if last.exists() {
        parts.push(last);
    }
    parts
}

/// Every segment of the split ZIP `first` starts, as it is now.
pub fn split_zip_snapshot(first: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    split_zip_parts(first)
        .into_iter()
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}
