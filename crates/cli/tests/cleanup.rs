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
