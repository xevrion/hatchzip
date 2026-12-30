//! `cleanup`: an archive counts as extracted only when every byte in it was
//! compared with a file that is still there, and looking changes nothing.

mod common;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use common::*;
use serde_json::Value;
use tempfile::TempDir;
use zip::write::{SimpleFileOptions, ZipWriter};

/// A download that finished long ago.
const OLD: u64 = 1_700_000_000;

fn small() -> Files {
    let mut files = Files::new();
    files.insert("game/data/big.pak".into(), noise(300_000, 1));
    files.insert("game/readme.txt".into(), b"read me\n".repeat(500));
    files.insert("game/empty.txt".into(), Vec::new());
    files.insert("game/naïve.txt".into(), b"unicode\n".to_vec());
    files
}

fn put(dir: &Path, files: &Files) {
    fs::create_dir_all(dir.join(EMPTY_DIR)).unwrap();
    for (name, data) in files {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
}

fn age(dir: &Path) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_file() {
            set_mtime(&p, OLD);
        }
    }
}

fn zip_with(path: &Path, entries: &[(&str, &[u8])]) {
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in entries {
        w.start_file(*name, stored).unwrap();
        w.write_all(data).unwrap();
    }
    fs::write(path, w.finish().unwrap().into_inner()).unwrap();
    set_mtime(path, OLD);
}

/// What `cleanup --json` says of each archive, having checked that nothing
/// in `dir` changed.
fn cleanup_with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Vec<Value> {
    let before = manifest(dir);
    let d = dir.to_str().unwrap();
    let mut all = vec!["cleanup", "--json"];
    if !args.iter().any(|a| a.starts_with(d)) {
        all.push(d);
    }
    all.extend(args);
    let out = hatchzip(&all, env);
    assert_ok(&out);
    if !env.iter().any(|e| e.0 == "HATCHZIP_TOUCH_AFTER_COMPARE") {
        assert_eq!(manifest(dir), before, "cleanup changed something");
    }
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["archives"].as_array().unwrap().clone()
}

