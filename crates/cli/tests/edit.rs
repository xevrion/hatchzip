mod common;

use common::{Secret, Split, assert_ok, hatchzip, seven_zip, split_zip_of, zip_of_stored};
use std::{
    fs,
    io::{Cursor, Read, Write},
    path::Path,
    process::Command,
};
use tempfile::tempdir;
use zip::{
    ZipArchive,
    write::{SimpleFileOptions, ZipWriter},
};

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Files added in several pieces, one of them written a second time because
/// deflate makes it larger: both stay inside the space reserved ahead of
/// the ownership trailer, and the ZIP is the same on any number of cores.
#[test]
fn large_additions_are_the_same_on_any_number_of_cores() {
    let d = tempdir().unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("kept", SimpleFileOptions::default()).unwrap();
    w.write_all(b"kept as it is").unwrap();
    let original = w.finish().unwrap().into_inner();
    let text: Vec<u8> = (0..250_000u32)
        .flat_map(|i| format!("{i} {:x}\n", i.wrapping_mul(0x9E37_79B1)).into_bytes())
        .collect();
    let noise = common::noise((2 << 20) + 77, 5);
    assert!(text.len() > 3 << 20);
    let (log, bin) = (d.path().join("log"), d.path().join("bin"));
    fs::write(&log, &text).unwrap();
    fs::write(&bin, &noise).unwrap();
    let mut first: Option<Vec<u8>> = None;
    for cores in ["1", "4"] {
        let path = d.path().join(format!("{cores}.zip"));
        fs::write(&path, &original).unwrap();
        assert_ok(&hatchzip(
            &["edit", s(&path), "--add", s(&bin), "--add", s(&log), "-y"],
            &[("HATCHZIP_CORES", cores)],
        ));
        let edited = fs::read(&path).unwrap();
        let same = *first.get_or_insert_with(|| edited.clone()) == edited;
        assert!(same, "the ZIP differs on {cores} cores");
        let mut zip = ZipArchive::new(Cursor::new(edited)).unwrap();
        for (name, data, method) in [
            ("kept", &b"kept as it is"[..], None),
            ("bin", &noise, Some(zip::CompressionMethod::Stored)),
            ("log", &text, Some(zip::CompressionMethod::Deflated)),
        ] {
            let mut e = zip.by_name(name).unwrap();
            assert!(method.is_none_or(|m| e.compression() == m), "{name}");
            let mut got = Vec::new();
            e.read_to_end(&mut got).unwrap();
            assert!(got == data, "{name} differs on {cores} cores");
        }
        for e in fs::read_dir(d.path()).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            assert!(
                ["log", "bin", "1.zip", "4.zip"].contains(&name.as_str()),
                "{name} is left"
            );
        }
    }
}

