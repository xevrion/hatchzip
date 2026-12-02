//! `hatchzip pack`: a folder into a ZIP that extracts back in place to the
//! same tree, byte for byte, and refusals that write nothing.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use common::{assert_ok, extract, hatchzip, noise};

#[derive(Debug, PartialEq, Eq)]
enum Node {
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
fn manifest(root: &Path) -> BTreeMap<String, Node> {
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
                    sha256: Sha256::digest(fs::read(&p).unwrap()).to_vec(),
                    mode: mode(&m),
                    mtime: m
                        .modified()
                        .unwrap()
                        .duration_since(UNIX_EPOCH)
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
fn mode(m: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode(_m: &fs::Metadata) -> Option<u32> {
    None
}

fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// A folder with compressible and incompressible files, an empty file,
/// empty folders, deep paths, names outside ASCII, odd modes and old times.
fn sample(root: &Path) -> PathBuf {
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

/// Phase 1 only keeps the source, and says so on every run.
fn pack(args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut all = vec!["pack", "--keep-source"];
    all.extend_from_slice(args);
    hatchzip(&all, env)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Pack, extract in place, compare. The archive is gone afterwards and the
/// source untouched; its bytes are returned for a closer look.
fn round_trip(extra: &[&str], env: &[(&str, &str)]) -> Vec<u8> {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = manifest(&src);
    let archive = tmp.path().join("site.zip");
    let mut args = vec![s(&src), "-o", s(&archive)];
    args.extend_from_slice(extra);
    assert_ok(&pack(&args, env));
    assert_eq!(manifest(&src), before, "the source changed");

    // Every entry decodes through a reader that is not HatchZip's writer.
    let bytes = fs::read(&archive).unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    for i in 0..zip.len() {
        let mut data = Vec::new();
        zip.by_index(i).unwrap().read_to_end(&mut data).unwrap();
    }

    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert!(!archive.exists(), "extraction in place removes the archive");
    assert_eq!(manifest(&back), before, "the round trip changed the tree");
    bytes
}

#[test]
fn deflate_round_trip_is_byte_identical() {
    round_trip(&[], &[]);
}

#[test]
fn stored_round_trip_is_byte_identical() {
    let bytes = round_trip(&["--store"], &[]);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    for i in 0..zip.len() {
        assert_eq!(
            zip.by_index_raw(i).unwrap().compression(),
            zip::CompressionMethod::Stored
        );
    }
}

#[test]
fn level_nine_round_trip_is_byte_identical() {
    round_trip(&["--level", "9"], &[]);
}

/// ZIP64 records and fields on every entry, forced by a debug knob, still
/// extract back in place to the same tree.
#[test]
fn forced_zip64_round_trip_is_byte_identical() {
    for method in [&[][..], &["--store"][..]] {
        let bytes = round_trip(method, &[("HATCHZIP_PACK_ZIP64", "1")]);
        // The ZIP64 end of central directory record and its locator.
        assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x06]));
        assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x07]));
    }
}

/// A real file past 4 GiB: about 4.3 GB written and read twice, so run it
/// by hand with `--ignored`.
#[test]
#[ignore]
fn a_file_over_4_gib_round_trips() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("big");
    fs::create_dir_all(&src).unwrap();
    let f = fs::File::create(src.join("zeros.bin")).unwrap();
    f.set_len((4u64 << 30) + 12_345).unwrap();
    drop(f);
    let before = manifest(&src);
    let archive = tmp.path().join("big.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive), "--level", "1"], &[]));
    fs::remove_dir_all(&src).unwrap();
    assert_ok(&extract(&archive, &src, &[]));
    assert_eq!(manifest(&src), before);
}

#[test]
fn an_empty_folder_packs_and_comes_back() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("nothing");
    fs::create_dir_all(src.join("only/empty/folders")).unwrap();
    let before = manifest(&src);
    let archive = tmp.path().join("nothing.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive)], &[]));
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
}

/// Without `-o`, the archive is the folder's name plus `.zip`, next to it.
#[test]
fn the_default_archive_sits_next_to_the_folder() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    assert_ok(&pack(&[s(&src)], &[]));
    assert!(tmp.path().join("site.zip").is_file());
}

/// Everything in a directory, by name, to show a run wrote nothing.
fn listing(dir: &Path) -> BTreeMap<String, Node> {
    manifest(dir)
}