fn one(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Value {
    let mut all = cleanup_with(dir, args, env);
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

#[track_caller]
fn assert_status(v: &Value, status: &str) {
    assert_eq!(v["status"], status, "{v}");
    assert_eq!(v["removable"], status == "identical", "{v}");
}

#[track_caller]
fn assert_skipped(v: &Value, reason: &str) {
    assert_status(v, "skipped");
    assert_eq!(v["reason"], reason, "{v}");
    assert!(v["message"].is_string(), "{v}");
}

type Build = fn(&Path, &Files) -> PathBuf;

/// Every format, in the folder named after the archive and next to it, with
/// files of the person's own beside the archive's.
#[test]
fn an_extracted_archive_is_identical_in_every_format() {
    let builds: [(&str, Build); 11] = [
        ("zip", |d, f| zip_of(d, "a.zip", f)),
        ("7z", |d, f| sevenz_of(d, "a.7z", f, false)),
        ("7z", |d, f| sevenz_of(d, "a.7z", f, true)),
        ("tar", |d, f| tar_of(d, "a.tar", f)),
        ("tar.gz", |d, f| targz_of(d, "a.tar.gz", f)),
        ("tar.xz", |d, f| tarxz_of(d, "a.tar.xz", f)),
        ("tar.zst", |d, f| tarzst_of(d, "a.tar.zst", f)),
        ("7z", |d, f| split_up(&sevenz_of(d, "a.7z", f, true), 3)),
        ("zip", |d, f| split_up(&zip_of(d, "a.zip", f), 3)),
        ("tar.gz", |d, f| split_up(&targz_of(d, "a.tar.gz", f), 3)),
        ("split-zip", |d, f| {
            split_zip_of(
                d,
                f,
                &Split {
                    size: 100_000,
                    ..Split::default()
                },
            )
        }),
    ];
    let files = small();
    for (format, build) in builds {
        for own_folder in [true, false] {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.path();
            let archive = build(dir, &files);
            age(dir);
            let size: u64 = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum();
            let stem = archive.file_name().unwrap().to_str().unwrap();
            let stem = stem.split('.').next().unwrap();
            let root = if own_folder {
                dir.join(stem)
            } else {
                dir.to_path_buf()
            };
            put(&root, &files);
            fs::write(root.join("game/save.dat"), b"mine").unwrap();
            let v = one(dir, &[], &[]);
            assert_status(&v, "identical");
            assert_eq!(v["format"], format);
            assert_eq!(v["archive_size_bytes"], size, "{format}");
            assert_eq!(v["contents_compared"], true);
            assert_eq!(v["entries_matched"], files.len() + 1);
            let to = fs::canonicalize(v["extracted_to"].as_str().unwrap()).unwrap();
            assert_eq!(to, fs::canonicalize(&root).unwrap());
        }
    }
}

#[test]
fn a_single_compressed_file_is_checked_when_it_is_named() {
    let tmp = TempDir::new().unwrap();
    let data = noise(200_000, 3);
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(&data).unwrap();
    let archive = tmp.path().join("disk.img.gz");
    fs::write(&archive, e.finish().unwrap()).unwrap();
    fs::write(tmp.path().join("disk.img"), &data).unwrap();
    age(tmp.path());
    assert!(cleanup_with(tmp.path(), &[], &[]).is_empty());
    let v = one(tmp.path(), &[archive.to_str().unwrap()], &[]);
    assert_status(&v, "identical");
}

#[test]
fn anything_missing_or_different_is_told_and_not_offered() {
    let files = small();
    let check = |change: &dyn Fn(&Path)| {
        let tmp = TempDir::new().unwrap();
        zip_of(tmp.path(), "a.zip", &files);
        put(&tmp.path().join("a"), &files);
        change(&tmp.path().join("a"));
        age(tmp.path());
        let v = one(tmp.path(), &[], &[]);
        assert_status(&v, "different");
        let n = |k: &str| v[k].as_u64().unwrap();
        (
            n("entries_different"),
            n("entries_missing"),
            v["contents_compared"].as_bool().unwrap(),
        )
    };
    let big = "game/data/big.pak";
    // One byte, with the length kept: only reading the file finds it.
    let flipped = |out: &Path| {
        let mut data = files[big].clone();
        *data.last_mut().unwrap() ^= 1;
        fs::write(out.join(big), data).unwrap();
    };
    assert_eq!(check(&flipped), (1, 0, true));
    let longer = |out: &Path| fs::write(out.join(big), noise(300_001, 1)).unwrap();
    assert_eq!(check(&longer), (1, 0, false));
    let gone = |out: &Path| fs::remove_file(out.join(big)).unwrap();
    assert_eq!(check(&gone), (0, 1, false));
    let no_folder = |out: &Path| fs::remove_dir(out.join(EMPTY_DIR)).unwrap();
    assert_eq!(check(&no_folder), (0, 1, false));
    // Where the disk ignores case, the entry's name opens this file too.
    let respelled = |out: &Path| {
        fs::rename(out.join("game/readme.txt"), out.join("game/README.txt")).unwrap();
    };
    assert_eq!(check(&respelled), (0, 1, false));
    #[cfg(unix)]
    {
        let linked = |out: &Path| {
            fs::rename(out.join(big), out.join("elsewhere")).unwrap();
            std::os::unix::fs::symlink("../../elsewhere", out.join(big)).unwrap();
        };
        assert_eq!(check(&linked), (1, 0, false));
        let folder_linked = |out: &Path| {
            fs::rename(out.join("game/data"), out.join("moved")).unwrap();
            std::os::unix::fs::symlink("../moved", out.join("game/data")).unwrap();
        };
        assert_eq!(check(&folder_linked), (0, 1, false));
    }
}

#[test]
fn an_archive_nobody_extracted_and_one_extracted_elsewhere() {
    let (tmp, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let files = small();
    zip_of(tmp.path(), "a.zip", &files);
    age(tmp.path());
    assert_status(&one(tmp.path(), &[], &[]), "not_extracted");
    put(&other.path().join("a"), &files);
    let into = ["--into", other.path().to_str().unwrap()];
    assert_status(&one(tmp.path(), &into, &[]), "identical");
}

#[test]
fn a_file_or_archive_that_changes_meanwhile_proves_nothing() {
    let tmp = TempDir::new().unwrap();
    let files = small();
    let archive = zip_of(tmp.path(), "a.zip", &files);
    put(&tmp.path().join("a"), &files);
    age(tmp.path());
    let whole = fs::read(&archive).unwrap();
    for target in [Path::new("game/readme.txt"), &archive] {
        let env = [("HATCHZIP_TOUCH_AFTER_COMPARE", target.to_str().unwrap())];
        assert_skipped(&one(tmp.path(), &[], &env), "changed");
        fs::write(
            tmp.path().join("a/game/readme.txt"),
            &files["game/readme.txt"],
        )
        .unwrap();
        fs::write(&archive, &whole).unwrap();
        set_mtime(&archive, OLD);
        assert_status(&one(tmp.path(), &[], &[]), "identical");
    }
}

#[test]
fn an_archive_in_use_or_still_arriving_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let files = small();
    let archive = zip_of(tmp.path(), "a.zip", &files);
    put(&tmp.path().join("a"), &files);
    assert_skipped(&one(tmp.path(), &[], &[]), "recent");
    set_mtime(&archive, OLD);
    let beside = |suffix: &str| PathBuf::from(format!("{}{suffix}", archive.display()));
    for (suffix, reason) in [
        (".hatchzip", "in_progress"),
        (".hatchzip-tail", "in_progress"),
        (".hatchzip-pack", "in_progress"),
        (".aria2", "recent"),
        (".part", "recent"),
    ] {
        fs::write(beside(suffix), b"").unwrap();
        assert_skipped(&one(tmp.path(), &[], &[]), reason);
        fs::remove_file(beside(suffix)).unwrap();
    }
    fs::hard_link(&archive, tmp.path().join("copy.bin")).unwrap();
    assert_skipped(&one(tmp.path(), &[], &[]), "hard_linked");
    fs::remove_file(tmp.path().join("copy.bin")).unwrap();
    assert_status(&one(tmp.path(), &[], &[]), "identical");
}

/// A file in the cloud is told apart before it is read, which would
/// download it. Only the system makes real ones, so a debug knob names one;
/// on Windows the offline attribute can also be set on any file.
#[test]
fn files_in_the_cloud_are_never_read() {
    let tmp = TempDir::new().unwrap();
    let files = small();
    zip_of(tmp.path(), "a.zip", &files);
    put(&tmp.path().join("a"), &files);
    age(tmp.path());
    for name in ["a.zip", "readme.txt", "data"] {
        let v = one(tmp.path(), &[], &[("HATCHZIP_PLACEHOLDER", name)]);
        assert_skipped(&v, "placeholder");
        assert_eq!(v["contents_compared"], false);
    }
    #[cfg(windows)]
    for name in ["a.zip", "a/game/readme.txt"] {
        let path = tmp.path().join(name);
        let attrib = |how: &str| {
            let done = std::process::Command::new("attrib")
                .arg(how)
                .arg(&path)
                .status();
            assert!(done.unwrap().success());
        };
        attrib("+O");
        assert_skipped(&one(tmp.path(), &[], &[]), "placeholder");
        attrib("-O");
    }
    assert_status(&one(tmp.path(), &[], &[]), "identical");
}

#[test]
fn an_encrypted_archive_needs_its_password() {
    let tmp = TempDir::new().unwrap();
    let files = small();
    let game = tmp.path().join("a");
    put(&game, &files);
    let archive = tmp.path().join("a.zip");
    let (g, a) = (game.to_str().unwrap(), archive.to_str().unwrap());
    assert_ok(&hatchzip(
        &["pack", g, "--keep-source", "-o", a, "--password", "right"],
        &[],
    ));
    set_mtime(&archive, OLD);
    assert_skipped(&one(tmp.path(), &[], &[]), "encrypted");
    let wrong = one(tmp.path(), &["--password", "wrong"], &[]);
    assert_skipped(&wrong, "wrong_password");
    let right = one(tmp.path(), &["--password", "right"], &[]);
    assert_status(&right, "identical");
}

#[test]
fn a_damaged_archive_matches_nothing() {
    let tmp = TempDir::new().unwrap();
    let files = small();
    let archive = zip_of_stored(tmp.path(), "a.zip", &files);
    // The files hold the damaged byte as well, so only the checksum differs.
    let mut bytes = fs::read(&archive).unwrap();
    let mut readme = files["game/readme.txt"].clone();
    let at = bytes.windows(8).position(|w| w == b"read me\n").unwrap();
    bytes[at] ^= 1;
    readme[0] ^= 1;
    fs::write(&archive, bytes).unwrap();
    put(&tmp.path().join("a"), &files);
    fs::write(tmp.path().join("a/game/readme.txt"), readme).unwrap();
    age(tmp.path());
    assert_skipped(&one(tmp.path(), &[], &[]), "damaged");
}

/// Two entries of one name, two that are one file where case is ignored,
/// and an entry the index no longer lists: in each, something in the archive
/// has no file of its own on disk.
#[test]
fn entries_that_cannot_all_be_on_disk_are_not_vouched_for() {
    let replaced = |bytes: Vec<u8>, from: &[u8], to: &[u8]| {
        let mut out = bytes;
        while let Some(i) = out.windows(from.len()).position(|w| w == from) {
            out[i..i + from.len()].copy_from_slice(to);
        }
        out
    };
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("a.zip");
    zip_with(&archive, &[("aa.txt", b"one"), ("ab.txt", b"two")]);
    let twice = replaced(fs::read(&archive).unwrap(), b"ab.txt", b"aa.txt");
    fs::write(&archive, twice).unwrap();
    fs::write(tmp.path().join("aa.txt"), b"two").unwrap();
    age(tmp.path());
    assert_skipped(&one(tmp.path(), &[], &[]), "same_name");

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("a.zip");
    zip_with(&archive, &[("Name.txt", b"same"), ("name.txt", b"same")]);
    fs::write(tmp.path().join("Name.txt"), b"same").unwrap();
    fs::write(tmp.path().join("name.txt"), b"same").unwrap();
    let v = one(tmp.path(), &[], &[("HATCHZIP_IGNORE_CASE", "1")]);
    match fs::read_dir(tmp.path()).unwrap().count() {
        3 => assert_skipped(&v, "same_name"),
        // One file on this disk, so the other entry's is missing.
        _ => assert_status(&v, "different"),
    }

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("a.zip");
    zip_with(&archive, &[("aa.txt", b"one"), ("gone.txt", b"lost")]);
    let mut bytes = fs::read(&archive).unwrap();
    let end = bytes.len() - 22;
    let last = bytes.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    let size = u32_at(&bytes, end + 12) - (end - last) as u32;
    bytes[end + 12..end + 16].copy_from_slice(&size.to_le_bytes());
    for count in [end + 8, end + 10] {
        bytes[count..count + 2].copy_from_slice(&1u16.to_le_bytes());
    }
    bytes.drain(last..end);
    fs::write(&archive, bytes).unwrap();
    fs::write(tmp.path().join("aa.txt"), b"one").unwrap();
    age(tmp.path());
    assert_skipped(&one(tmp.path(), &[], &[]), "unlisted");
}

/// `backup.zip` holds `game.zip`, which is extracted too. Each is on disk
/// as long as the other stays.
#[test]
fn an_archive_that_proves_another_is_not_offered_with_it() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let data = noise(50_000, 5);
    let game = dir.join("game.zip");
    zip_with(&game, &[("level.dat", &data)]);
    let inner = fs::read(&game).unwrap();
    zip_with(&dir.join("backup.zip"), &[("game.zip", &inner)]);
    fs::create_dir(dir.join("game")).unwrap();
    fs::write(dir.join("game/level.dat"), &data).unwrap();
    // A second copy of the same archive is no reason to keep either.
    fs::copy(&game, dir.join("copy.zip")).unwrap();
    fs::write(dir.join("level.dat"), &data).unwrap();
    age(dir);
    let all = cleanup_with(dir, &[], &[]);
    let of = |name: &str| {
        all.iter()
            .find(|v| v["archive_path"].as_str().unwrap().ends_with(name))
            .unwrap()
    };
    assert_status(of("backup.zip"), "identical");
    assert_status(of("copy.zip"), "identical");
    let kept = of("game.zip");
    assert_eq!(kept["status"], "identical");
    assert_eq!(kept["removable"], false);
    assert!(kept["kept_for"].as_str().unwrap().ends_with("backup.zip"));
    let text = hatchzip(&["cleanup", dir.to_str().unwrap()], &[]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("in 2 archives"), "{text}");
}

/// The `._` files a Mac adds to an archive are attributes on disk once an
/// Apple program extracted it, and files once another one did.
#[test]
fn mac_metadata_is_never_passed_over() {
    let double = [&[0u8, 5, 0x16, 7, 0, 2, 0, 0][..], b"Mac OS X        "].concat();
    let name = "__MACOSX/._a.txt";
    let build = |data: &[u8]| {
        let tmp = TempDir::new().unwrap();
        zip_with(
            &tmp.path().join("m.zip"),
            &[("a.txt", b"text"), (name, data)],
        );
        fs::create_dir(tmp.path().join("m")).unwrap();
        fs::write(tmp.path().join("m/a.txt"), b"text").unwrap();
        tmp
    };
    let tmp = build(&double);
    let v = one(tmp.path(), &[], &[]);
    assert_status(&v, "mac_metadata");
    assert_eq!(v["mac_metadata_entries"], 1);
    assert_eq!(v["entries_matched"], 1);
    let text = hatchzip(&["cleanup", tmp.path().to_str().unwrap()], &[]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("1 entry of Mac metadata"), "{text}");

    fs::create_dir(tmp.path().join("m/__MACOSX")).unwrap();
    fs::write(tmp.path().join("m").join(name), &double).unwrap();
    assert_status(&one(tmp.path(), &[], &[]), "identical");

    // Named like one, and a file of the person's.
    let v = one(build(b"my notes").path(), &[], &[]);
    assert_status(&v, "different");
    assert_eq!(v["entries_missing"], 1);
}

/// A tar's hard link holds no data: the file at its path has to be the
/// target or hold the same bytes.
#[test]
fn hard_links_count_as_links_or_as_copies() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(4);
    h.set_mode(0o644);
    b.append_data(&mut h, "one", &b"data"[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Link);
    h.set_size(0);
    b.append_link(&mut h, "two", "one").unwrap();
    fs::write(tmp.path().join("a.tar"), b.into_inner().unwrap()).unwrap();
    let (first, second) = (tmp.path().join("one"), tmp.path().join("two"));
    fs::write(&first, b"data").unwrap();
    fs::hard_link(&first, &second).unwrap();
    age(tmp.path());
    assert_status(&one(tmp.path(), &[], &[]), "identical");
    fs::remove_file(&second).unwrap();
    fs::write(&second, b"data").unwrap();
    assert_status(&one(tmp.path(), &[], &[]), "identical");
    fs::write(&second, b"dato").unwrap();
    assert_status(&one(tmp.path(), &[], &[]), "different");
}

#[cfg(unix)]
#[test]
fn a_hard_link_to_a_symbolic_link_counts_by_its_target() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    for (kind, name, to) in [
        (tar::EntryType::Symlink, "one", "elsewhere"),
        (tar::EntryType::Link, "two", "one"),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(0);
        b.append_link(&mut h, name, to).unwrap();
    }
    fs::write(tmp.path().join("a.tar"), b.into_inner().unwrap()).unwrap();
    let (first, second) = (tmp.path().join("one"), tmp.path().join("two"));
    symlink("elsewhere", &first).unwrap();
    fs::hard_link(&first, &second).unwrap();
    age(tmp.path());
    assert_status(&one(tmp.path(), &[], &[]), "identical");
    fs::remove_file(&second).unwrap();
    symlink("elsewhere", &second).unwrap();
    assert_status(&one(tmp.path(), &[], &[]), "identical");
    fs::remove_file(&second).unwrap();
    symlink("somewhere", &second).unwrap();
    assert_status(&one(tmp.path(), &[], &[]), "different");
}

