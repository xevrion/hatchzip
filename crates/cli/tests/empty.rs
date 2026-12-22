//! Archives with nothing to free: no entries at all, one 0-byte file, and
//! folders with a 0-byte file inside one, in every format that extracts in
//! place. Each must pass `check`, extract to exactly its tree, and leave no
//! archive and no side files behind. A 7z whose header lists nothing while
//! its file holds data is refused instead, with every byte left in place.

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

/// Where a 7z start header keeps the offset and the size of the header.
const HEADER_OFFSET: std::ops::Range<usize> = 12..20;
const HEADER_SIZE: std::ops::Range<usize> = 20..28;

/// `bytes`, a 7z, with `edit` made to its start header and the start
/// header's own checksum to match.
fn with_start_header(mut bytes: Vec<u8>, edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    edit(&mut bytes);
    let crc = crc32fast::hash(&bytes[12..32]).to_le_bytes();
    bytes[8..12].copy_from_slice(&crc);
    bytes
}

/// A 7z of `files`, a block for each.
fn sevenz_with(files: &Files) -> Vec<u8> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};

    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    for (name, data) in files {
        w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
            .unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// A 7z of no entries whose header is encrypted, and so kept as packed data
/// with a header of its own that says where it is.
fn sevenz_encoded_empty() -> Vec<u8> {
    use sevenz_rust2::encoder_options::AesEncoderOptions;
    use sevenz_rust2::{ArchiveWriter, Password};

    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    w.set_content_methods(vec![AesEncoderOptions::new(Password::new("pw")).into()]);
    w.set_encrypt_header(true);
    w.finish().unwrap().into_inner()
}

/// Extracts the set `parts` hold in every way there is, and expects each to
/// refuse with `says` and leave every byte where it was. In place comes
/// first: it is the one that would delete them.
fn refused_whole(name: &str, parts: &[(&str, &[u8])], says: &str) {
    let tmp = TempDir::new().unwrap();
    for (part, bytes) in parts {
        fs::write(tmp.path().join(part), bytes).unwrap();
    }
    let archive = tmp.path().join(parts[0].0);
    let a = archive.to_str().unwrap();
    let out = tmp.path().join("out");
    let o = out.to_str().unwrap();
    let extract = [
        "extract",
        a,
        "-o",
        o,
        "--keep-free",
        "0",
        "--password",
        "pw",
    ];
    for args in [
        [&extract[..], &["--yes"]].concat(),
        [&extract[..], &["--yes", "--verify-first"]].concat(),
        [&extract[..], &["--keep-archive"]].concat(),
        vec!["check", a, "--password", "pw"],
        vec!["list", a, "--password", "pw"],
        vec!["test", a, "--password", "pw"],
        vec!["restore", a],
    ] {
        let run = hatchzip(&args, &[]);
        for (part, bytes) in parts {
            let left = fs::read(tmp.path().join(part));
            assert!(
                left.is_ok_and(|left| left == *bytes),
                "{name}: {} changed {part}\n{}",
                args[0],
                show(&run)
            );
        }
        assert_no_side_files(&archive);
        assert!(!out.exists(), "{name}: {} wrote something", args[0]);
        assert!(!run.status.success(), "{name}: {}\n{}", args[0], show(&run));
        if args[0] != "restore" && says == LISTS_NOTHING {
            assert_eq!(run.status.code(), Some(4), "{name}: {}", args[0]);
        }
        if args[0] != "restore" {
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(
                stderr.contains(says) && stderr.contains("Nothing was modified"),
                "{name}: {}\n{}",
                args[0],
                show(&run)
            );
        }
    }
}

const LISTS_NOTHING: &str = "says it is empty, but its file holds data";

/// The start header is the one of an archive of nothing, and the file goes
/// on after it. Zeros are not told from data: nothing pads a 7z, and they
/// may be all that is left of a file that was not copied whole.
#[test]
fn a_7z_start_header_of_nothing_before_data_is_refused() {
    let blanked = with_start_header(sevenz_with(&sample_files()), |b| b[12..32].fill(0));
    refused_whole("blanked", &[("game.7z", &blanked)], LISTS_NOTHING);
    for (name, after) in [("a byte", vec![7]), ("zeros", vec![0; 4096])] {
        let bytes = [sevenz_by_7zip(EMPTY), after].concat();
        refused_whole(name, &[("game.7z", &bytes)], LISTS_NOTHING);
    }
}

/// A header of no bytes is an archive of nothing too, wherever the start
/// header puts it: here, where the real one is, a byte after the start
/// header, and at the end of the file.
#[test]
fn a_7z_header_of_no_bytes_after_data_is_refused() {
    let whole = sevenz_with(&sample_files());
    let end = whole.len() as u64 - 32;
    for offset in [None, Some(1), Some(end - 1), Some(end)] {
        let bytes = with_start_header(whole.clone(), |b| {
            b[HEADER_SIZE].fill(0);
            b[28..32].fill(0);
            if let Some(offset) = offset {
                b[HEADER_OFFSET].copy_from_slice(&offset.to_le_bytes());
            }
        });
        let name = format!("header of no bytes at {offset:?}");
        refused_whole(&name, &[("game.7z", &bytes)], LISTS_NOTHING);
    }
}

/// Other writers give an archive of nothing a header that lists nothing.
/// That is taken only where the file is its headers and no more.
#[test]
fn a_7z_header_that_lists_nothing_beside_data_is_refused() {
    let data = noise(5000, 9);
    for (kind, whole) in [
        ("plain", sevenz(EMPTY)),
        ("encoded", sevenz_encoded_empty()),
    ] {
        let offset = u64::from_le_bytes(whole[HEADER_OFFSET].try_into().unwrap());
        let header = 32 + offset as usize;
        assert_eq!(offset > 0, kind == "encoded", "{kind}");
        let between = with_start_header(
            [&whole[..header], &data[..], &whole[header..]].concat(),
            |b| b[HEADER_OFFSET].copy_from_slice(&(offset + 5000).to_le_bytes()),
        );
        let after = [&whole[..], &data[..]].concat();
        for (place, bytes) in [("between", between), ("after", after)] {
            let name = format!("{kind}, data {place}");
            refused_whole(&name, &[("game.7z", &bytes)], LISTS_NOTHING);
        }
    }
}

#[test]
fn a_7z_of_nothing_with_an_encoded_header_extracts() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("game.7z");
    fs::write(&archive, sevenz_encoded_empty()).unwrap();
    let a = archive.to_str().unwrap();
    let out = tmp.path().join("out");
    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--yes",
            "--password",
            "pw",
        ],
        &[],
    );
    assert_ok(&run);
    assert_consumed(&archive);
}