#[test]
fn check_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = listing(tmp.path());
    let archive = tmp.path().join("site.zip");
    let out = pack(&[s(&src), "-o", s(&archive), "--check"], &[]);
    assert_ok(&out);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("required at most"), "{text}");
    assert!(text.contains("Nothing was written"), "{text}");
    assert_eq!(listing(tmp.path()), before);

    // Too little room: exit status 3, still nothing written.
    let out = pack(
        &[s(&src), "-o", s(&archive), "--check"],
        &[("HATCHZIP_FREE", "1000")],
    );
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(listing(tmp.path()), before);
}

/// Each refusal leaves the folder and its surroundings exactly as they were.
fn assert_refused(tmp: &Path, args: &[&str], env: &[(&str, &str)], says: &str) {
    let before = listing(tmp);
    let out = pack(args, env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "should be refused: {args:?}");
    assert!(err.contains(says), "expected '{says}' in:\n{err}");
    assert_eq!(listing(tmp), before, "a refusal wrote something");
}

#[test]
fn an_archive_inside_the_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let inside = src.join("deep/site.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&inside)],
        &[],
        "inside the folder being packed",
    );
    // Reached through `..`, the same folder.
    let sneaky = src.join("deep/../site.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&sneaky)],
        &[],
        "inside the folder being packed",
    );
}

#[test]
fn an_existing_archive_is_never_overwritten() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let archive = tmp.path().join("site.zip");
    fs::write(&archive, b"someone's file").unwrap();
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&archive)],
        &[],
        "already exists",
    );
    assert_eq!(fs::read(&archive).unwrap(), b"someone's file");
}

#[test]
fn the_home_folder_and_system_folders_are_refused() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join("docs")).unwrap();
    fs::write(home.join("docs/a.txt"), b"a").unwrap();
    let archive = tmp.path().join("home.zip");
    let env = [("HOME", s(&home)), ("USERPROFILE", s(&home))];
    assert_refused(
        tmp.path(),
        &[s(&home), "-o", s(&archive)],
        &env,
        "home folder",
    );
    // Holding the home folder is the same.
    let outer = TempDir::new().unwrap();
    let all = outer.path().join("all.zip");
    let out = pack(&[s(tmp.path()), "-o", s(&all)], &env);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds"));
    assert!(!all.exists());
    // A folder inside it is fine.
    assert_ok(&pack(
        &[s(&home.join("docs")), "-o", s(&archive), "--check"],
        &env,
    ));

    #[cfg(unix)]
    for system in ["/", "/usr"] {
        let out = pack(&[system, "-o", s(&archive), "--check"], &[]);
        assert!(!out.status.success(), "{system} should be refused");
        assert!(!archive.exists());
    }
}

#[test]
fn names_extraction_would_refuse_are_refused() {
    for name in ["old.zip.hatchzip", "x.hatchzip-part", "y.zip.hatchzip-pack"] {
        let tmp = TempDir::new().unwrap();
        let src = sample(tmp.path());
        fs::write(src.join("deep").join(name), b"x").unwrap();
        assert_refused(
            tmp.path(),
            &[s(&src), "-o", s(&tmp.path().join("site.zip"))],
            &[],
            name,
        );
    }
}

/// Links out of the folder are stored as they are and listed, never
/// followed, and come back as the same links. An absolute link to a path
/// inside the folder is not listed as outside.
#[cfg(unix)]
#[test]
fn links_out_of_the_folder_are_stored_and_listed() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let secret = tmp.path().join("secret.txt");
    fs::write(&secret, b"not in the folder").unwrap();
    std::os::unix::fs::symlink(&secret, src.join("absolute")).unwrap();
    std::os::unix::fs::symlink("../../secret.txt", src.join("deep/relative")).unwrap();
    let canonical = fs::canonicalize(&src).unwrap();
    std::os::unix::fs::symlink(canonical.join("index.html"), src.join("absolute-inside")).unwrap();
    let before = manifest(&src);
    let archive = tmp.path().join("site.zip");
    let out = pack(&[s(&src), "-o", s(&archive)], &[]);
    assert_ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("2 symbolic links point outside"), "{err}");
    assert!(err.contains("absolute ->"), "{err}");
    assert!(err.contains("deep/relative ->"), "{err}");
    assert!(!err.contains("absolute-inside"), "{err}");
    let mut zip = zip::ZipArchive::new(fs::File::open(&archive).unwrap()).unwrap();
    for name in ["absolute", "deep/relative", "absolute-inside"] {
        assert!(zip.by_name(name).unwrap().is_symlink(), "{name}");
    }
    for i in 0..zip.len() {
        let mut data = Vec::new();
        zip.by_index(i).unwrap().read_to_end(&mut data).unwrap();
        assert!(data != b"not in the folder", "a link was followed");
    }
    drop(zip);
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
}