#[test]
fn a_folder_is_scanned_one_level_deep_and_by_name() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("below")).unwrap();
    zip_with(&dir.join("below/deep.zip"), &[("a", b"a")]);
    zip_with(&dir.join("letter.docx"), &[("a", b"a")]);
    fs::write(dir.join("page.zip"), b"<html>").unwrap();
    age(dir);
    assert_skipped(&one(dir, &[], &[]), "unreadable");

    let missing = dir.join("nothing.zip");
    let out = hatchzip(&["cleanup", missing.to_str().unwrap()], &[]);
    assert_eq!(out.status.code(), Some(1));
    let empty = TempDir::new().unwrap();
    let out = hatchzip(&["cleanup", empty.path().to_str().unwrap()], &[]);
    assert_ok(&out);
    assert_eq!(out.stdout, b"No archives found.\n");
}

/// `bytes` with `more` put in at `at`.
fn insert(bytes: &[u8], at: usize, more: &[u8]) -> Vec<u8> {
    [&bytes[..at], more, &bytes[at..]].concat()
}

fn gzipped(bytes: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(bytes).unwrap();
    gz.finish().unwrap()
}

/// What cleanup says of an archive called `name` with these bytes, next to
/// the files of [`small`].
fn beside_its_files(name: &str, bytes: &[u8]) -> Value {
    let tmp = TempDir::new().unwrap();
    put(tmp.path(), &small());
    let archive = tmp.path().join(name);
    fs::write(&archive, bytes).unwrap();
    set_mtime(&archive, OLD);
    one(tmp.path(), &[archive.to_str().unwrap()], &[])
}

