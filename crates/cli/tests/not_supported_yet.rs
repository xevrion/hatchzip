//! Formats HatchZip doesn't extract yet are named by their signature and
//! refused before anything is touched, instead of failing the ZIP parse
//! every unknown file falls through to. Supported formats that happen to
//! carry the same bytes still extract as before.

mod common;

use std::fs;

use common::*;
use tempfile::TempDir;

/// A UDIF trailer: `koly`, version 4, header size 512, the rest zeros.
fn koly() -> Vec<u8> {
    let mut k = vec![0u8; 512];
    k[..4].copy_from_slice(b"koly");
    k[4..8].copy_from_slice(&4u32.to_be_bytes());
    k[8..12].copy_from_slice(&512u32.to_be_bytes());
    k
}

/// An ISO 9660 image of `len` bytes with a volume descriptor at `at`.
fn iso(len: usize, at: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    b[at - 1] = 1;
    b[at..at + 5].copy_from_slice(b"CD001");
    b
}

fn refused(name: &str, bytes: &[u8], says: &str) {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join(name);
    fs::write(&archive, bytes).unwrap();
    let a = archive.to_str().unwrap();
    for run in [
        hatchzip(&["check", a], &[]),
        extract(&archive, &tmp.path().join("out"), &[]),
    ] {
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(1), "{name}: {stderr}");
        assert!(stderr.contains(says), "{name}: {stderr}");
        assert!(stderr.contains("Nothing was modified"), "{name}: {stderr}");
        assert!(!stderr.contains("EOCD"), "{name}: {stderr}");
    }
    assert_eq!(fs::read(&archive).unwrap(), bytes, "{name}");
    assert_no_side_files(&archive);
    assert!(!tmp.path().join("out").exists(), "{name}");
}

#[test]
fn a_dmg_is_refused_naming_7zip() {
    let mut dmg = noise(4096, 1);
    dmg.extend(koly());
    refused(
        "game.dmg",
        &dmg,
        "game.dmg is a disk image (.dmg), which HatchZip doesn't extract yet. 7-Zip can \
         extract it, and on macOS hdiutil attach opens it; see \
         github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified",
    );
}

#[test]
fn an_iso_is_refused_naming_7zip() {
    for at in [0x8001, 0x8801, 0x9001] {
        refused(
            "game.iso",
            &iso(0x9800, at),
            "game.iso is a disk image (.iso), which HatchZip doesn't extract yet. 7-Zip can \
             extract it; see",
        );
    }
}

#[test]
fn a_plain_lz4_is_refused_naming_lz4() {
    let mut lz4 = b"\x04\x22\x4D\x18\x64\x40\xA7".to_vec();
    lz4.extend(noise(200, 2));
    let says = "is LZ4-compressed (.lz4), which HatchZip doesn't extract yet. Decompress it \
                with lz4 -d first";
    refused("notes.lz4", &lz4, &format!("notes.lz4 {says}"));
    // The name says tar, but the bytes are LZ4.
    refused("game.tar.lz4", &lz4, &format!("game.tar.lz4 {says}"));
}

#[test]
fn a_cab_is_refused_naming_7zip() {
    let mut cab = b"MSCF\0\0\0\0".to_vec();
    cab.extend(noise(200, 3));
    refused(
        "setup.cab",
        &cab,
        "setup.cab is a cabinet file (.cab), which HatchZip doesn't extract yet. 7-Zip can \
         extract it; see",
    );
}

/// A file with no known signature still gets the ZIP parse.
#[test]
fn an_unknown_file_still_gets_the_zip_message() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("data.bin");
    fs::write(&file, noise(0x9800, 4)).unwrap();
    let run = hatchzip(&["check", file.to_str().unwrap()], &[]);
    assert_eq!(run.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("not a ZIP archive"), "{stderr}");
}

/// A ZIP, 7z and tar whose bytes hold CD001 where an ISO's volume
/// descriptor sits, and a ZIP that ends with a koly block in its comment,
/// are still what they were.
#[test]
fn supported_formats_with_the_same_bytes_are_unchanged() {
    let mut files = sample_files();
    // Stored first in the ZIP and in the tar, so CD001 lands near 32 KiB.
    files.insert("aaa.iso".into(), iso(0x9800, 0x8001));
    let tmp = TempDir::new().unwrap();
    let mut archives = vec![
        zip_of(tmp.path(), "a.zip", &files),
        sevenz_of(tmp.path(), "a.7z", &files, true),
        tar_of(tmp.path(), "a.tar", &files),
    ];

    // A ZIP comment that puts a koly block in the last 512 bytes.
    let zip = zip_of(tmp.path(), "koly.zip", &files);
    let mut bytes = fs::read(&zip).unwrap();
    let n = bytes.len();
    assert_eq!(bytes[n - 22..n - 18], *b"PK\x05\x06");
    bytes[n - 2..].copy_from_slice(&600u16.to_le_bytes());
    bytes.extend(vec![b' '; 600 - 512]);
    bytes.extend(koly());
    fs::write(&zip, bytes).unwrap();
    archives.push(zip);

    for (i, archive) in archives.iter().enumerate() {
        let out = tmp.path().join(format!("out{i}"));
        assert_ok(&hatchzip(&["check", archive.to_str().unwrap()], &[]));
        assert_ok(&extract(archive, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(archive);
    }
}

/// An ISO with a ZIP appended reads as either; HatchZip read it as a ZIP
/// before and still does.
#[test]
fn an_iso_with_a_zip_appended_extracts_as_a_zip() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let zip = fs::read(zip_of(tmp.path(), "inner.zip", &files)).unwrap();
    let mut hybrid = iso(0x9800, 0x8001);
    hybrid.extend(zip);
    let archive = tmp.path().join("hybrid.iso");
    fs::write(&archive, hybrid).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}
