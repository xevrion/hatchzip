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
fn a_trailer_without_a_property_list_is_a_damaged_dmg() {
    let mut dmg = noise(4096, 1);
    dmg.extend(koly());
    damaged("game.dmg", &dmg, "property list");
}

#[test]
fn encrypted_disk_images_are_refused() {
    for bytes in [b"encrcdsa........", b"........cdsaencr"] {
        refused("encrypted.dmg", bytes, "encrypted DMG");
    }
}

/// Refused as broken: the archive is read, so the words are its own, not
/// the "doesn't extract yet" ones.
fn damaged(name: &str, bytes: &[u8], says: &str) {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join(name);
    fs::write(&archive, bytes).unwrap();
    let a = archive.to_str().unwrap();
    for run in [
        hatchzip(&["check", a], &[]),
        extract(&archive, &tmp.path().join("out"), &[]),
    ] {
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(4), "{name}: {stderr}");
        assert!(stderr.contains(says), "{name}: {stderr}");
        assert!(stderr.contains("Nothing was modified"), "{name}: {stderr}");
        assert!(!stderr.contains("doesn't extract yet"), "{name}: {stderr}");
    }
    assert_eq!(fs::read(&archive).unwrap(), bytes, "{name}");
    assert_no_side_files(&archive);
}

/// Extracted: what comes out of it is `file` holding `data`.
fn extracts(name: &str, bytes: &[u8], file: &str, data: &[u8]) {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join(name);
    fs::write(&archive, bytes).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{name}: {stderr}");
    assert_eq!(fs::read(out.join(file)).unwrap(), data, "{name}");
}