/// A tar's entries end at the first header that is none. What follows can
/// be the rest of the archive, behind a header lost to a bad sector.
#[test]
fn a_tar_with_anything_after_its_end_is_not_vouched_for() {
    let whole = tar_bytes_of(&small());
    assert_status(&beside_its_files("a.tar", &whole), "identical");
    let mut more = small();
    more.insert("zz/video.bin".into(), noise(200_000, 7));
    let mut holed = tar_bytes_of(&more);
    let header = holed
        .windows(12)
        .position(|w| w == b"zz/video.bin")
        .unwrap();
    holed[header..header + 16 * 1024].fill(0);
    assert_skipped(&beside_its_files("a.tar", &holed), "unlisted");
    for n in [100, 1_024, 300_000] {
        let junk = [&whole[..], &noise(n, 3)].concat();
        assert_skipped(&beside_its_files("a.tar", &junk), "unlisted");
    }
}

/// Where a ZIP keeps nothing but its entries and its index, any other byte
/// is something no comparison sees.
#[test]
fn a_zip_with_bytes_outside_its_entries_is_not_vouched_for() {
    let tmp = TempDir::new().unwrap();
    let whole = fs::read(zip_of(tmp.path(), "a.zip", &small())).unwrap();
    assert_status(&beside_its_files("a.zip", &whole), "identical");
    let end = whole.len() - 22;
    let index = u32::from_le_bytes(whole[end + 16..end + 20].try_into().unwrap());
    let moved = |mut bytes: Vec<u8>, by: u32| {
        let at = bytes.len() - 6;
        bytes[at..at + 4].copy_from_slice(&(index + by).to_le_bytes());
        bytes
    };
    let junk = noise(60_000, 4);
    for (what, bytes) in [
        ("after the end", [&whole[..], &junk[..1_000]].concat()),
        ("60 KB after it", [&whole[..], &junk].concat()),
        ("before the end record", insert(&whole, end, &junk[..500])),
        (
            "before the index",
            moved(insert(&whole, index as usize, &junk[..24]), 24),
        ),
        ("in front", insert(&whole, 0, &junk[..4])),
    ] {
        let v = beside_its_files("a.zip", &bytes);
        assert_eq!(v["removable"], false, "{what}: {v}");
        assert_eq!(v["reason"], "unlisted", "{what}: {v}");
    }
}