/// A split set is judged as the one file it is. A part after an archive of
/// nothing that ends with the part before is not the set's, as after any
/// other 7z.
#[test]
fn a_split_7z_that_lists_nothing_goes_only_when_it_holds_nothing() {
    let blanked = with_start_header(sevenz_with(&sample_files()), |b| b[12..32].fill(0));
    let (a, rest) = blanked.split_at(blanked.len() / 3);
    let (b, c) = rest.split_at(rest.len() / 2);
    refused_whole(
        "split",
        &[("game.7z.001", a), ("game.7z.002", b), ("game.7z.003", c)],
        LISTS_NOTHING,
    );

    let empty = sevenz_by_7zip(EMPTY);
    refused_whole(
        "stray",
        &[("game.7z.001", &empty), ("game.7z.002", b)],
        "game.7z.002 is named as a part of",
    );

    let tmp = TempDir::new().unwrap();
    let parts = split(&empty, &tmp.path().join("game.7z"), 2);
    assert_ok(&extract(&parts[0], &tmp.path().join("out"), &[]));
    for part in &parts {
        assert_consumed(part);
    }
}

/// A run killed once every entry is out, when the archive is cut down to its
/// start header or less, goes on to the end: what is left is not taken for an
/// archive that lists nothing.
#[test]
fn a_7z_cut_to_its_start_header_resumes() {
    use std::time::{Duration, SystemTime};

    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, NtTime};

    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("game.7z");
    let mut w = ArchiveWriter::create(&archive).unwrap();
    // The folder's time and permissions are set last, after the archive's
    // last cut. FILE_ATTRIBUTE_DIRECTORY, with the Unix mode in the high bits.
    let mut folder = ArchiveEntry::new_directory("box");
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    folder.has_last_modified_date = true;
    folder.last_modified_date = NtTime::try_from(time).unwrap();
    folder.has_windows_attributes = true;
    folder.windows_attributes = 0x10 | 0x8000 | (0o040750 << 16);
    w.push_archive_entry::<&[u8]>(folder, None).unwrap();
    let files = Files::from([
        ("box/a.bin".to_string(), noise(3000, 1)),
        ("box/b.bin".to_string(), noise(3000, 2)),
    ]);
    for (name, data) in &files {
        w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
            .unwrap();
    }
    w.finish().unwrap();

    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "before-folders")]);
    assert!(aborted(&run), "{}", show(&run));
    assert!(fs::metadata(&archive).unwrap().len() <= 32);
    assert_ok(&extract(&archive, &out, &[]));
    assert_consumed(&archive);
    for (name, data) in &files {
        assert_eq!(&fs::read(out.join(name)).unwrap(), data, "{name}");
    }
}
