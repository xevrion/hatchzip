//! Tiny synthesized disk images. See fixtures/dmg/README.md.

mod common;

use common::*;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

const MULTI: &[u8] = include_bytes!("fixtures/dmg/multi.dmg");
const SEALED: &[u8] = include_bytes!("fixtures/dmg/sealed.dmg");

fn check_link(path: &Path, target: &str) {
    #[cfg(unix)]
    assert_eq!(fs::read_link(path).unwrap(), Path::new(target));
    // HatchZip stores the target as text on Windows even when the account
    // has permission to create native symlinks.
    #[cfg(not(unix))]
    {
        assert!(fs::symlink_metadata(path).unwrap().is_file());
        assert_eq!(fs::read(path).unwrap(), target.as_bytes());
    }
}

fn check_files(root: &Path) {
    let mut expected = vec![b'A'; 4096];
    expected.resize(8192, 0);
    expected.resize(10000, b'B');
    assert_eq!(fs::read(root.join("f")).unwrap(), expected);
    assert_eq!(fs::read(root.join("z")).unwrap(), vec![b'Z'; 5000]);
}

#[test]
fn keeps_the_image_and_separates_volumes() {
    for (name, bytes) in [("multi.dmg", MULTI), ("renamed.bin", SEALED)] {
        let tmp = TempDir::new().unwrap();
        let image = tmp.path().join(name);
        fs::write(&image, bytes).unwrap();
        let a = image.to_str().unwrap();
        let out = tmp.path().join("out");
        let list = hatchzip(&["list", a, "--json"], &[]);
        assert_ok(&list);
        let json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
        let archive = &json["archives"][0];
        assert_eq!(archive["format"], "dmg");
        if bytes == MULTI {
            let entries = &archive["entries"];
            assert_eq!(entries[0]["size_bytes"], 24);
            assert_eq!(entries[0]["mode"], 0o755);
            assert_eq!(entries[0]["modified_at"], "1904-01-01T00:00:00Z");
            assert_eq!(entries[1]["kind"], "symlink");
        }
        assert_ok(&hatchzip(&["test", a], &[]));
        let refused = extract(&image, &out, &[]);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--keep-archive"));
        assert_eq!(fs::read(&image).unwrap(), bytes);
        assert_no_side_files(&image);
        assert_ok(&hatchzip(
            &[
                "extract",
                a,
                "-o",
                out.to_str().unwrap(),
                "--keep-archive",
                "--keep-free",
                "0",
            ],
            &[],
        ));
        if bytes == MULTI {
            assert_eq!(
                fs::read(out.join("Volume 1/hello")).unwrap(),
                b"hello from a disk image\n"
            );
            check_link(&out.join("Volume 1/link"), "hello");
            check_files(&out.join("Volume 2"));
        } else {
            check_files(&out);
        }
        assert_eq!(fs::read(&image).unwrap(), bytes);
        assert_no_side_files(&image);
    }
}

#[test]
fn refuses_an_encrypted_apfs_volume_before_extraction() {
    let tmp = TempDir::new().unwrap();
    let image = tmp.path().join("encrypted.dmg");
    let bytes = include_bytes!("fixtures/dmg/encrypted.dmg");
    fs::write(&image, bytes).unwrap();
    let run = hatchzip(&["extract", image.to_str().unwrap(), "--keep-archive"], &[]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("encrypted APFS"));
    assert_eq!(fs::read(&image).unwrap(), bytes);
    assert_no_side_files(&image);
}

#[test]
fn reads_hdiutil_images_without_mounting_them() {
    for bytes in [
        include_bytes!("fixtures/dmg/hfs.dmg").as_slice(),
        include_bytes!("fixtures/dmg/apfs.dmg").as_slice(),
        include_bytes!("fixtures/dmg/udbz.dmg").as_slice(),
        include_bytes!("fixtures/dmg/ulmo.dmg").as_slice(),
    ] {
        let tmp = TempDir::new().unwrap();
        let image = tmp.path().join("sample.dmg");
        fs::write(&image, bytes).unwrap();
        let a = image.to_str().unwrap();
        assert_eq!(hatchzip_core::archive::detect(&image), Some("dmg"));
        let listing = hatchzip(&["list", a, "--json"], &[]);
        assert_ok(&listing);
        let json: serde_json::Value = serde_json::from_slice(&listing.stdout).unwrap();
        let entries = json["archives"][0]["entries"].as_array().unwrap();
        let file = entries.iter().find(|e| e["kind"] == "file").unwrap();
        assert_eq!(file["mode"], 0o755);
        assert_eq!(file["modified_at"], "2024-01-01T21:34:05Z");
        assert_eq!(entries.len(), 3);
        assert_ok(&hatchzip(&["test", a], &[]));
        let out = tmp.path().join("out");
        assert_ok(&hatchzip(
            &[
                "extract",
                a,
                "-o",
                out.to_str().unwrap(),
                "--keep-archive",
                "--keep-free",
                "0",
            ],
            &[],
        ));
        assert_eq!(
            fs::read(out.join("sub/hello")).unwrap(),
            b"hello from a disk image\n"
        );
        check_link(&out.join("link"), "sub/hello");
        assert_eq!(fs::read(&image).unwrap(), bytes);
        assert_no_side_files(&image);
    }
}

#[test]
fn streams_large_files_and_refuses_parent_components() {
    for (bytes, valid) in [
        (include_bytes!("fixtures/dmg/big.dmg").as_slice(), true),
        (include_bytes!("fixtures/dmg/bad.dmg").as_slice(), false),
    ] {
        let tmp = TempDir::new().unwrap();
        let image = tmp.path().join("sample.dmg");
        fs::write(&image, bytes).unwrap();
        let out = tmp.path().join("out");
        let run = hatchzip(
            &[
                "extract",
                image.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
                "--keep-archive",
                "--keep-free",
                "0",
            ],
            &[],
        );
        if valid {
            assert_ok(&run);
            assert_eq!(fs::read(out.join("large")).unwrap(), vec![b'X'; 2 << 20]);
        } else {
            assert!(!run.status.success());
            assert!(String::from_utf8_lossy(&run.stderr).contains("invalid name"));
            assert!(!out.exists());
        }
        assert_eq!(fs::read(&image).unwrap(), bytes);
        assert_no_side_files(&image);
    }
}

#[test]
fn nested_keeps_an_image_it_cannot_extract_in_place() {
    let tmp = TempDir::new().unwrap();
    let inner = zip_of(
        tmp.path(),
        "b.zip",
        &Files::from([("b.txt".to_string(), b"b".to_vec())]),
    );
    let files = Files::from([
        ("a.dmg".to_string(), MULTI.to_vec()),
        ("b.zip".to_string(), fs::read(&inner).unwrap()),
    ]);
    let archive = zip_of(tmp.path(), "outer.zip", &files);
    let out = tmp.path().join("out");

    let s = |p: &Path| p.to_str().unwrap().to_string();
    assert_ok(&hatchzip(
        &[
            "extract",
            &s(&archive),
            "-o",
            &s(&out),
            "--nested",
            "--yes",
            "--keep-free",
            "0",
        ],
        &[],
    ));

    assert_eq!(fs::read(out.join("a.dmg")).unwrap(), MULTI);
    assert_no_side_files(&out.join("a.dmg"));
    assert!(out.join("a").is_dir());
    assert!(!out.join("b.zip").exists());
    assert_eq!(fs::read(out.join("b/b.txt")).unwrap(), b"b");
}
