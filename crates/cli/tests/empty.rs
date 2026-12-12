//! Archives with nothing to free: no entries at all, one 0-byte file, and
//! folders with a 0-byte file inside one, in every format that extracts in
//! place. Each must pass `check`, extract to exactly its tree, and leave no
//! archive and no side files behind.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;

/// One archive entry: a folder (name without the trailing slash) or a 0-byte
/// file.
#[derive(Clone, Copy)]
enum Entry {
    Dir(&'static str),
    File(&'static str),
}

use Entry::{Dir, File};

const EMPTY: &[Entry] = &[];
const ZERO_FILE: &[Entry] = &[File("zero.txt")];
const FOLDERS: &[Entry] = &[Dir("empty"), Dir("box"), File("box/zero.txt")];

fn tar_bytes(entries: &[Entry]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.set_mtime(1_700_000_000);
        let name = match *e {
            Dir(n) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o755);
                n
            }
            File(n) => {
                h.set_mode(0o644);
                n
            }
        };
        b.append_data(&mut h, name, std::io::empty()).unwrap();
    }
    b.into_inner().unwrap()
}

fn tar(entries: &[Entry]) -> Vec<u8> {
    tar_bytes(entries)
}

fn targz(entries: &[Entry]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(&tar_bytes(entries)).unwrap();
    e.finish().unwrap()
}

fn tarbz2(entries: &[Entry]) -> Vec<u8> {
    let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    e.write_all(&tar_bytes(entries)).unwrap();
    e.finish().unwrap()
}

/// One block: the whole tar is smaller than any block size.
fn tarxz(entries: &[Entry]) -> Vec<u8> {
    use lzma_rust2::{XzOptions, XzWriter};

    let mut w = XzWriter::new(Vec::new(), XzOptions::with_preset(6)).unwrap();
    w.write_all(&tar_bytes(entries)).unwrap();
    w.finish().unwrap()
}

/// One checked frame, as `zstd` writes a small tar.
fn tarzst(entries: &[Entry]) -> Vec<u8> {
    let mut e = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    e.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
        .unwrap();
    e.write_all(&tar_bytes(entries)).unwrap();
    e.finish().unwrap()
}

fn zip(entries: &[Entry]) -> Vec<u8> {
    use zip::write::{SimpleFileOptions, ZipWriter};

    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for e in entries {
        match *e {
            Dir(n) => w
                .add_directory(format!("{n}/"), SimpleFileOptions::default())
                .unwrap(),
            File(n) => w.start_file(n, SimpleFileOptions::default()).unwrap(),
        }
    }
    w.finish().unwrap().into_inner()
}

fn sevenz(entries: &[Entry]) -> Vec<u8> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};

    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    for e in entries {
        match *e {
            Dir(n) => w
                .push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(n), None)
                .unwrap(),
            File(n) => w
                .push_archive_entry(ArchiveEntry::new_file(n), Some(&b""[..]))
                .unwrap(),
        };
    }
    w.finish().unwrap().into_inner()
}

/// An archive of nothing as 7-Zip writes it: the signature and a start
/// header that points at no header, 32 bytes. sevenz-rust2's writer adds a
/// header, so this is spelled out.
fn sevenz_by_7zip(entries: &[Entry]) -> Vec<u8> {
    assert!(entries.is_empty());
    let mut b = b"7z\xBC\xAF\x27\x1C\x00\x04\x8D\x9B\xD5\x0F".to_vec();
    b.resize(32, 0);
    b
}

/// Every item under `root` by relative path: `/` for a folder, the length
/// for a file.
fn tree(root: &Path) -> BTreeMap<String, String> {
    manifest(root)
        .into_iter()
        .map(|(rel, node)| {
            let kind = match node {
                Node::Dir { .. } => "/".to_string(),
                Node::File { .. } => fs::metadata(root.join(&rel)).unwrap().len().to_string(),
                other => panic!("{rel}: unexpected {other:?}"),
            };
            (rel, kind)
        })
        .collect()
}

/// What `entries` extract to: each one, and the folders above each file.
fn expected(entries: &[Entry]) -> BTreeMap<String, String> {
    let mut want = BTreeMap::new();
    for e in entries {
        match *e {
            Dir(n) => {
                want.insert(n.to_string(), "/".to_string());
            }
            File(n) => {
                let mut at = Path::new(n).parent();
                while let Some(p) = at.filter(|p| !p.as_os_str().is_empty()) {
                    want.insert(p.to_string_lossy().replace('\\', "/"), "/".into());
                    at = p.parent();
                }
                want.insert(n.to_string(), "0".to_string());
            }
        }
    }
    want
}

fn show(out: &std::process::Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run(name: &str, bytes: Vec<u8>, entries: &[Entry]) {
    let tmp = TempDir::new().unwrap();
    let archive: PathBuf = tmp.path().join(name);
    fs::write(&archive, &bytes).unwrap();

    let checked = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert!(checked.status.success(), "check {name}\n{}", show(&checked));
    assert_eq!(fs::read(&archive).unwrap(), bytes, "check changed {name}");
    assert_no_side_files(&archive);

    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    assert_eq!(run.status.code(), Some(0), "extract {name}\n{}", show(&run));
    assert!(!archive.exists(), "{name} should be removed");
    assert_no_side_files(&archive);
    let got = if out.exists() {
        tree(&out)
    } else {
        BTreeMap::new()
    };
    assert_eq!(got, expected(entries), "{name}");

    let mut left: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "out")
        .collect();
    left.sort();
    assert!(left.is_empty(), "{name}: left beside the output: {left:?}");
}

macro_rules! cases {
    ($($test:ident: $build:ident, $ext:literal, $entries:ident $(, $ignore:literal)?;)*) => {$(
        #[test]
        $(#[ignore = $ignore])?
        fn $test() {
            run(concat!("game.", $ext), $build($entries), $entries);
        }
    )*};
}

cases! {
    zip_empty: zip, "zip", EMPTY;
    zip_zero_file: zip, "zip", ZERO_FILE;
    zip_folders: zip, "zip", FOLDERS;
    tar_empty: tar, "tar", EMPTY;
    tar_zero_file: tar, "tar", ZERO_FILE;
    tar_folders: tar, "tar", FOLDERS;
    targz_empty: targz, "tar.gz", EMPTY;
    targz_zero_file: targz, "tar.gz", ZERO_FILE;
    targz_folders: targz, "tar.gz", FOLDERS;
    tarbz2_empty: tarbz2, "tar.bz2", EMPTY;
    tarbz2_zero_file: tarbz2, "tar.bz2", ZERO_FILE;
    tarbz2_folders: tarbz2, "tar.bz2", FOLDERS;
    tarxz_empty: tarxz, "tar.xz", EMPTY;
    tarxz_zero_file: tarxz, "tar.xz", ZERO_FILE;
    tarxz_folders: tarxz, "tar.xz", FOLDERS;
    tarzst_empty: tarzst, "tar.zst", EMPTY;
    tarzst_zero_file: tarzst, "tar.zst", ZERO_FILE;
    tarzst_folders: tarzst, "tar.zst", FOLDERS;
    sevenz_empty: sevenz, "7z", EMPTY;
    sevenz_empty_by_7zip: sevenz_by_7zip, "7z", EMPTY;
    sevenz_zero_file: sevenz, "7z", ZERO_FILE;
    sevenz_folders: sevenz, "7z", FOLDERS;
}