/// Names that are fine here but that HatchZip's reader would take apart
/// (a backslash is a separator to it, a colon a drive) are refused, since
/// the archive would not come back to the same tree.
#[cfg(unix)]
#[test]
fn names_that_would_come_back_different_are_refused() {
    for name in ["..\\evil.txt", "a\\b.txt", "x:y.txt", "c:z.txt"] {
        let tmp = TempDir::new().unwrap();
        let src = sample(tmp.path());
        fs::write(src.join("deep").join(name), b"x").unwrap();
        let archive = tmp.path().join("site.zip");
        assert_refused(tmp.path(), &[s(&src), "-o", s(&archive)], &[], name);
        assert!(!archive.exists(), "{name}");
    }
}

/// A junction is not followed and not taken for a link: it is refused, as
/// a mounted drive would be.
#[cfg(windows)]
#[test]
fn junctions_are_refused() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let target = tmp.path().join("elsewhere");
    fs::create_dir_all(&target).unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(src.join("junction"))
        .arg(&target)
        .status()
        .unwrap();
    assert!(made.success());
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&tmp.path().join("site.zip"))],
        &[],
        "junction",
    );
}

/// Without --keep-source nothing is written: removing sources is not in
/// this release, and plain `pack` is kept for it.
#[test]
fn pack_needs_keep_source() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = listing(tmp.path());
    let archive = tmp.path().join("site.zip");
    for extra in [&[][..], &["--check"][..]] {
        let mut args = vec!["pack", s(&src), "-o", s(&archive)];
        args.extend_from_slice(extra);
        let out = hatchzip(&args, &[]);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--keep-source"), "{err}");
        assert_eq!(listing(tmp.path()), before);
    }
}

/// A file at the temporary name that is not a ZIP pack started is not
/// removed: it may be someone's.
#[test]
fn a_foreign_file_at_the_temporary_name_is_kept() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let temp = tmp.path().join("site.zip.hatchzip-pack-part");
    fs::write(&temp, b"someone's notes").unwrap();
    let archive = tmp.path().join("site.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&archive)],
        &[],
        "is not an archive HatchZip was writing",
    );
    assert_eq!(fs::read(&temp).unwrap(), b"someone's notes");
}

/// 65,536 entries need the ZIP64 end records by count alone, with nothing
/// forcing them; the zip crate and HatchZip's `test` both read the result.
/// Extracting them back would take minutes on macOS, which flushes each
/// file on its own; pack already read the index back as extraction does.
#[test]
fn zip64_by_entry_count_reads_back() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("many");
    for d in 0..64 {
        let dir = src.join(format!("d{d:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..1024 {
            fs::write(dir.join(format!("{f:04}")), b"").unwrap();
        }
    }
    let before = manifest(&src);
    let archive = tmp.path().join("many.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive), "--store"], &[]));
    let bytes = fs::read(&archive).unwrap();
    assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x06]));
    let zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    assert_eq!(zip.len(), 64 + 64 * 1024);
    drop(zip);
    assert_ok(&hatchzip(&["test", s(&archive)], &[]));
    assert_eq!(manifest(&src), before);
}

#[cfg(unix)]
#[test]
fn pipes_are_refused() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let made = std::process::Command::new("mkfifo")
        .arg(src.join("deep/pipe"))
        .status()
        .unwrap();
    assert!(made.success());
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&tmp.path().join("site.zip"))],
        &[],
        "pipe",
    );
}

/// A crash mid-write leaves no archive under its name, only the temporary
/// file, which the next run removes before packing again.
#[test]
fn a_crash_never_leaves_a_partial_archive() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = manifest(&src);
    let archive = tmp.path().join("site.zip");
    let temp = tmp.path().join("site.zip.hatchzip-pack-part");
    let out = pack(
        &[s(&src), "-o", s(&archive)],
        &[("HATCHZIP_PACK_CRASH_AFTER", "5")],
    );
    assert!(!out.status.success(), "the knob should have crashed it");
    assert!(!archive.exists(), "a partial archive has the final name");
    assert!(temp.is_file());
    assert_eq!(manifest(&src), before);

    let out = pack(&[s(&src), "-o", s(&archive)], &[]);
    assert_ok(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("earlier run"));
    assert!(!temp.exists());
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
}

/// Modification times come back to the second, including before 1980,
/// where the MS-DOS time can't go.
#[test]
fn old_times_survive() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("old");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("1975.txt"), b"x").unwrap();
    set_mtime(&src.join("1975.txt"), 170_000_000);
    let archive = tmp.path().join("old.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive)], &[]));
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    let got = fs::metadata(back.join("1975.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        got,
        SystemTime::UNIX_EPOCH + Duration::from_secs(170_000_000)
    );
}
