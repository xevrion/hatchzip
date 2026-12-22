//! RPM packages written here with an uncompressed `newc` payload, so the
//! tests need no rpmbuild.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use tempfile::TempDir;

/// One `newc` entry: the header, the name and the data, each padded to 4.
fn newc(name: &str, mode: u32, ino: u32, nlink: u32, data: &[u8]) -> Vec<u8> {
    let fields = [
        ino,
        mode,
        0,
        0,
        nlink,
        1_709_294_400,
        data.len() as u32,
        0,
        1,
    ];
    let mut out = b"070701".to_vec();
    for f in fields {
        out.extend(format!("{f:08X}").as_bytes());
    }
    for f in [0, 0, name.len() as u32 + 1, 0] {
        out.extend(format!("{f:08X}").as_bytes());
    }
    out.extend(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

/// A package: the lead, two empty headers and `payload` uncompressed.
fn rpm_of(payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 96];
    out[..6].copy_from_slice(b"\xED\xAB\xEE\xDB\x03\x00");
    for _ in 0..2 {
        out.extend(b"\x8E\xAD\xE8\x01\0\0\0\0\0\0\0\0\0\0\0\0");
    }
    out.extend(payload);
    out.extend(newc("TRAILER!!!", 0, 0, 1, &[]));
    out
}

fn extract_kept(archive: &Path, out: &Path) {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    assert_ok(&hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    ));
}

#[test]
fn an_empty_file_with_hard_links_extracts() {
    let mut payload = Vec::new();
    for name in ["./etc/a.conf", "./etc/b.conf", "./etc/c.conf"] {
        payload.extend(newc(name, 0o100644, 7, 3, &[]));
    }
    payload.extend(newc("./etc/data", 0o100644, 8, 2, &[]));
    payload.extend(newc("./etc/data.link", 0o100644, 8, 2, b"kept\n"));
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("tool.rpm");
    fs::write(&archive, rpm_of(&payload)).unwrap();
    let out = tmp.path().join("out");
    extract_kept(&archive, &out);
    for name in ["a.conf", "b.conf", "c.conf"] {
        assert_eq!(fs::read(out.join("etc").join(name)).unwrap(), b"");
    }
    assert_eq!(fs::read(out.join("etc/data")).unwrap(), b"kept\n");
    assert_eq!(fs::read(out.join("etc/data.link")).unwrap(), b"kept\n");
}

#[test]
fn a_link_whose_file_never_comes_is_damaged() {
    let payload = newc("./etc/a.conf", 0o100644, 7, 2, &[]);
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("tool.rpm");
    let bytes = rpm_of(&payload);
    fs::write(&archive, &bytes).unwrap();
    let (a, o) = (
        archive.to_str().unwrap(),
        tmp.path().join("out").to_str().unwrap().to_string(),
    );
    let run = hatchzip(&["extract", a, "-o", &o, "--keep-archive"], &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("never holds"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

/// systemd's own package ships such names.
#[cfg(unix)]
#[test]
fn a_backslash_in_a_name_is_part_of_it() {
    let name = r"./usr/lib/systemd/system/system-systemd\x2dcryptsetup.slice";
    let payload = newc(name, 0o100644, 7, 1, b"unit\n");
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("systemd.rpm");
    fs::write(&archive, rpm_of(&payload)).unwrap();
    let out = tmp.path().join("out");
    extract_kept(&archive, &out);
    assert_eq!(fs::read(out.join(name)).unwrap(), b"unit\n");
}