#[test]
fn a_7z_with_bytes_outside_its_blocks_is_not_vouched_for() {
    let tmp = TempDir::new().unwrap();
    let whole = fs::read(sevenz_of(tmp.path(), "a.7z", &small(), true)).unwrap();
    assert_status(&beside_its_files("a.7z", &whole), "identical");
    let junk = noise(1_000, 4);
    let after = [&whole[..], &junk].concat();
    assert_skipped(&beside_its_files("a.7z", &after), "unlisted");
    let offset = u64::from_le_bytes(whole[12..20].try_into().unwrap());
    let mut between = insert(&whole, 32 + offset as usize, &junk);
    between[12..20].copy_from_slice(&(offset + 1_000).to_le_bytes());
    let crc = crc32fast::hash(&between[12..32]);
    between[8..12].copy_from_slice(&crc.to_le_bytes());
    assert_skipped(&beside_its_files("a.7z", &between), "unlisted");
    // As a write that never finished leaves it: the data is there and the
    // header says there is none.
    let mut blank = whole.clone();
    blank[12..32].fill(0);
    let crc = crc32fast::hash(&blank[12..32]);
    blank[8..12].copy_from_slice(&crc.to_le_bytes());
    assert_skipped(&beside_its_files("a.7z", &blank), "damaged");
}