/// An ISO is read now, so a volume descriptor with no image behind it is a
/// broken image, not one HatchZip doesn't know.
#[test]
fn an_iso_that_is_only_a_descriptor_is_damaged() {
    for at in [0x8001, 0x8801, 0x9001] {
        damaged(
            "game.iso",
            &iso(0x9800, at),
            "this disc image can't be read",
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

/// `magic` followed by noise.
fn with(magic: &[u8], seed: u64) -> Vec<u8> {
    let mut b = magic.to_vec();
    b.extend(noise(400, seed));
    b
}

/// An ar archive whose first member is `name`, holding `data`.
fn ar(name: &str, data: &[u8]) -> Vec<u8> {
    let mut b = b"!<arch>\n".to_vec();
    let header = format!(
        "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        0,
        0,
        0,
        100644,
        data.len()
    );
    assert_eq!(header.len(), 60);
    b.extend(header.as_bytes());
    b.extend(data);
    b
}

/// A cpio archive with one file, `a.txt`, in the ASCII header `magic`
/// starts with: 13 hex fields of 8 for newc and crc, 9 octal fields of 6
/// and two of 11 for odc.
fn ascii_cpio(magic: &str) -> Vec<u8> {
    let header = if magic == "070707" {
        format!("{magic}{:053}{:06o}{:011o}", 0, 6, 5)
    } else {
        format!("{magic}{}{:08X}{:08X}", "0".repeat(88), 6, 0)
    };
    let mut b = header.into_bytes();
    b.extend(b"a.txt\0hello");
    b
}

/// A binary cpio archive with one file, `a.txt`, in either byte order.
fn binary_cpio(le: bool) -> Vec<u8> {
    let fields: [u16; 13] = [0o070707, 0, 1, 0o100644, 0, 0, 1, 0, 0, 0, 6, 0, 5];
    let mut b = Vec::new();
    for f in fields {
        b.extend(if le { f.to_le_bytes() } else { f.to_be_bytes() });
    }
    b.extend(b"a.txt\0hello");
    b
}

/// An ARJ main header of type `kind`: basic header size 40, first header
/// size 30, versions 11 and 1, host 2, no flags.
fn arj(kind: u8) -> Vec<u8> {
    with(&[0x60, 0xEA, 40, 0, 30, 11, 1, 2, 0, 0, kind], 12)
}

const SEE: &str =
    "; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified";

#[test]
fn a_wim_is_refused_naming_7zip_and_wimlib() {
    refused(
        "install.wim",
        &with(b"MSWIM\0\0\0\xD0\0\0\0", 5),
        &format!(
            "install.wim is a Windows image (.wim), which HatchZip doesn't extract yet. 7-Zip or \
             wimlib can extract it{SEE}"
        ),
    );
}

#[test]
fn a_xar_or_pkg_is_refused_naming_xar_and_pkgutil() {
    let xar = with(b"xar!\0\x1C\0\x01", 6);
    for name in ["tools.xar", "Installer.pkg"] {
        refused(
            name,
            &xar,
            &format!(
                "{name} is a xar archive (.xar or .pkg), which HatchZip doesn't extract yet. \
                 xar -x extracts it, and on macOS pkgutil --expand opens a .pkg{SEE}"
            ),
        );
    }
}

#[test]
fn a_deb_extracts_its_members() {
    extracts(
        "tool.deb",
        &ar("debian-binary", b"2.0\n"),
        "debian-binary",
        b"2.0\n",
    );
}

/// A static library is an ar archive too, and extracts the same way.
#[test]
fn a_plain_ar_archive_extracts_its_members() {
    let data = noise(100, 7);
    extracts("libhello.a", &ar("hello.o/", &data), "hello.o", &data);
}

#[test]
fn an_rpm_with_no_headers_is_damaged() {
    damaged(
        "tool.rpm",
        &with(b"\xED\xAB\xEE\xDB\x03\x00\x00\x00", 8),
        "this RPM package can't be read",
    );
}

#[test]
fn every_cpio_header_is_refused_naming_cpio() {
    let says = "is a cpio archive (.cpio), which HatchZip doesn't extract yet. cpio -id or bsdtar \
                -xf extracts it";
    let mut cpio = ascii_cpio("070701");
    cpio.extend(b"cdsaencr");
    refused("initrd.cpio", &cpio, says);
    for magic in ["070701", "070702", "070707"] {
        refused(
            "initrd.cpio",
            &ascii_cpio(magic),
            &format!("initrd.cpio {says}{SEE}"),
        );
    }
    for le in [true, false] {
        refused(
            "old.cpio",
            &binary_cpio(le),
            &format!("old.cpio {says}{SEE}"),
        );
    }
}

#[test]
fn a_compress_file_is_refused_naming_uncompress() {
    let says = "is compress-compressed (.Z), which HatchZip doesn't extract yet. Decompress it with \
                uncompress or gzip -d first; if it holds a tar, HatchZip can extract that";
    let z = with(b"\x1F\x9D\x90", 9);
    refused("notes.Z", &z, &format!("notes.Z {says}{SEE}"));
    refused("game.tar.Z", &z, &format!("game.tar.Z {says}{SEE}"));
}

#[test]
fn an_lha_is_refused_naming_lha() {
    for method in [b"-lh5-", b"-lhd-"] {
        let mut lzh = vec![0x2A, 0x5C];
        lzh.extend(method);
        refused(
            "old.lzh",
            &with(&lzh, 10),
            &format!(
                "old.lzh is an LHA archive (.lzh or .lha), which HatchZip doesn't extract yet. \
                 lha x or 7-Zip can extract it{SEE}"
            ),
        );
    }
}

#[test]
fn an_arj_is_refused_naming_7zip() {
    refused(
        "old.arj",
        &arj(2),
        &format!(
            "old.arj is an ARJ archive (.arj), which HatchZip doesn't extract yet. 7-Zip or arj x can extract it{SEE}"
        ),
    );
}

/// Short or loose magics without the structure that follows them in the
/// real format still get the ZIP message, not a wrong name.
#[test]
fn magics_without_their_structure_get_the_zip_message() {
    let mut lzh_bad = vec![0x2A, 0x5C];
    lzh_bad.extend(b"-lhx-");
    let mut cpio_bad = b"070707".to_vec();
    cpio_bad.extend(b"hello, this line is just text that starts with digits and goes on");
    let mut bin_cpio_bad = binary_cpio(true);
    bin_cpio_bad[26 + 5] = b'x'; // the name has no zero byte where it ends
    for (i, bytes) in [
        with(b"\x1F\x9D\x70", 20),     // reserved bits set
        with(b"\x1F\x9D\x88", 21),     // 8-bit codes
        arj(1),                        // not a main header
        with(&[0x60, 0xEA, 0, 0], 22), // an empty basic header
        with(b"\xED\xAB\xEE\xDB\x09", 23),
        with(b"xar!\0\x1C\0\x09", 24),
        with(&lzh_bad, 25),
        cpio_bad,
        bin_cpio_bad,
    ]
    .into_iter()
    .enumerate()
    {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("data.bin");
        fs::write(&file, &bytes).unwrap();
        let run = hatchzip(&["check", file.to_str().unwrap()], &[]);
        assert_eq!(run.status.code(), Some(1), "{i}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("not a ZIP archive"), "{i}: {stderr}");
        assert!(!stderr.contains("doesn't extract yet"), "{i}: {stderr}");
    }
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

#[test]
fn tar_members_ending_in_dmg_signatures() {
    let mut encrypted = vec![0; 512];
    encrypted[504..].copy_from_slice(b"cdsaencr");
    for data in [encrypted, koly()] {
        let tmp = TempDir::new().unwrap();
        let files = Files::from([("member".into(), data)]);
        let mut bytes = tar_bytes_of(&files);
        // Stop at the last member, before the two zero blocks.
        bytes.truncate(bytes.len() - 1024);
        assert!(bytes.ends_with(&files["member"]));
        let path = tmp.path().join("cut");
        fs::write(&path, bytes).unwrap();
        assert_eq!(hatchzip_core::archive::detect(&path), Some("tar"));
        let out = tmp.path().join("out");
        assert_ok(&extract(&path, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&path);
    }
}

/// A ZIP, 7z and tar whose bytes hold CD001 where an ISO's volume
/// descriptor sits, and ZIPs with DMG signatures in their comments,
/// are still what they were.
#[test]
fn supported_formats_with_the_same_bytes_are_unchanged() {
    let mut files = sample_files();
    // Stored first in the ZIP and in the tar, so CD001 lands near 32 KiB.
    files.insert("aaa.iso".into(), iso(0x9800, 0x8001));
    // Every signature from the list, inside the archive instead of at its
    // start.
    for (name, bytes) in [
        ("b.wim", with(b"MSWIM\0\0\0", 30)),
        ("b.xar", with(b"xar!\0\x1C\0\x01", 31)),
        ("b.deb", ar("debian-binary", b"2.0\n")),
        ("b.rpm", with(b"\xED\xAB\xEE\xDB\x03\x00", 32)),
        ("b.cpio", ascii_cpio("070701")),
        ("c.cpio", binary_cpio(true)),
        ("b.Z", with(b"\x1F\x9D\x90", 33)),
        ("b.lzh", with(b"\x2A\x5C-lh5-", 34)),
        ("b.arj", arj(2)),
    ] {
        files.insert(name.into(), bytes);
    }
    let tmp = TempDir::new().unwrap();
    let mut archives = vec![
        zip_of(tmp.path(), "a.zip", &files),
        sevenz_of(tmp.path(), "a.7z", &files, true),
        tar_of(tmp.path(), "a.tar", &files),
    ];

    let mut padded = vec![b' '; 600 - 512];
    padded.extend(koly());
    for (name, comment) in [
        ("koly.zip", padded),
        ("encrypted.zip", b"cdsaencr".to_vec()),
    ] {
        let zip = zip_of(tmp.path(), name, &files);
        let mut bytes = fs::read(&zip).unwrap();
        let n = bytes.len();
        assert_eq!(bytes[n - 22..n - 18], *b"PK\x05\x06");
        bytes[n - 2..].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend(comment);
        fs::write(&zip, bytes).unwrap();
        assert_eq!(hatchzip_core::archive::detect(&zip), Some("zip"));
        archives.push(zip);
    }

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