#[test]
fn stream_descriptors_comments_and_raw_data_survive() {
    for wide in [false, true] {
        let d = tempdir().unwrap();
        let path = d.path().join("stream.zip");
        let mut w = ZipWriter::new_stream(Vec::new());
        for name in ["drop.tmp", "kept", "old"] {
            w.start_file(name, SimpleFileOptions::default().large_file(wide))
                .unwrap();
            w.write_all(&[42; 5000]).unwrap();
        }
        let mut bytes = w.finish().unwrap().into_inner();
        let mut z = ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let start = z.by_index_raw(1).unwrap().header_start() as usize;
        let end = z.by_index_raw(2).unwrap().header_start() as usize;
        let raw = bytes[start..end].to_vec();
        assert!(raw.windows(4).any(|w| w == b"PK\x07\x08"));
        let cd = z.central_directory_start() as usize;
        let entry = cd
            + bytes[cd + 4..]
                .windows(4)
                .position(|w| w == b"PK\x01\x02")
                .unwrap()
            + 4;
        let next = entry
            + 4
            + bytes[entry + 4..]
                .windows(4)
                .position(|w| w == b"PK\x01\x02")
                .unwrap();
        bytes[entry + 32] = 4;
        bytes.splice(next..next, *b"note");
        let eocd = bytes.len() - 22;
        bytes[eocd + 12..eocd + 16].copy_from_slice(&((eocd - cd) as u32).to_le_bytes());
        bytes[eocd + 20] = 7;
        bytes.extend(b"archive");
        fs::write(&path, &bytes).unwrap();
        let add = d.path().join("source");
        fs::write(&add, b"added").unwrap();
        assert_ok(&hatchzip(
            &[
                "edit",
                s(&path),
                "--remove",
                "*.tmp",
                "--rename",
                "old=dir/new",
                "--add",
                &format!("{}=extra", s(&add)),
                "-y",
            ],
            &[],
        ));
        let edited = fs::read(&path).unwrap();
        assert!(edited.starts_with(&raw));
        assert!(edited.ends_with(b"archive"));
        assert!(edited.windows(8).any(|w| w == b"notePK\x01\x02"));
        let mut zip = ZipArchive::new(Cursor::new(edited)).unwrap();
        assert_eq!(zip.len(), 3);
        for (name, data) in [
            ("kept", vec![42; 5000]),
            ("dir/new", vec![42; 5000]),
            ("extra", b"added".to_vec()),
        ] {
            let mut buf = Vec::new();
            zip.by_name(name).unwrap().read_to_end(&mut buf).unwrap();
            assert_eq!(buf, data);
        }
        if let Some(tool) = seven_zip() {
            let out = Command::new(tool)
                .arg("l")
                .arg("-slt")
                .arg(&path)
                .output()
                .unwrap();
            assert_ok(&out);
            let listing = String::from_utf8_lossy(&out.stdout).replace('\\', "/");
            assert!(
                listing.contains("dir/new")
                    && listing.contains("extra")
                    && !listing.contains("drop.tmp")
            );
        }
    }
}