#[test]
fn data_under_a_folder_or_a_link_is_not_vouched_for() {
    let lost = noise(700, 6);
    let pax = tar_record(b'x', &pax_record("mtime", "1700000000"));
    let (pax, none) = (&pax[..], &[][..]);
    // The size counts for a V7 folder, which is a file whose name ends in
    // `/`, and for a hard link with a pax record. Any other link or folder
    // has no data, so what lies there is read as a header, which it is not.
    let (counted, bad_header) = (&["unlisted"][..], &["damaged", "unreadable"][..]);
    let readme = Some("game/readme.txt");
    for (records, kind, name, target, reasons) in [
        (none, tar::EntryType::Regular, "folder/", None, counted),
        (pax, tar::EntryType::Link, "again.txt", readme, counted),
        (none, tar::EntryType::Directory, "folder/", None, bad_header),
        (none, tar::EntryType::Link, "again.txt", readme, bad_header),
        #[cfg(unix)]
        (
            none,
            tar::EntryType::Symlink,
            "link.txt",
            readme,
            bad_header,
        ),
    ] {
        let mut h = tar::Header::new_ustar();
        h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        if let Some(t) = target {
            h.as_mut_bytes()[157..157 + t.len()].copy_from_slice(t.as_bytes());
        }
        h.set_entry_type(kind);
        h.set_mode(0o755);
        h.set_size(lost.len() as u64);
        h.set_cksum();
        let mut bytes = tar_bytes_of(&small());
        bytes.truncate(bytes.len() - 1_024);
        bytes.extend(records);
        bytes.extend(h.as_bytes());
        bytes.extend(&lost);
        bytes.resize(bytes.len().next_multiple_of(512) + 1_024, 0);
        let gz = gzipped(&bytes);
        for (archive, bytes) in [("a.tar", &bytes), ("a.tar.gz", &gz)] {
            let tmp = TempDir::new().unwrap();
            put(tmp.path(), &small());
            fs::create_dir(tmp.path().join("folder")).unwrap();
            fs::write(tmp.path().join("again.txt"), &small()["game/readme.txt"]).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink("game/readme.txt", tmp.path().join("link.txt")).unwrap();
            fs::write(tmp.path().join(archive), bytes).unwrap();
            age(tmp.path());
            let v = one(tmp.path(), &[], &[]);
            assert_status(&v, "skipped");
            let reason = v["reason"].as_str().unwrap();
            assert!(reasons.contains(&reason), "{archive} {name} {kind:?}: {v}");
        }
    }
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("a.zip");
    zip_with(&archive, &[("a.txt", b"text"), ("pq", b"data nobody sees")]);
    let mut bytes = fs::read(&archive).unwrap();
    while let Some(at) = bytes.windows(2).position(|w| w == b"pq") {
        bytes[at + 1] = b'/';
    }
    fs::write(&archive, bytes).unwrap();
    fs::write(tmp.path().join("a.txt"), b"text").unwrap();
    fs::create_dir(tmp.path().join("p")).unwrap();
    age(tmp.path());
    assert_skipped(&one(tmp.path(), &[], &[]), "unlisted");
}

/// Extended attributes in a tar's own headers, as `bsdtar --xattrs` and GNU
/// tar write them, are no less the archive's than those in a `._` file.
#[test]
fn attributes_in_tar_headers_are_not_vouched_for() {
    let build = |key: &str| {
        let mut b = tar::Builder::new(Vec::new());
        b.append_pax_extensions([(key, &b"value"[..])]).unwrap();
        let mut h = tar::Header::new_ustar();
        h.set_size(4);
        h.set_mode(0o644);
        b.append_data(&mut h, "a.txt", &b"text"[..]).unwrap();
        b.into_inner().unwrap()
    };
    let check = |name: &str, bytes: &[u8]| {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(name), bytes).unwrap();
        fs::write(tmp.path().join("a.txt"), b"text").unwrap();
        age(tmp.path());
        one(tmp.path(), &[], &[])
    };
    for key in ["SCHILY.xattr.user.note", "LIBARCHIVE.xattr.user.note"] {
        let tar = build(key);
        assert_skipped(&check("a.tar", &tar), "attributes");
        assert_skipped(&check("a.tar.gz", &gzipped(&tar)), "attributes");
    }
    assert_status(&check("a.tar", &build("comment")), "identical");
}

/// One block of a tar: the header of a record of `kind`, then its data.
fn tar_record(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut h = tar::Header::new_ustar();
    h.as_mut_bytes()[..5].copy_from_slice(b"extra");
    h.set_entry_type(tar::EntryType::new(kind));
    h.set_mode(0o644);
    h.set_size(data.len() as u64);
    h.set_cksum();
    let mut out = [h.as_bytes(), data].concat();
    out.resize(out.len().next_multiple_of(512), 0);
    out
}

/// One pax record: its own length, the key and the value.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let rest = format!(" {key}={value}\n");
    let mut len = rest.len();
    while len != rest.len() + len.to_string().len() {
        len = rest.len() + len.to_string().len();
    }
    format!("{len}{rest}").into_bytes()
}

/// A tar's records for every entry (`g`) and for one (`x`) can hold anything,
/// and what is not known is not vouched for. `git archive` writes the commit
/// as a global comment.
#[test]
fn what_tar_records_hold_is_accounted_for() {
    let mut tail = tar_record(b'0', b"text");
    tail[..5].copy_from_slice(b"a.txt");
    let mut h = tar::Header::from_byte_slice(&tail[..512]).clone();
    h.set_cksum();
    tail[..512].copy_from_slice(h.as_bytes());
    tail.extend([0; 1_024]);
    let look = |name: &str, front: &[u8]| {
        let tar = [front, &tail].concat();
        let bytes = if name.ends_with("gz") {
            gzipped(&tar)
        } else {
            tar
        };
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(name), bytes).unwrap();
        fs::write(tmp.path().join("a.txt"), b"text").unwrap();
        age(tmp.path());
        cleanup_verdict(tmp.path())
    };
    let commit = "5cebedcddc2f7568d44c5816ff41af5a4fe94fc6";
    let notes = "only in this archive ".repeat(200);
    let padded = |kind| {
        let mut record = tar_record(kind, &pax_record("comment", commit));
        record[1_000..1_020].fill(b'z');
        record
    };
    let mut mixed = pax_record("comment", commit);
    mixed.extend(noise(700, 6));
    let global = |records: &[u8]| tar_record(b'g', records);
    let mut cases = Vec::new();
    for (what, front, right) in [
        ("no records", Vec::new(), "identical"),
        (
            "a global comment",
            global(&pax_record("comment", commit)),
            "identical",
        ),
        (
            "a global key of the maker's own",
            global(&pax_record("my.project.notes", &notes)),
            "attributes",
        ),
        (
            "a global attribute",
            global(&pax_record("SCHILY.xattr.user.note", "value")),
            "attributes",
        ),
        ("bytes that pad a global record", padded(b'g'), "unlisted"),
        ("bytes that pad a file's record", padded(b'x'), "unlisted"),
        ("a long name", tar_record(b'L', b"a.txt\0"), "identical"),
    ] {
        for name in ["a.tar", "a.tar.gz"] {
            cases.push((format!("{name}, {what}"), look(name, &front), right));
        }
    }
    // A plain tar with these is not opened.
    for (what, records) in [
        ("global bytes after a record", mixed),
        ("5 MB of global bytes", noise(5_000_000, 6)),
    ] {
        let front = global(&records);
        cases.push((
            format!("a.tar, {what}"),
            look("a.tar", &front),
            "unreadable",
        ));
        let said = look("a.tar.gz", &front);
        cases.push((format!("a.tar.gz, {what}"), said, "unlisted"));
    }
    assert_verdicts(&cases);
}

/// The last block of a tar file is filled up with zeros.
#[test]
fn data_that_pads_a_tar_file_is_not_vouched_for() {
    let whole = tar_bytes_of(&small());
    let name = b"game/readme.txt";
    let header = whole.windows(name.len()).position(|w| w == name).unwrap();
    let end = header + 512 + small()["game/readme.txt"].len();
    assert_ne!(end % 512, 0);
    let mut padded = whole.clone();
    padded[end..end.next_multiple_of(512)].fill(b'z');
    for (name, bytes) in [("a.tar", padded.clone()), ("a.tar.gz", gzipped(&padded))] {
        assert_skipped(&beside_its_files(name, &bytes), "unlisted");
    }
}

/// An archive of nothing is `empty` only when its file holds nothing else.
#[test]
fn an_empty_archive_with_data_is_not_called_empty() {
    let tmp = TempDir::new().unwrap();
    let zip = tmp.path().join("a.zip");
    zip_with(&zip, &[]);
    let (zip, tar) = (fs::read(&zip).unwrap(), vec![0; 1_024]);
    let junk = noise(1_000, 9);
    let mut cases = Vec::new();
    for (name, bytes) in [("a.zip", zip), ("a.tar", tar)] {
        let look = |bytes: &[u8]| {
            let v = beside_its_files(name, bytes);
            assert_eq!(v["removable"], false, "{v}");
            v["reason"].as_str().unwrap_or("none").to_string()
        };
        cases.push((name.to_string(), look(&bytes), "empty"));
        let with = [&bytes[..], &junk].concat();
        cases.push((format!("{name} with data"), look(&with), "unlisted"));
    }
    assert_verdicts(&cases);
}

/// A field in a ZIP header is known by its ID and by a length it can have.
#[test]
fn a_known_zip_field_of_another_length_is_not_vouched_for() {
    let tmp = TempDir::new().unwrap();
    let zip = tmp.path().join("x.zip");
    zip_with(&zip, &[("a.txt", b"text")]);
    let whole = fs::read(&zip).unwrap();
    fs::write(tmp.path().join("a.txt"), b"text").unwrap();
    let look = |id: u16, data: &[u8]| {
        let mut field = id.to_le_bytes().to_vec();
        field.extend((data.len() as u16).to_le_bytes());
        field.extend(data);
        let mut with = insert(&whole, 35, &field);
        with[28..30].copy_from_slice(&(field.len() as u16).to_le_bytes());
        let at = with.len() - 6;
        let index = u32::from_le_bytes(with[at..at + 4].try_into().unwrap());
        with[at..at + 4].copy_from_slice(&(index + field.len() as u32).to_le_bytes());
        fs::write(&zip, with).unwrap();
        set_mtime(&zip, OLD);
        cleanup_verdict(tmp.path())
    };
    let junk = noise(200, 8);
    let crc = crc32fast::hash(b"a.txt").to_le_bytes();
    let mut cases = Vec::new();
    for (id, right) in [
        (0x0001, vec![4; 16]),
        (0x000a, vec![4; 32]),
        (0x5455, vec![1, 9, 9, 9, 9]),
        (0x5855, vec![4; 12]),
        (0x7855, vec![4; 4]),
        (0x7875, vec![1, 4, 9, 9, 9, 9, 4, 9, 9, 9, 9]),
        // A descriptor of 20 bytes, stored.
        (0x4453, [&[20, 0, 0, 0, 0, 0, 0][..], &[7; 24]].concat()),
        (0x7075, [&[1][..], &crc, b"a.txt"].concat()),
        (0xcafe, vec![]),
    ] {
        cases.push((format!("{id:04x}"), look(id, &right), "identical"));
        let what = format!("{id:04x} with 200 bytes");
        cases.push((what, look(id, &junk), "unlisted"));
    }
    cases.push((
        "9901 with 200 bytes".into(),
        look(0x9901, &junk),
        "unlisted",
    ));
    assert_verdicts(&cases);
}