#[test]
fn encrypted_zip64_keeps_ciphertext_and_encrypts_additions() {
    let d = tempdir().unwrap();
    let path = d.path().join("protected.zip");
    let src = d.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a"), b"first").unwrap();
    fs::write(src.join("b"), b"second").unwrap();
    let password = Secret::new("edit");
    assert_ok(&hatchzip(
        &[
            "pack",
            s(&src),
            "-o",
            s(&path),
            "--keep-source",
            "--password",
            &password,
        ],
        &[("HATCHZIP_PACK_ZIP64", "1")],
    ));
    let bytes = fs::read(&path).unwrap();
    let mut z = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let start = z.by_index_raw(1).unwrap().header_start() as usize;
    let raw = &bytes[start..z.central_directory_start() as usize];
    let remove = z.by_index_raw(0).unwrap().name().unwrap().to_string();
    let add = d.path().join("new");
    fs::write(&add, b"third").unwrap();
    let args = [
        "edit",
        s(&path),
        "--remove",
        &remove,
        "--add",
        s(&add),
        "--yes",
    ];
    for env in [vec![], vec![("HATCHZIP_PASSWORD", "wrong")]] {
        assert!(!hatchzip(&args, &env).status.success());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    assert_ok(&hatchzip(&args, &[("HATCHZIP_PASSWORD", &password)]));
    let edited = fs::read(&path).unwrap();
    assert!(edited.starts_with(raw));
    assert!(edited.windows(4).any(|w| w == b"PK\x06\x06"));
    let mut z = ZipArchive::new(Cursor::new(edited)).unwrap();
    assert!(z.by_name("new").is_err());
    let mut data = Vec::new();
    z.by_name_decrypt("new", password.as_bytes())
        .unwrap()
        .read_to_end(&mut data)
        .unwrap();
    assert_eq!(data, b"third");
}

#[test]
fn refusals_preview_crash_and_cleanup_preserve_original() {
    let d = tempdir().unwrap();
    let files = [
        ("old".into(), b"payload".to_vec()),
        ("keep".into(), vec![1]),
    ]
    .into();
    let path = zip_of_stored(d.path(), "test.zip", &files);
    let original = fs::read(&path).unwrap();
    let temp = hatchzip_core::archive::edit::temporary(&path);
    for pair in [
        "old=../escape",
        "old=/absolute",
        "old=C:/abs",
        "old=keep",
        "old=KEEP",
        "old=keep/sub",
        "missing=new",
    ] {
        assert!(
            !hatchzip(&["edit", s(&path), "--rename", pair, "-y"], &[])
                .status
                .success()
        );
        assert_eq!(original, fs::read(&path).unwrap());
        assert!(!temp.exists());
    }
    let args = ["edit", s(&path), "--remove", "old", "--yes"];
    assert_ok(&hatchzip(
        &["edit", s(&path), "--remove", "old", "--dry-run"],
        &[],
    ));
    assert!(!temp.exists());
    assert!(
        !hatchzip(&args, &[("HATCHZIP_CRASH_AT", "edit-copy")])
            .status
            .success()
    );
    assert!(temp.exists());
    assert_eq!(original, fs::read(&path).unwrap());
    assert_ok(&hatchzip(&["edit", s(&path), "--cleanup", "--yes"], &[]));
    assert!(!temp.exists());
    assert_eq!(original, fs::read(&path).unwrap());
    let mut corrupt = original;
    let at = corrupt.windows(7).position(|w| w == b"payload").unwrap();
    corrupt[at] ^= 1;
    for bytes in [corrupt, b"not a zip".to_vec()] {
        fs::write(&path, &bytes).unwrap();
        assert!(!hatchzip(&args, &[]).status.success());
        assert_eq!(bytes, fs::read(&path).unwrap());
    }
    split_zip_of(
        d.path(),
        &files,
        &Split {
            size: 100,
            marker: b"PK\x07\x08",
            zip64: false,
            at_headers: true,
            upper: false,
        },
    );
    let last = d.path().join("game.zip");
    let before = fs::read(&last).unwrap();
    assert!(
        !hatchzip(&["edit", s(&last), "--remove", "old", "-y"], &[])
            .status
            .success()
    );
    assert_eq!(before, fs::read(last).unwrap());
}

#[test]
fn remove_every_entry_then_add_to_empty_zip() {
    let d = tempdir().unwrap();
    let path = zip_of_stored(d.path(), "all.zip", &[("old".into(), vec![1])].into());
    let temp = hatchzip_core::archive::edit::temporary(&path);
    fs::write(&temp, b"unrelated").unwrap();
    for flag in ["--remove", "--cleanup"] {
        let mut args = vec!["edit", s(&path), "-y", flag];
        if flag == "--remove" {
            args.push("**");
        }
        assert!(!hatchzip(&args, &[]).status.success());
        assert_eq!(fs::read(&temp).unwrap(), b"unrelated");
    }
    fs::remove_file(temp).unwrap();
    assert_ok(&hatchzip(
        &["edit", s(&path), "--remove", "**", "--yes"],
        &[],
    ));
    assert!(
        ZipArchive::new(fs::File::open(&path).unwrap())
            .unwrap()
            .is_empty()
    );
    let src = d.path().join("added");
    fs::write(&src, b"new").unwrap();
    assert_ok(&hatchzip(
        &["edit", s(&path), "--add", s(&src), "--yes"],
        &[],
    ));
    let mut zip = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    assert_eq!(zip.len(), 1);
    assert_eq!(zip.by_name("added").unwrap().size(), 3);
}

#[test]
fn cleanup_requires_a_matching_edit_record() {
    let d = tempdir().unwrap();
    let path = zip_of_stored(d.path(), "source.zip", &[("keep".into(), vec![1])].into());
    let temp = hatchzip_core::archive::edit::temporary(&path);
    let cleanup = || hatchzip(&["edit", s(&path), "--cleanup", "--yes"], &[]);
    for data in [vec![], b"PK".to_vec(), fs::read(&path).unwrap()] {
        fs::write(&temp, &data).unwrap();
        assert!(!cleanup().status.success());
        assert_eq!(fs::read(&temp).unwrap(), data);
    }
    fs::remove_file(&temp).unwrap();
    let crash = hatchzip(
        &["edit", s(&path), "--rename", "keep=new", "--yes"],
        &[("HATCHZIP_CRASH_AT", "edit-copy")],
    );
    assert!(common::aborted(&crash));
    // Reusing the exact inode, length and birth time must not authorize
    // deleting unrelated bytes, even on a volume with no birth time.
    let actual = fs::read(&temp).unwrap();
    let unrelated = vec![0; actual.len()];
    fs::write(&temp, &unrelated).unwrap();
    assert!(!cleanup().status.success());
    assert_eq!(fs::read(&temp).unwrap(), unrelated);
    fs::write(&temp, &actual).unwrap();
    let saved = d.path().join("saved");
    fs::rename(&temp, &saved).unwrap();
    fs::copy(&path, &temp).unwrap();
    assert!(!cleanup().status.success());
    assert_eq!(fs::read(&temp).unwrap(), fs::read(&path).unwrap());
    fs::remove_file(&temp).unwrap();
    // A byte-for-byte copy includes the token but has a different file ID.
    fs::copy(&saved, &temp).unwrap();
    assert!(!cleanup().status.success());
    assert_eq!(fs::read(&temp).unwrap(), actual);
    fs::remove_file(&temp).unwrap();
    fs::rename(saved, &temp).unwrap();
    assert_ok(&cleanup());
    assert!(!temp.exists());
    assert!(!temp.with_extension("hatchzip-edit.owner").exists());
}

#[test]
fn an_ascii_rename_keeps_a_legacy_comment_encoding() {
    let d = tempdir().unwrap();
    let path = d.path().join("legacy.zip");
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    w.start_file("old", SimpleFileOptions::default()).unwrap();
    w.write_all(b"data").unwrap();
    let mut bytes = w.finish().unwrap().into_inner();
    let cd = ZipArchive::new(Cursor::new(&bytes))
        .unwrap()
        .central_directory_start() as usize;
    bytes[7] &= !8;
    bytes[cd + 9] &= !8;
    bytes[cd + 32] = 1;
    let end = bytes.len() - 22;
    bytes[end + 12..end + 16].copy_from_slice(&((end - cd + 1) as u32).to_le_bytes());
    bytes.insert(end, 0x82);
    fs::write(&path, &bytes).unwrap();
    let rename = |pair| hatchzip(&["edit", s(&path), "--rename", pair, "--yes"], &[]);
    assert!(!rename("old=café").status.success());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_ok(&rename("old=new"));
    let edited = fs::read(&path).unwrap();
    assert_eq!(edited[7] & 8, 0);
    assert_eq!(edited[cd + 9] & 8, 0);
    assert_eq!(edited[end], 0x82);
    bytes[cd + 32] = 2;
    bytes.splice(end..end + 1, [0xc3, 0xa9]);
    bytes[end + 14..end + 18].copy_from_slice(&((end - cd + 2) as u32).to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    let out = rename("old=café");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("legacy"));
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn pending_pack_blocks_edits_until_resumed() {
    let d = tempdir().unwrap();
    let src = d.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("only"), b"only copy").unwrap();
    let path = d.path().join("pending.zip");
    let pack = [
        "pack",
        s(&src),
        "-o",
        s(&path),
        "--remove-sources",
        "--yes",
        "--keep-free",
        "0",
    ];
    assert!(common::aborted(&hatchzip(
        &pack,
        &[("HATCHZIP_CRASH_AT", "pack-after-remove")]
    )));
    assert!(!path.exists());
    let out = hatchzip(&["edit", s(&path), "--remove", "only", "--yes"], &[]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("pack --restore"),
        "{out:?}"
    );
    assert!(common::aborted(&hatchzip(
        &pack,
        &[("HATCHZIP_CRASH_AT", "pack-after-done")]
    )));
    let work = d.path().join("pending.zip.hatchzip-packing");
    let bytes = fs::read(&work).unwrap();
    assert!(!src.join("only").exists());
    let out = hatchzip(&["edit", s(&work), "--remove", "only", "--yes"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pack --restore"));
    assert_eq!(fs::read(&work).unwrap(), bytes);
    assert!(common::aborted(&hatchzip(
        &pack,
        &[("HATCHZIP_CRASH_AT", "pack-after-rename")]
    )));
    assert!(!src.join("only").exists());
    let before = fs::read(&path).unwrap();
    let refused = || {
        let out = hatchzip(&["edit", s(&path), "--remove", "only", "--yes"], &[]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("pack --restore"));
        assert_eq!(fs::read(&path).unwrap(), before);
    };
    refused();
    assert_ok(&hatchzip(&pack, &[]));
    fs::write(d.path().join("pending.zip.hatchzip-packing"), b"work").unwrap();
    refused();
}

#[test]
fn space_includes_retained_data_additions_and_reserve_before_creation() {
    let d = tempdir().unwrap();
    let path = zip_of_stored(
        d.path(),
        "space.zip",
        &[("old".into(), vec![1; 256 * 1024])].into(),
    );
    let before = fs::read(&path).unwrap();
    let add = d.path().join("added");
    fs::write(&add, vec![0; 512 * 1024]).unwrap();
    let temp = hatchzip_core::archive::edit::temporary(&path);
    for (free, options) in [
        ("0", vec!["--remove", "old", "--keep-free", "0"]),
        ("131072", vec!["--rename", "old=new", "--keep-free", "0"]),
        ("400000", vec!["--add", s(&add), "--keep-free", "0"]),
        ("1000000", vec!["--rename", "old=new"]),
        (
            "1000000",
            vec!["--rename", "old=new", "--keep-free", "900KB", "--dry-run"],
        ),
    ] {
        let mut args = vec!["edit", s(&path), "--yes"];
        args.extend(options);
        let out = hatchzip(
            &args,
            &[("HATCHZIP_FREE", free), ("HATCHZIP_CRASH_AT", "edit-copy")],
        );
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!temp.exists());
        assert!(!temp.with_extension("hatchzip-edit.owner").exists());
    }
    assert_ok(&hatchzip(
        &[
            "edit",
            s(&path),
            "--remove",
            "old",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[("HATCHZIP_FREE", "131072")],
    ));
}

#[test]
fn every_edit_preparation_crash_is_cleanable() {
    let d = tempdir().unwrap();
    let path = zip_of_stored(d.path(), "game.zip", &[("keep".into(), vec![1])].into());
    let before = fs::read(&path).unwrap();
    let temp = hatchzip_core::archive::edit::temporary(&path);
    for point in [
        "edit-created",
        "edit-header",
        "edit-trailer",
        "edit-marker",
        "edit-record",
        "edit-owned",
        "edit-ready",
        "edit-copy",
        "edit-completing",
        "edit-complete",
        "edit-truncated",
        "edit-before-rename",
    ] {
        let stopped = hatchzip(
            &["edit", s(&path), "--rename", "keep=new", "--yes"],
            &[("HATCHZIP_CRASH_AT", point)],
        );
        assert!(common::aborted(&stopped), "{point}: {stopped:?}");
        assert_eq!(
            temp.exists(),
            matches!(
                point,
                "edit-ready"
                    | "edit-copy"
                    | "edit-completing"
                    | "edit-complete"
                    | "edit-truncated"
                    | "edit-before-rename"
            ),
            "{point}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_ok(&hatchzip(&["edit", s(&path), "--cleanup", "--yes"], &[]));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1, "{point}");
    }
}

#[test]
fn cleanup_handles_both_links_before_and_during_copy() {
    let d = tempdir().unwrap();
    let path = zip_of_stored(d.path(), "game.zip", &[("keep".into(), vec![1])].into());
    let before = fs::read(&path).unwrap();
    let temp = hatchzip_core::archive::edit::temporary(&path);
    let stopped = hatchzip(
        &["edit", s(&path), "--rename", "keep=new", "--yes"],
        &[("HATCHZIP_CRASH_AT", "edit-owned")],
    );
    assert!(common::aborted(&stopped));
    let stage = fs::read_dir(d.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "init"))
        .unwrap();
    fs::hard_link(&stage, &temp).unwrap();
    assert_ok(&hatchzip(&["edit", s(&path), "--cleanup", "--yes"], &[]));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);

    // If unlink failed, both names see ZIP bytes instead of the stage header.
    let retry = ["edit", s(&path), "--rename", "keep=new", "--yes"];
    let stopped = hatchzip(&retry, &[("HATCHZIP_CRASH_AT", "edit-copy")]);
    assert!(common::aborted(&stopped));
    fs::hard_link(&temp, &stage).unwrap();
    assert_ok(&hatchzip(&["edit", s(&path), "--cleanup", "--yes"], &[]));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    assert_ok(&hatchzip(&retry, &[]));
}

#[test]
fn cleanup_requires_the_verified_bytes_after_truncation() {
    let d = tempdir().unwrap();
    let path = zip_of_stored(d.path(), "game.zip", &[("keep".into(), vec![1])].into());
    let before = fs::read(&path).unwrap();
    let temp = hatchzip_core::archive::edit::temporary(&path);
    let stopped = hatchzip(
        &["edit", s(&path), "--rename", "keep=new", "--yes"],
        &[("HATCHZIP_CRASH_AT", "edit-before-rename")],
    );
    assert!(common::aborted(&stopped));
    let mut bytes = fs::read(&temp).unwrap();
    bytes[0] ^= 1;
    fs::write(&temp, &bytes).unwrap();
    let cleanup = ["edit", s(&path), "--cleanup", "--yes"];
    assert!(!hatchzip(&cleanup, &[]).status.success());
    assert_eq!(fs::read(&temp).unwrap(), bytes);
    bytes[0] ^= 1;
    fs::write(&temp, bytes).unwrap();
    assert_ok(&hatchzip(&cleanup, &[]));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
}

#[test]
fn names_and_paths_with_an_equals_sign_can_be_edited() {
    let d = tempdir().unwrap();
    let path = d.path().join("data.zip");
    let mut w = ZipWriter::new(fs::File::create(&path).unwrap());
    w.start_file("year=2024/a.csv", SimpleFileOptions::default())
        .unwrap();
    w.write_all(b"old").unwrap();
    w.finish().unwrap();
    let alone = d.path().join("x=1.csv");
    let named = d.path().join("y=2.csv");
    fs::write(&alone, b"alone").unwrap();
    fs::write(&named, b"named").unwrap();
    assert_ok(&hatchzip(
        &[
            "edit",
            s(&path),
            "--rename",
            "year=2024/a.csv=year=2024/b.csv",
            "--add",
            s(&alone),
            &format!("{}=year=2024/c.csv", s(&named)),
            "-y",
        ],
        &[],
    ));
    let mut z = ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
    for (name, body) in [
        ("year=2024/b.csv", "old"),
        ("x=1.csv", "alone"),
        ("year=2024/c.csv", "named"),
    ] {
        let mut got = String::new();
        z.by_name(name).unwrap().read_to_string(&mut got).unwrap();
        assert_eq!(got, body);
    }
}