/// Fields a format leaves for anyone's use, which readers pass over.
#[test]
fn data_in_fields_readers_skip_is_not_vouched_for() {
    let hidden = noise(3_000, 8);
    let tmp = TempDir::new().unwrap();
    let zst = fs::read(tarzst_of(tmp.path(), "a.tar.zst", &small())).unwrap();
    let mut skippable = 0x184D_2A53u32.to_le_bytes().to_vec();
    skippable.extend((hidden.len() as u32).to_le_bytes());
    skippable.extend(&hidden);
    let with = [&zst[..], &skippable].concat();
    assert_skipped(&beside_its_files("a.tar.zst", &with), "unlisted");
    // The size `pzstd` writes in front of each frame.
    let size = [&0x184D_2A50u32.to_le_bytes()[..], &[4, 0, 0, 0, 9, 9, 9, 9]];
    let with = [&size.concat()[..], &zst].concat();
    assert_status(&beside_its_files("a.tar.zst", &with), "identical");

    let gz = fs::read(targz_of(tmp.path(), "a.tar.gz", &small())).unwrap();
    assert_eq!(gz[3], 0, "a header without fields");
    let mut with = insert(&gz, 10, &hidden);
    with.splice(10..10, (hidden.len() as u16).to_le_bytes());
    with[3] |= 4;
    assert_skipped(&beside_its_files("a.tar.gz", &with), "unlisted");

    let zip = tmp.path().join("x.zip");
    zip_with(&zip, &[("a.txt", b"text")]);
    let bytes = fs::read(&zip).unwrap();
    let field = [&0x4242u16.to_le_bytes()[..], &[200, 0], &hidden[..200]].concat();
    let mut with = insert(&bytes, 35, &field);
    with[28..30].copy_from_slice(&(field.len() as u16).to_le_bytes());
    let at = with.len() - 6;
    let index = u32::from_le_bytes(with[at..at + 4].try_into().unwrap());
    with[at..at + 4].copy_from_slice(&(index + field.len() as u32).to_le_bytes());
    fs::write(&zip, with).unwrap();
    fs::write(tmp.path().join("a.txt"), b"text").unwrap();
    set_mtime(&zip, OLD);
    let v = one(tmp.path(), &[zip.to_str().unwrap()], &[]);
    assert_skipped(&v, "unlisted");
}

#[test]
fn a_path_that_cannot_be_read_loses_nothing_else() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "a.zip", &small());
    put(&tmp.path().join("a"), &small());
    age(tmp.path());
    let good = archive.to_str().unwrap();
    let gone = tmp.path().join("gone.zip");
    let out = hatchzip(&["cleanup", gone.to_str().unwrap(), good, "--json"], &[]);
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["archives"].as_array().unwrap().len(), 2, "{v}");
    assert_status(&v["archives"][0], "identical");
    assert_skipped(&v["archives"][1], "unreadable");
}

#[test]
fn a_folder_to_look_in_has_to_be_there() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "a.zip", &small());
    age(tmp.path());
    for into in [&tmp.path().join("gone"), &archive] {
        let (good, into) = (archive.to_str().unwrap(), into.to_str().unwrap());
        let out = hatchzip(&["cleanup", good, "--into", into, "--json"], &[]);
        assert_eq!(out.status.code(), Some(1), "{into}");
        assert!(out.stdout.is_empty());
    }
}

/// macOS puts a `._a.zip` next to `a.zip` on exFAT.
#[test]
fn a_mac_metadata_file_is_no_archive() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("._a.zip"), b"\0\x05\x16\x07").unwrap();
    age(tmp.path());
    assert!(cleanup_with(tmp.path(), &[], &[]).is_empty());
}

#[test]
fn the_help_does_not_promise_a_password_prompt() {
    let help = hatchzip(&["cleanup", "--help"], &[]);
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(!help.contains("prompts for it"), "{help}");
}

/// A Mac's disk is also mounted at another path.
#[test]
fn one_archive_through_two_paths_counts_once() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "a.zip", &small());
    age(tmp.path());
    let real = fs::canonicalize(&archive).unwrap();
    let Ok(below) = real.strip_prefix("/") else {
        return;
    };
    let other = Path::new("/System/Volumes/Data").join(below);
    if !other.exists() {
        return;
    }
    let args = [real.to_str().unwrap(), other.to_str().unwrap()];
    let out = hatchzip(&["cleanup", args[0], args[1], "--json"], &[]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["archives"].as_array().unwrap().len(), 1, "{v}");
}
