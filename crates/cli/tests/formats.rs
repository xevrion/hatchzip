//! 7z, tar and split archives, native split ZIP included, through the same
//! checks as ZIP: identical output, the archive gone, and survival of a
//! crash at every commit.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use common::*;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};
use tempfile::TempDir;

/// Solid archives pack many files into one block; this splits the sample
/// into three blocks so truncation has something to do between them.
fn build_7z(dir: &Path, files: &Files, solid: bool) -> PathBuf {
    let path = dir.join("game.7z");
    let mut w = ArchiveWriter::create(&path).unwrap();
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    let all: Vec<_> = files.iter().collect();
    if solid {
        for chunk in all.chunks(all.len().div_ceil(3)) {
            let entries = chunk
                .iter()
                .map(|(n, _)| ArchiveEntry::new_file(n))
                .collect();
            let readers = chunk
                .iter()
                .map(|(_, d)| SourceReader::new(Cursor::new(d.to_vec())))
                .collect();
            w.push_archive_entries(entries, readers).unwrap();
        }
    } else {
        for (name, data) in all {
            w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
                .unwrap();
        }
    }
    w.finish().unwrap();
    path
}

fn build_tar(dir: &Path, files: &Files) -> PathBuf {
    let mut b = tar::Builder::new(Vec::new());
    let mut dir_header = tar::Header::new_gnu();
    dir_header.set_entry_type(tar::EntryType::Directory);
    dir_header.set_mode(0o755);
    dir_header.set_size(0);
    b.append_data(&mut dir_header, "./", std::io::empty())
        .unwrap();
    b.append_data(&mut dir_header.clone(), EMPTY_DIR, std::io::empty())
        .unwrap();
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        b.append_data(&mut h, name, data.as_slice()).unwrap();
    }
    let path = dir.join("game.tar");
    fs::write(&path, b.into_inner().unwrap()).unwrap();
    path
}

fn append_pax_mtime_entry(archive: &mut tar::Builder<Vec<u8>>, name: &str, mtime: i64) {
    let suffix = format!(" mtime={mtime}\n");
    let mut length = suffix.len() + 1;

    let record = loop {
        let record = format!("{length}{suffix}");
        if record.len() == length {
            break record;
        }
        length = record.len();
    };

    let mut pax = tar::Header::new_ustar();
    pax.set_entry_type(tar::EntryType::XHeader);
    pax.set_size(record.len() as u64);
    archive
        .append_data(&mut pax, format!("PaxHeaders/{name}"), record.as_bytes())
        .unwrap();

    let mut entry = tar::Header::new_ustar();
    entry.set_size(4);
    entry.set_mode(0o644);
    entry.set_mtime(0);
    archive.append_data(&mut entry, name, &b"data"[..]).unwrap();
}

#[test]
fn list_json_supports_7z_tar_and_native_split_zip() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();

    let sevenz = build_7z(tmp.path(), &files, false);
    let tar = build_tar(tmp.path(), &files);

    let split_first = split_zip_of(tmp.path(), &files, &Split::default());
    let split_parts = split_zip_parts(&split_first);

    assert!(split_parts.len() > 1);

    let split_last = split_parts.last().unwrap();

    let sevenz_before = fs::read(&sevenz).unwrap();
    assert_json_listing(&sevenz, &sevenz);
    assert_eq!(fs::read(&sevenz).unwrap(), sevenz_before);

    let tar_before = fs::read(&tar).unwrap();
    assert_json_listing(&tar, &tar);
    assert_eq!(fs::read(&tar).unwrap(), tar_before);

    let split_before: Vec<_> = split_parts
        .iter()
        .map(|path| fs::read(path).unwrap())
        .collect();

    assert_json_listing(split_last, &split_first);

    for (path, before) in split_parts.iter().zip(split_before) {
        assert_eq!(fs::read(path).unwrap(), before);
    }
}

/// A file name over 100 bytes, which tar can only store in an extra record.
fn long_name() -> String {
    format!("game/{}/deep.txt", "very-long-folder-name".repeat(8))
}

fn tar_files() -> Files {
    let mut files = sample_files();
    files.insert(
        long_name(),
        b"long names need a GNU or pax record\n".to_vec(),
    );
    files
}

#[test]
fn extracts_non_solid_7z() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_7z(tmp.path(), &files, false);
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn extracts_solid_7z_block_by_block() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_7z(tmp.path(), &files, true);
    let out = tmp.path().join("out");

    let run = extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert_ok(&run);
    assert!(String::from_utf8_lossy(&run.stdout).contains(" 7z,"));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn resumes_7z_after_a_crash() {
    let files = sample_files();
    crash_and_resume(|d| build_7z(d, &files, false), &files, &[0, 3, 20]);
    crash_and_resume(|d| build_7z(d, &files, true), &files, &[0, 1, 2]);
}

#[test]
fn verify_first_catches_a_damaged_7z_block() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_7z(tmp.path(), &files, true);
    let mut bytes = fs::read(&archive).unwrap();
    let mid = bytes.len() / 3;
    bytes[mid] ^= 0xFF;
    fs::write(&archive, &bytes).unwrap();
    let (a, out) = (archive.to_str().unwrap(), tmp.path().join("out"));

    let run = hatchzip(
        &[
            "extract",
            a,
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--verify-first",
            "-y",
        ],
        &[],
    );
    assert!(!run.status.success());
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

#[test]
fn extracts_tar_with_long_names_and_a_dot_entry() {
    let tmp = TempDir::new().unwrap();
    let files = tar_files();
    let archive = build_tar(tmp.path(), &files);
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn resumes_tar_after_a_crash() {
    let files = tar_files();
    crash_and_resume(|d| build_tar(d, &files), &files, &[0, 5, 30]);
}

/// `tar --label` puts a name for the archive in front of its files. It is
/// no file, and GNU tar, bsdtar and 7-Zip extract the rest without it.
#[test]
fn a_labelled_tar_extracts_without_its_label() {
    let files = tar_files();
    let tar = labelled_tar_of(&files);
    crash_and_resume(
        |d| {
            let path = d.join("backup.tar");
            fs::write(&path, &tar).unwrap();
            path
        },
        &files,
        &[0, 5],
    );
    let gz = |d: &Path| {
        use std::io::Write;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        e.write_all(&tar).unwrap();
        let path = d.join("backup.tar.gz");
        fs::write(&path, e.finish().unwrap()).unwrap();
        path
    };
    let tmp = TempDir::new().unwrap();
    let archive = gz(tmp.path());
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// No tar writes a label with data, and in place that data would go with the
/// archive, so one is refused with the archive as it was.
#[test]
fn a_label_with_data_is_refused() {
    use std::io::Write;
    let mut h = tar::Header::new_gnu();
    h.set_path("backup").unwrap();
    h.set_entry_type(tar::EntryType::new(b'V'));
    h.set_size(5);
    h.set_cksum();
    let mut data = [0; 512];
    data[..5].copy_from_slice(b"hello");
    let tar = [&h.as_bytes()[..], &data, &tar_bytes_of(&tar_files())].concat();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    gz.write_all(&tar).unwrap();
    for (name, bytes) in [("backup.tar", tar), ("backup.tar.gz", gz.finish().unwrap())] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join(name);
        fs::write(&archive, &bytes).unwrap();
        let run = extract(&archive, &tmp.path().join("out"), &[]);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{name}: {stderr}");
        assert!(
            stderr.contains("'backup' is a volume label"),
            "{name}: {stderr}"
        );
        assert_eq!(fs::read(&archive).unwrap(), bytes, "{name}");
    }
}

#[cfg(unix)]
#[test]
fn tar_links_are_made_after_their_targets() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(6);
    h.set_mode(0o644);
    b.append_data(&mut h, "bin/real", &b"hello\n"[..]).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    b.append_link(&mut link, "bin/hard", "bin/real").unwrap();
    let mut sym = tar::Header::new_gnu();
    sym.set_entry_type(tar::EntryType::Symlink);
    sym.set_size(0);
    b.append_link(&mut sym, "bin/soft", "real").unwrap();
    let archive = tmp.path().join("links.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]));
    assert_eq!(fs::read(out.join("bin/hard")).unwrap(), b"hello\n");
    assert_eq!(
        fs::read_link(out.join("bin/soft")).unwrap(),
        Path::new("real")
    );
    assert_eq!(fs::read(out.join("bin/soft")).unwrap(), b"hello\n");
}

#[test]
fn list_json_reports_tar_hard_link_target() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());

    let mut file = tar::Header::new_gnu();
    file.set_size(6);
    file.set_mode(0o644);
    b.append_data(&mut file, "bin/real", &b"hello\n"[..])
        .unwrap();

    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    link.set_mode(0o644);
    b.append_link(&mut link, "bin/hard", "bin/real").unwrap();

    let archive = tmp.path().join("links.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();

    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);
    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    let entries = document["archives"][0]["entries"].as_array().unwrap();

    let hard_link = entries
        .iter()
        .find(|entry| entry["path"] == "bin/hard")
        .unwrap();

    assert_eq!(hard_link["kind"], "hard_link");
    assert_eq!(hard_link["hard_link_target"], "bin/real");
    assert_eq!(hard_link["size_bytes"], 6);
}

/// GNU tar stores a time before 1970 as a negative base-256 number.
#[test]
fn tar_keeps_a_modified_time_before_1970() {
    let tmp = TempDir::new().unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_size(4);
    h.set_mode(0o644);
    let mtime = &mut h.as_old_mut().mtime;
    mtime[..4].fill(0xff);
    mtime[4..].copy_from_slice(&(-152_391_233_i64).to_be_bytes());
    let mut b = tar::Builder::new(Vec::new());
    b.append_data(&mut h, "old.txt", &b"data"[..]).unwrap();
    let archive = tmp.path().join("old.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    let modified = fs::metadata(out.join("old.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        modified,
        std::time::UNIX_EPOCH - std::time::Duration::from_secs(152_391_233)
    );
}

/// A pax archive keeps a time the header can't hold in an `mtime` record,
/// with 0 in the header.
#[test]
fn tar_reads_the_modified_time_from_a_pax_record() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let record = b"20 mtime=-152391233\n";
    let mut pax = tar::Header::new_ustar();
    pax.set_entry_type(tar::EntryType::XHeader);
    pax.set_size(record.len() as u64);
    b.append_data(&mut pax, "PaxHeaders/old.txt", &record[..])
        .unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_size(4);
    h.set_mode(0o644);
    h.set_mtime(0);
    b.append_data(&mut h, "old.txt", &b"data"[..]).unwrap();
    let archive = tmp.path().join("pax.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    let modified = fs::metadata(out.join("old.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        modified,
        std::time::UNIX_EPOCH - std::time::Duration::from_secs(152_391_233)
    );
}

/// GNU tar and bsdtar write the fraction of a second in the `mtime` record,
/// and give it back to the file.
#[test]
fn tar_keeps_the_fraction_of_a_second_of_a_pax_time() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let record = b"28 mtime=1700000000.1234567\n";
    assert_eq!(record.len(), 28);
    let mut pax = tar::Header::new_ustar();
    pax.set_entry_type(tar::EntryType::XHeader);
    pax.set_size(record.len() as u64);
    b.append_data(&mut pax, "PaxHeaders/new.txt", &record[..])
        .unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_size(4);
    h.set_mode(0o644);
    h.set_mtime(1_700_000_000);
    b.append_data(&mut h, "new.txt", &b"data"[..]).unwrap();
    let archive = tmp.path().join("pax.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    let modified = fs::metadata(out.join("new.txt"))
        .unwrap()
        .modified()
        .unwrap();
    // 100 ns is the step NTFS keeps.
    assert_eq!(
        modified,
        std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_700)
    );
}

#[test]
fn refuses_pax_sparse_entries_in_tar_and_targz() {
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let record = b"22 GNU.sparse.major=1\n";
    let mut b = tar::Builder::new(Vec::new());
    let mut pax = tar::Header::new_ustar();
    pax.set_entry_type(tar::EntryType::XHeader);
    pax.set_size(record.len() as u64);
    b.append_data(&mut pax, "PaxHeaders/sparse.bin", &record[..])
        .unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_size(4);
    h.set_mode(0o644);
    b.append_data(&mut h, "sparse.bin", &b"data"[..]).unwrap();
    let tar_bytes = b.into_inner().unwrap();

    let tar_path = tmp.path().join("sparse.tar");
    fs::write(&tar_path, &tar_bytes).unwrap();
    let tgz_path = tmp.path().join("sparse.tar.gz");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).unwrap();
    let tgz_bytes = gz.finish().unwrap();
    fs::write(&tgz_path, &tgz_bytes).unwrap();

    for (path, orig) in [(&tar_path, &tar_bytes), (&tgz_path, &tgz_bytes)] {
        let out = extract(path, &tmp.path().join("out"), &[]);
        assert!(!out.status.success(), "{path:?} should be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("sparse"), "{stderr}");
        assert!(
            stderr.contains("The archive was not modified; GNU tar can extract it"),
            "{stderr}"
        );
        assert_eq!(&fs::read(path).unwrap(), orig);
    }
}

/// V7 tar has no folder type, so it stores a folder as a regular entry
/// whose name ends in `/`, as bsdtar still writes it with `--format v7tar`.
/// GNU tar, bsdtar and Python's tarfile all extract such an entry as a
/// folder.
#[test]
fn a_regular_tar_entry_whose_name_ends_in_a_slash_is_a_folder() {
    let tmp = TempDir::new().unwrap();
    let entries: [(&str, &[u8]); 4] = [
        ("./", b""),
        ("game/", b""),
        ("game/saves/", b""),
        ("game/readme.txt", b"hello\n"),
    ];
    let mut b = tar::Builder::new(Vec::new());
    for (name, data) in entries {
        let mut h = tar::Header::new_old();
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        b.append_data(&mut h, name, data).unwrap();
    }
    let tar_bytes = b.into_inner().unwrap();

    let tar_path = tmp.path().join("v7.tar");
    fs::write(&tar_path, &tar_bytes).unwrap();
    let tgz_path = tmp.path().join("v7.tar.gz");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).unwrap();
    fs::write(&tgz_path, gz.finish().unwrap()).unwrap();

    for (path, out) in [(&tar_path, "out-tar"), (&tgz_path, "out-tgz")] {
        let out = tmp.path().join(out);
        assert_ok(&extract(path, &out, &[]));
        assert!(out.join("game/saves").is_dir());
        assert_eq!(fs::read(out.join("game/readme.txt")).unwrap(), b"hello\n");
        assert_consumed(path);
    }
}

/// GNU tar's `--listed-incremental` stores each folder as a dumpdir entry
/// (type `D`) whose data lists what the folder held, for a later restore to
/// compare. GNU tar and bsdtar extract it as a folder and skip that list.
#[test]
fn a_gnu_dumpdir_entry_is_a_folder() {
    let tmp = TempDir::new().unwrap();
    let entries: [(&str, &[u8], u8); 4] = [
        ("game/", b"Dsaves\0Yreadme.txt\0\0", b'D'),
        ("game/saves/", b"Yslot1.sav\0\0", b'D'),
        ("game/readme.txt", b"hello\n", b'0'),
        ("game/saves/slot1.sav", b"level 3\n", b'0'),
    ];
    let mut b = tar::Builder::new(Vec::new());
    for (name, data, kind) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::new(kind));
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        b.append_data(&mut h, name, data).unwrap();
    }
    let tar_bytes = b.into_inner().unwrap();

    let tar_path = tmp.path().join("incremental.tar");
    fs::write(&tar_path, &tar_bytes).unwrap();
    let tgz_path = tmp.path().join("incremental.tar.gz");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes).unwrap();
    fs::write(&tgz_path, gz.finish().unwrap()).unwrap();

    for (path, out) in [(&tar_path, "out-tar"), (&tgz_path, "out-tgz")] {
        let out = tmp.path().join(out);
        assert_ok(&extract(path, &out, &[]));
        assert!(out.join("game/saves").is_dir());
        assert_eq!(fs::read(out.join("game/readme.txt")).unwrap(), b"hello\n");
        assert_eq!(
            fs::read(out.join("game/saves/slot1.sav")).unwrap(),
            b"level 3\n"
        );
        assert_consumed(path);
    }
}

#[test]
fn list_json_handles_pax_timestamps_outside_rfc3339_range() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());

    append_pax_mtime_entry(&mut b, "future.txt", 900_000_000_000);
    append_pax_mtime_entry(&mut b, "old.txt", -152_391_233);

    let archive = tmp.path().join("timestamps.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();

    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);
    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    let entries = document["archives"][0]["entries"].as_array().unwrap();

    let future = entries
        .iter()
        .find(|entry| entry["path"] == "future.txt")
        .unwrap();

    let old = entries
        .iter()
        .find(|entry| entry["path"] == "old.txt")
        .unwrap();

    assert!(future["modified_at"].is_null());
    assert_eq!(old["modified_at"], "1965-03-04T05:06:07Z");
}

/// A hard link is copied where the filesystem can't link, so the space check
/// counts it at its file's size, even when the link comes first.
#[test]
fn tar_links_before_their_targets_count_at_the_target_size() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    b.append_link(&mut link, "copy.bin", "big.bin").unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_size(1_000_000);
    h.set_mode(0o644);
    b.append_data(&mut h, "big.bin", &noise(1_000_000, 1)[..])
        .unwrap();
    let bytes = b.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&bytes).unwrap();

    for (name, bytes) in [("links.tar", bytes), ("links.tar.gz", gz.finish().unwrap())] {
        let archive = tmp.path().join(name);
        fs::write(&archive, bytes).unwrap();
        let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
        assert_ok(&check);
        let stdout = String::from_utf8_lossy(&check.stdout);
        let needs = stdout
            .lines()
            .find(|l| l.contains("standard extraction needs"))
            .unwrap_or_else(|| panic!("{stdout}"));
        // Two copies of the 1 MB file, not one, and the run's own files,
        // about 0.2 MB: the journal, with room for a resume point, twice.
        assert!(needs.ends_with(" 2.2 MB"), "{name}: {needs}");
    }
}

#[test]
fn refuses_tar_paths_that_escape() {
    let tmp = TempDir::new().unwrap();
    let mut raw = tar::Header::new_gnu();
    raw.set_size(4);
    raw.set_mode(0o644);
    // set_path refuses "..", so the name is written into the header by hand.
    raw.as_old_mut().name[..13].copy_from_slice(b"../escape.txt");
    raw.set_cksum();
    let mut bytes = raw.as_bytes().to_vec();
    bytes.extend(b"nope");
    bytes.resize(512 * 4, 0);
    let archive = tmp.path().join("evil.tar");
    fs::write(&archive, &bytes).unwrap();

    let run = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(!run.status.success());
    assert!(!tmp.path().join("escape.txt").exists());
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

/// A `\` in a tar name is part of the name, as `tar` reads it: systemd's
/// unit files have one. Read as a folder, the first two files here would
/// also land on one path.
#[cfg(unix)]
#[test]
fn a_backslash_in_a_tar_name_is_part_of_it() {
    const UNIT: &str = r"system/dev-disk-by\x2duuid.swap";
    let files = Files::from([
        (UNIT.to_string(), b"unit".to_vec()),
        ("system/dev-disk-by/x2duuid.swap".into(), b"file".to_vec()),
        ("system/z.txt".into(), noise(20_000, 3)),
    ]);
    type Build = fn(&Path, &str, &Files) -> PathBuf;
    let builds: [(Build, &str); 4] = [
        (tar_of, "root.tar"),
        (targz_of, "root.tar.gz"),
        (tarxz_of, "root.tar.xz"),
        (tarzst_of, "root.tar.zst"),
    ];
    for (build, name) in builds {
        crash_and_resume(|d| build(d, name, &files), &files, &[0]);

        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), name, &files);
        let a = archive.to_str().unwrap();
        let run = hatchzip(&["list", a, "--json"], &[]);
        assert_ok(&run);
        let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        let listed = document["archives"][0]["entries"].as_array().unwrap();
        assert!(listed.iter().any(|e| e["path"] == UNIT), "{listed:?}");

        // The name as listed picks the entry.
        let out = tmp.path().join("one");
        let o = out.to_str().unwrap();
        let args = ["extract", a, "-o", o, "--keep-archive", "--only", UNIT];
        assert_ok(&hatchzip(&args, &[]));
        assert_eq!(fs::read(out.join(UNIT)).unwrap(), b"unit");
        assert!(!out.join("system/dev-disk-by").exists());
    }
}

/// A hard link names its target the same way.
#[cfg(unix)]
#[test]
fn a_tar_link_to_a_name_with_a_backslash_is_made() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(6);
    h.set_mode(0o644);
    b.append_data(&mut h, r"a\x2db", &b"hello\n"[..]).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    b.append_link(&mut link, r"c\x2dd", r"a\x2db").unwrap();
    let archive = tmp.path().join("links.tar");
    fs::write(&archive, b.into_inner().unwrap()).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join(r"a\x2db")).unwrap(), b"hello\n");
    assert_eq!(fs::read(out.join(r"c\x2dd")).unwrap(), b"hello\n");
}

fn split_into(dir: &Path, archive: PathBuf, parts: usize) -> PathBuf {
    let bytes = fs::read(&archive).unwrap();
    fs::remove_file(&archive).unwrap();
    split(&bytes, &dir.join(archive.file_name().unwrap()), parts).remove(0)
}

/// A file named like the next part of a `.7z.001`, `.zip.001` or `.tar.001`
/// set that starts past where the archive's own data ends, such as a part
/// left from another download, is not taken into the set: `check` and
/// `extract` stop with every part, that file included, as it was.
#[test]
fn a_stray_file_past_the_end_of_a_split_set_is_refused() {
    let files = sample_files();
    type Build = fn(&Path, &Files) -> PathBuf;
    let builds: [(Build, &str); 3] = [
        (
            |d, f| sevenz_of(d, "game.7z", f, true),
            "the archive ends before it",
        ),
        (
            |d, f| zip_of(d, "game.zip", f),
            "the archive ends before it",
        ),
        (
            |d, f| tar_of(d, "game.tar", f),
            "it holds data after the tar's end",
        ),
    ];
    for (build, why) in builds {
        let tmp = TempDir::new().unwrap();
        let first = split_into(tmp.path(), build(tmp.path(), &files), 4);
        let base = first.to_str().unwrap().strip_suffix(".001").unwrap();
        let stray = PathBuf::from(format!("{base}.005"));
        fs::write(&stray, b"stale-data").unwrap();
        let before = snapshot(&first);
        assert_eq!(before.len(), 5);
        let out = tmp.path().join("out");
        let (a, o) = (first.to_str().unwrap(), out.to_str().unwrap());
        for run in [
            hatchzip(&["check", a, "-o", o], &[]),
            extract(&first, &out, &[]),
        ] {
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(!run.status.success(), "should have been refused: {stderr}");
            assert!(stderr.contains(why), "{stderr}");
            assert!(stderr.contains("Nothing was modified"), "{stderr}");
        }
        assert_unchanged(&before);
        assert_no_side_files(&first);
        assert!(!out.exists());

        // With the stray file gone, the set is extracted as usual.
        fs::remove_file(&stray).unwrap();
        assert_ok(&extract(&first, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&first);
    }
}

/// A tar's last part can hold nothing but the zeros after its last entry:
/// the end blocks and the padding to a whole record. That part belongs to
/// the set and is extracted and removed with it, and so is an empty part
/// after it, which holds nothing to lose. More zeros than any record pads
/// to are not the tar's.
#[test]
fn a_tar_part_of_only_end_zeros_belongs_to_the_set() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let mut bytes = tar_bytes_of(&files);
    bytes.resize(bytes.len().next_multiple_of(10240) + 10240, 0);
    let cut = bytes.len() - 10240;
    let first = tmp.path().join("game.tar.001");
    fs::write(&first, &bytes[..cut]).unwrap();
    fs::write(tmp.path().join("game.tar.002"), &bytes[cut..]).unwrap();
    fs::write(tmp.path().join("game.tar.003"), b"").unwrap();
    let too_long = tmp.path().join("game.tar.004");
    fs::write(&too_long, vec![0; (1 << 20) + 1]).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&first, &out, &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("game.tar.004 is named as a part"),
        "{stderr}"
    );
    assert!(!out.exists());

    fs::remove_file(&too_long).unwrap();
    assert_ok(&extract(&first, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&first);
    assert!(!tmp.path().join("game.tar.002").exists());
    assert!(!tmp.path().join("game.tar.003").exists());
}

#[test]
fn split_archives_lose_a_volume_at_a_time() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let built = build_7z(tmp.path(), &files, false);
    let first = split_into(tmp.path(), built, 4);
    let last = first.with_extension("004");
    assert!(last.exists());

    // Late enough that big.pak, which spans most of the set, is committed.
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-extract"),
        ("HATCHZIP_CRASH_AFTER", "45"),
    ];
    assert!(
        !extract(&first, &tmp.path().join("out"), &env)
            .status
            .success()
    );
    // Exactly the volumes wholly past the committed length are gone.
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&side_files(&first)[0]).unwrap()).unwrap();
    let committed = journal["committed_len"].as_u64().unwrap();
    let mut start = 0;
    for (path, len) in journal["parts"].as_array().unwrap().iter().map(|p| {
        (
            PathBuf::from(p[0].as_str().unwrap()),
            p[1].as_u64().unwrap(),
        )
    }) {
        let expect = start < committed;
        assert_eq!(path.exists(), expect, "{} existence", path.display());
        start += len;
    }
    assert!(!last.exists(), "the last volume should be deleted by now");

    assert_ok(&extract(&first, &tmp.path().join("out"), &[]));
    assert_tree(&tmp.path().join("out"), &files);
    assert_consumed(&first);
    for n in 2..=4 {
        assert!(!first.with_extension(format!("{n:03}")).exists());
    }
}

#[test]
fn split_zip_resumes_across_volume_boundaries() {
    let files = sample_files();
    let build = |d: &Path| {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default();
        zip.add_directory(format!("{EMPTY_DIR}/"), opts).unwrap();
        for (name, data) in &files {
            zip.start_file(name, opts).unwrap();
            zip.write_all(data).unwrap();
        }
        let path = d.join("game.zip");
        fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
        // Five volumes put boundaries inside the 3 MB entry and the index.
        split_into(d, path, 5)
    };
    crash_and_resume(build, &files, &[0, 2, 25]);
}

#[test]
fn any_volume_name_finds_the_whole_set() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let first = split_into(tmp.path(), build_7z(tmp.path(), &files, true), 3);
    let second = first.with_extension("002");
    let out = tmp.path().join("out");

    assert_ok(&extract(&second, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&first);
}

/// Compressed tars have their own suites; damaged streams and unsupported
/// formats are refused without changing the archive.
#[test]
fn compressed_tar_streams_are_refused_without_touching_them() {
    let tmp = TempDir::new().unwrap();
    for (name, bytes, says) in [
        (
            "game.tar.zst",
            &b"\x28\xB5\x2F\xFDpretend zstd"[..],
            "zstd stream's structure",
        ),
        (
            "game.tar.xz",
            &b"\xFD7zXZ\x00pretend xz"[..],
            "xz stream's structure",
        ),
        ("game.tar.bz2", &b"BZh9pretend bzip2"[..], "bzip2"),
        (
            "zeros.tar.bz2",
            &[0; 32][..],
            "does not start like a bzip2-compressed tar archive",
        ),
        (
            "game.tar.gz",
            &b"\x1F\x8B\x08\x00pretend gzip"[..],
            "compressed",
        ),
    ] {
        let archive = tmp.path().join(name);
        fs::write(&archive, bytes).unwrap();
        let run = extract(&archive, &tmp.path().join("out"), &[]);
        assert!(!run.status.success(), "{name}");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains(says), "{name}: {stderr}");
        if name == "game.tar.bz2" || name == "game.tar.zst" {
            assert_eq!(run.status.code(), Some(4), "{name}: reported as damaged");
        }
        assert_eq!(fs::read(&archive).unwrap(), bytes, "{name}");
        assert!(!side_files(&archive)[0].exists());
    }
}

/// Bzip2 is found by its signature, so a ZIP behind a bzip2 tar name still
/// extracts as a ZIP.
#[test]
fn a_zip_with_a_bzip2_tar_name_extracts_as_a_zip() {
    for name in ["game.tbz2", "game.tbz", "game.tar.bz2"] {
        let tmp = TempDir::new().unwrap();
        let files = sample_files();
        let archive = zip_of(tmp.path(), name, &files);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        assert_tree(&out, &files);
        assert_consumed(&archive);
    }
}

/// Only the file's own name counts for `.tar` fallback, and ZIP magic wins
/// over `.tar.` in the filename.
#[test]
fn a_zip_inside_a_tar_named_folder_or_named_tar_zip_extracts() {
    let files = sample_files();

    // Plain ZIP inside a folder whose name contains `.tar.`.
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("backup.tar.old");
    fs::create_dir(&dir).unwrap();
    let archive = zip_of(&dir, "game.zip", &files);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);

    // Self-extracting ZIP inside a folder whose name contains `.tar.`.
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("backup.tar.old");
    fs::create_dir(&dir).unwrap();
    let plain = zip_of(tmp.path(), "plain.zip", &files);
    let mut sfx = b"MZ pretend this is a self-extracting exe stub".repeat(30);
    sfx.extend(fs::read(&plain).unwrap());
    fs::remove_file(&plain).unwrap();
    let archive = dir.join("setup.exe");
    fs::write(&archive, sfx).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);

    // ZIP whose own filename contains `.tar.`.
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "backup.tar.zip", &files);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn split_archives_verified_by_sfv_extract_successfully() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let built = build_7z(tmp.path(), &files, false);
    let first = split_into(tmp.path(), built, 3);
    let v1 = &first;
    let v2 = first.with_extension("002");
    let v3 = first.with_extension("003");
    assert!(v1.exists() && v2.exists() && v3.exists());

    let crc1 = crc32fast::hash(&fs::read(v1).unwrap());
    let crc2 = crc32fast::hash(&fs::read(&v2).unwrap());
    let crc3 = crc32fast::hash(&fs::read(&v3).unwrap());

    let sfv_content = format!(
        "; Generated SFV\r\ngame.7z.001 {crc1:08X}\r\ngame.7z.002 {crc2:08X}\r\ngame.7z.003 {crc3:08X}\r\n"
    );
    let sfv_path = tmp.path().join("game.7z.sfv");
    fs::write(&sfv_path, sfv_content).unwrap();

    let out = tmp.path().join("out");
    let run = extract(&first, &out, &[]);
    assert_ok(&run);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains("volumes verified against game.7z.sfv"),
        "{stdout}"
    );
    assert_tree(&out, &files);
    assert_consumed(&first);
}

#[test]
fn damaged_volume_stopped_by_sfv_before_modifying_anything() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let built = build_7z(tmp.path(), &files, false);
    let first = split_into(tmp.path(), built, 3);
    let before = snapshot(&first);

    let v1 = &first;
    let v2 = first.with_extension("002");
    let v3 = first.with_extension("003");

    let crc1 = crc32fast::hash(&fs::read(v1).unwrap());
    let crc2 = crc32fast::hash(&fs::read(&v2).unwrap()) ^ 0xFFFF_FFFF;
    let crc3 = crc32fast::hash(&fs::read(&v3).unwrap());

    let sfv_content = format!(
        "; Generated SFV\r\ngame.7z.001 {crc1:08X}\r\ngame.7z.002 {crc2:08X}\r\ngame.7z.003 {crc3:08X}\r\n"
    );
    let sfv_path = tmp.path().join("game.7z.sfv");
    fs::write(&sfv_path, sfv_content).unwrap();

    let out = tmp.path().join("out");
    let run = extract(&first, &out, &[]);
    assert!(!run.status.success());
    assert_eq!(run.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("game.7z.002 does not match its CRC-32 in game.7z.sfv"),
        "{stderr}"
    );
    assert!(stderr.contains("Nothing was modified"), "{stderr}");

    assert_unchanged(&before);
    assert_no_side_files(&first);
}

#[test]
fn missing_volume_in_sfv_stopped_before_modifying_anything() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let built = build_7z(tmp.path(), &files, false);
    let first = split_into(tmp.path(), built, 2);
    let before = snapshot(&first);

    let v1 = &first;
    let v2 = first.with_extension("002");

    let crc1 = crc32fast::hash(&fs::read(v1).unwrap());
    let crc2 = crc32fast::hash(&fs::read(&v2).unwrap());

    let sfv_content = format!(
        "; Generated SFV\r\ngame.7z.001 {crc1:08X}\r\ngame.7z.002 {crc2:08X}\r\ngame.7z.003 12345678\r\n"
    );
    let sfv_path = tmp.path().join("game.7z.sfv");
    fs::write(&sfv_path, sfv_content).unwrap();

    let out = tmp.path().join("out");
    let run = extract(&first, &out, &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains("game.7z.003 listed in game.7z.sfv is missing"),
        "{stderr}"
    );
    assert!(stderr.contains("Nothing was modified"), "{stderr}");

    assert_unchanged(&before);
    assert_no_side_files(&first);
}

/// A volume listed in an `.sfv` that sits past a gap in the set is never
/// read, since volume discovery stops at the first missing one. The run
/// used to go on and claim every checksum matched; it is refused instead.
#[test]
fn a_volume_after_a_gap_in_sfv_stopped_before_modifying_anything() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let whole = tar_of(tmp.path(), "game.tar", &files);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    // The whole tar in `.001`, so it opens as the volumes that are there,
    // and `.007` on disk with `.002` to `.006` gone: far enough past the
    // gap that opening the set doesn't look that far, so only the .sfv
    // names it.
    let first = tmp.path().join("game.tar.001");
    fs::write(&first, &bytes).unwrap();
    let later = tmp.path().join("game.tar.007");
    let junk = bytes[bytes.len() - 4096..].to_vec();
    fs::write(&later, &junk).unwrap();

    let crc1 = crc32fast::hash(&bytes);
    let crc3 = crc32fast::hash(&junk);
    fs::write(
        tmp.path().join("game.tar.sfv"),
        format!("; Generated SFV\r\ngame.tar.001 {crc1:08X}\r\ngame.tar.007 {crc3:08X}\r\n"),
    )
    .unwrap();

    let before = snapshot(&first);
    let out = tmp.path().join("out");
    let run = extract(&first, &out, &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        stderr.contains(
            "game.tar.007 listed in game.tar.sfv comes after game.tar.002, which is missing"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("Nothing was modified"), "{stderr}");

    assert_unchanged(&before);
    assert_no_side_files(&first);
}

/// `:` is a normal name character outside Windows, like in a file named
/// after a time. zip 9.5 reads a later `c:` component, as in Wine's
/// `dosdevices/c:`, as a drive on every system, so ZIP gets that name too.
#[test]
fn names_with_a_colon_extract_outside_windows() {
    let mut files = Files::new();
    files.insert("notes/meeting 10:30.txt".into(), b"agenda".to_vec());
    for (i, build) in [
        |d: &Path, f: &Files| sevenz_of(d, "notes.7z", f, false),
        |d: &Path, f: &Files| tar_of(d, "notes.tar", f),
    ]
    .iter()
    .enumerate()
    {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path(), &files);
        let out = tmp.path().join("out");
        let run = extract(&archive, &out, &[]);
        if cfg!(windows) {
            assert!(!run.status.success(), "{i}");
        } else {
            assert_ok(&run);
            assert_tree(&out, &files);
        }
    }

    files.insert("wine/dosdevices/c:/x.txt".into(), b"wine".to_vec());
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "notes.zip", &files);
    let before = fs::read(&archive).unwrap();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    if cfg!(windows) {
        assert!(!run.status.success(), "zip");
        assert_eq!(fs::read(&archive).unwrap(), before, "zip");
    } else {
        assert_ok(&run);
        assert_tree(&out, &files);
    }
}

// Native split ZIP: `game.z01`, `game.z02`, ..., `game.zip`, as Info-ZIP
// `zip -s`, WinZip and WinRAR write it. Unlike a `.zip.001` byte split, its
// index is in the last segment and every offset in it is a segment number
// and an offset inside that segment. Sets come from `split_zip_segments`,
// which rewrites a ZIP from the zip crate the way `zip -s` lays one out,
// and from Info-ZIP itself where it is installed.

/// The stub journal next to the `.zip` that keeps older builds away.
fn stub_of(first: &Path) -> PathBuf {
    let name = first.file_name().unwrap().to_str().unwrap();
    let upper = name.ends_with(".Z01");
    let zip = split_zip_name(
        first.parent().unwrap(),
        &name[..name.len() - 4],
        1,
        2,
        upper,
    );
    PathBuf::from(format!("{}.hatchzip", zip.display()))
}

/// Every segment, the side files and the stub are gone.
fn assert_split_gone(first: &Path) {
    let left = split_zip_parts(first);
    assert!(left.is_empty(), "segments left: {left:?}");
    assert_consumed(first);
    assert!(
        !stub_of(first).exists(),
        "{} is left",
        stub_of(first).display()
    );
}

fn zip_bytes_of(files: &Files) -> Vec<u8> {
    let tmp = TempDir::new().unwrap();
    fs::read(zip_of(tmp.path(), "whole.zip", files)).unwrap()
}

/// The offset in a `split_zip_segments` set, marker included, where the
/// central directory of `zip` starts and ends, and where the local header
/// of `name` starts.
fn layout(bytes: &[u8], marker: usize, name: &str) -> (usize, usize, usize) {
    let eocd = bytes.len() - 22;
    let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
    let (size, at) = (word(eocd + 12), word(eocd + 16));
    let mut z = zip::ZipArchive::new(Cursor::new(bytes.to_vec())).unwrap();
    let header = z.by_name(name).unwrap().header_start() as usize;
    (marker + at, marker + at + size, marker + header)
}

#[test]
fn extracts_a_native_split_zip() {
    let files = sample_files();
    let bytes = zip_bytes_of(&files);
    let (cd_start, cd_end, big) = layout(&bytes, 4, "game/data/big.pak");
    let small = layout(&bytes, 4, "game/data/small.pak").2;
    let splits = [
        ("default", Split::default()),
        (
            "PK00",
            Split {
                marker: b"PK00",
                ..Split::default()
            },
        ),
        (
            "no marker",
            Split {
                marker: b"",
                ..Split::default()
            },
        ),
        (
            "ZIP64 fields",
            Split {
                zip64: true,
                ..Split::default()
            },
        ),
        (
            "upper case",
            Split {
                upper: true,
                ..Split::default()
            },
        ),
        (
            "one entry per segment",
            Split {
                at_headers: true,
                ..Split::default()
            },
        ),
        // A boundary inside the central directory, and one inside a local
        // header: the first segment ends ten bytes into big.pak's.
        (
            "index across segments",
            Split {
                size: (cd_start + cd_end) / 2 / 10,
                ..Split::default()
            },
        ),
        (
            "header across segments",
            Split {
                size: big + 10,
                ..Split::default()
            },
        ),
        // A segment that ends exactly where small.pak's header starts.
        (
            "header at a boundary",
            Split {
                size: small,
                ..Split::default()
            },
        ),
    ];
    for (what, split) in splits {
        let tmp = TempDir::new().unwrap();
        let first = write_split_zip(
            tmp.path(),
            "game",
            &split_zip_segments(&bytes, &split),
            split.upper,
        );
        assert!(split_zip_parts(&first).len() >= 2, "{what}");
        let out = tmp.path().join("out");
        let run = extract(&first, &out, &[("HATCHZIP_BATCH_ENTRIES", "3")]);
        assert_ok(&run);
        assert_tree(&out, &files);
        assert_split_gone(&first);
    }
}

fn refuse_stray_part(dir: &Path, name: &str, first: &str, last: &str) {
    let given = dir.join(name);
    fs::write(&given, b"not a member").unwrap();
    let before: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let names: Vec<_> = before
        .iter()
        .map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_owned())
        .collect();
    let held = hatchzip_core::archive::storage::held_volume_names(name, &names);
    let located = hatchzip_core::session::locate(&given);
    let run = extract(&given, &dir.join("out"), &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{name} extracted the other set");
    assert_unchanged(&before);
    assert_eq!(fs::read_dir(dir).unwrap().count(), before.len());
    assert!(located.is_err());
    assert!(held.is_err());
    for text in [name, "is not part of", first, last] {
        assert!(stderr.contains(text), "{stderr}");
    }
}

fn stray_numbered_part(name: &str, first: &str, last: &str) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let archive = zip_of(dir, "game.zip", &sample_files());
    let part = split_up(&archive, 2);
    if part != dir.join(first) {
        fs::rename(part.with_extension("002"), dir.join(last)).unwrap();
        fs::rename(part, dir.join(first)).unwrap();
    }
    refuse_stray_part(dir, name, first, last);
}

#[test]
fn split_part_beyond_the_gap_lookahead_is_refused() {
    stray_numbered_part("game.zip.008", "game.zip.001", "game.zip.002");
}

#[test]
fn split_part_zero_is_refused() {
    stray_numbered_part("game.zip.000", "game.zip.001", "game.zip.002");
}

#[test]
fn split_part_outside_a_four_digit_set_is_refused() {
    stray_numbered_part("game.zip.1000", "game.zip.0001", "game.zip.0002");
}

#[test]
fn split_zip_segment_after_a_gap_is_refused() {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([("data".into(), noise(300_000, 1))]);
    split_zip_of(tmp.path(), &files, &Split::default());
    refuse_stray_part(tmp.path(), "game.z05", "game.z01", "game.zip");
}

#[test]
fn split_zip_membership_follows_the_folders_case_rules() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = Files::from([("data".into(), noise(300_000, 1))]);
    split_zip_of(dir, &files, &Split::default());
    let mixed = dir.join("game.ZiP");
    if mixed.exists() {
        let out = dir.join("out");
        assert_ok(&extract(&mixed, &out, &[]));
        assert_tree(&out, &files);
    } else {
        fs::write(&mixed, b"not a member").unwrap();
        let before: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        let names: Vec<_> = before
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        let held = hatchzip_core::archive::storage::held_volume_names("game.ZiP", &names);
        let located = hatchzip_core::session::locate(&mixed);
        let run = extract(&mixed, &dir.join("out"), &[]);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "game.ZiP extracted the other set");
        assert_unchanged(&before);
        assert_eq!(fs::read_dir(dir).unwrap().count(), before.len());
        assert!(located.is_err());
        assert!(held.is_err());
        for text in [
            "game.ZiP",
            "game.zip",
            "are both named as one volume",
            "Nothing was modified",
        ] {
            assert!(stderr.contains(text), "{stderr}");
        }
    }
}

#[cfg(feature = "rar")]
#[test]
fn rar_volume_after_a_gap_is_refused() {
    let tmp = TempDir::new().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5");
    for entry in fs::read_dir(fixtures).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_str().unwrap().replace("part", "part0");
        fs::copy(entry.path(), tmp.path().join(name)).unwrap();
    }
    refuse_stray_part(
        tmp.path(),
        "set.part10.rar",
        "set.part01.rar",
        "set.part07.rar",
    );
}

#[test]
fn split_archive_named_by_its_second_part_extracts_in_place() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let first = split_up(&zip_of(tmp.path(), "game.zip", &files), 2);
    let second = first.with_extension("002");
    let out = tmp.path().join("out");
    assert_ok(&extract(&second, &out, &[]));
    assert_tree(&out, &files);
    assert!(!first.exists() && !second.exists());
}

#[test]
fn every_segment_name_finds_a_native_split_zip() {
    let files = sample_files();
    for pick in ["z01", "z03", "zip"] {
        let tmp = TempDir::new().unwrap();
        let first = split_zip_of(tmp.path(), &files, &Split::default());
        let given = first.with_extension(pick);
        assert!(given.exists(), "{pick}");
        let out = tmp.path().join("out");
        assert_ok(&extract(&given, &out, &[]));
        assert_tree(&out, &files);
        assert_split_gone(&first);
    }

    // Without -o, `game.z01` extracts into `game`, as `game.zip` would.
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let a = first.to_str().unwrap();
    assert_ok(&hatchzip(&["extract", a, "--keep-free", "0", "--yes"], &[]));
    assert_tree(&tmp.path().join("game"), &files);
    assert_split_gone(&first);
}

/// What a shell's `game.z*` gives, half way through an extraction: every
/// segment and the progress files, which all count as the one archive.
#[test]
fn a_glob_over_a_half_extracted_split_zip_counts_it_once() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let out = tmp.path().join("out");
    let crashed = extract(
        &first,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(!crashed.status.success());
    let [journal, tail] = side_files(&first);
    // A resume resolves against the original set, even after some segments are gone.
    let stray = first.with_extension("z999");
    fs::write(&stray, b"unrelated").unwrap();
    assert!(hatchzip_core::session::locate(&stray).is_err());
    fs::remove_file(stray).unwrap();
    let mut names: Vec<String> = split_zip_parts(&first)
        .iter()
        .chain([&journal, &tail])
        .map(|p| p.to_str().unwrap().to_string())
        .collect();
    names.sort();
    let mut args = vec!["list"];
    args.extend(names.iter().map(String::as_str));
    let run = hatchzip(&args, &[]);
    assert_ok(&run);
    let stdout = String::from_utf8_lossy(&run.stdout);
    // `list` prints names with the system's separator.
    assert_eq!(stdout.matches("big.pak").count(), 1, "{stdout}");
}

/// Kills a run at both commit points after each of `afters` commits. After
/// each, what is left must be an untouched prefix of the set: every segment
/// that starts below the journal's `committed_len` there, cut at most to it,
/// and, once the cut is done, every segment past it gone. Then resumes.
fn split_zip_crash_and_resume(build: impl Fn(&Path) -> PathBuf, files: &Files, afters: &[u32]) {
    for point in ["after-extract", "after-journal"] {
        for after in afters {
            let tmp = TempDir::new().unwrap();
            let first = build(tmp.path());
            let before = split_zip_snapshot(&first);
            let out = tmp.path().join("out");
            let what = format!("{point}#{after}");
            let after_s = after.to_string();
            let crashed = extract(
                &first,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after_s),
                ],
            );
            assert!(!crashed.status.success(), "{what} should have crashed");
            let [journal, tail] = side_files(&first);
            assert!(journal.exists() && tail.exists(), "{what}");
            assert!(stub_of(&first).exists(), "{what}: no stub");
            let j: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            assert_eq!(j["format"], "split-zip", "{what}");
            let committed = j["committed_len"].as_u64().unwrap();
            let mut start = 0u64;
            for (path, bytes) in &before {
                let len = bytes.len() as u64;
                let now = fs::read(path).ok();
                if start < committed {
                    let now = now.unwrap_or_else(|| panic!("{what}: {} is gone", path.display()));
                    assert!(
                        bytes.starts_with(&now),
                        "{what}: {} changed",
                        path.display()
                    );
                    if point == "after-extract" {
                        assert_eq!(now.len() as u64, len.min(committed - start), "{what}");
                    }
                } else if point == "after-extract" {
                    assert!(now.is_none(), "{what}: {} should be gone", path.display());
                } else if let Some(now) = now {
                    assert!(
                        bytes.starts_with(&now),
                        "{what}: {} changed",
                        path.display()
                    );
                }
                start += len;
            }

            assert_ok(&extract(&first, &out, &[]));
            assert_tree(&out, files);
            assert_split_gone(&first);
        }
    }
}

#[test]
fn resumes_a_native_split_zip_after_a_crash() {
    let files = sample_files();
    let units = zip::ZipArchive::new(Cursor::new(zip_bytes_of(&files)))
        .unwrap()
        .len() as u32;
    let afters = [0, 3, 30, units - 2];
    for split in [
        Split::default(),
        Split {
            size: 65_536,
            marker: b"",
            ..Split::default()
        },
        Split {
            zip64: true,
            ..Split::default()
        },
        Split {
            at_headers: true,
            ..Split::default()
        },
    ] {
        split_zip_crash_and_resume(|d| split_zip_of(d, &files, &split), &files, &afters);
    }
}

/// A large entry is extracted while the bytes behind it are freed, across
/// segment boundaries; killed at each step of a resume point, it resumes
/// from that point.
#[test]
fn streams_an_entry_across_segments_and_resumes_at_every_step() {
    let files = sample_files();
    let step = ("HATCHZIP_STREAM_STEP", "262144");
    for point in [
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        for after in ["0", "3"] {
            let tmp = TempDir::new().unwrap();
            let first = split_zip_of(
                tmp.path(),
                &files,
                &Split {
                    size: 300_000,
                    ..Split::default()
                },
            );
            let out = tmp.path().join("out");
            let crashed = extract(
                &first,
                &out,
                &[
                    step,
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", after),
                ],
            );
            assert!(
                !crashed.status.success(),
                "{point}#{after} should have crashed"
            );
            for p in side_files(&first) {
                assert!(p.exists(), "{point}#{after}: {} is missing", p.display());
            }
            assert_ok(&extract(&first, &out, &[step]));
            assert_tree(&out, &files);
            assert_split_gone(&first);
        }
    }
}

/// A `.z01` moved away mid-run is not an archive that is done: the run
/// stops with the journal and the saved index kept, and resumes once it is
/// back.
#[test]
fn a_first_segment_moved_mid_run_stops_the_run() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let out = tmp.path().join("out");
    let crashed = extract(
        &first,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "3"),
        ],
    );
    assert!(!crashed.status.success());
    let moved = tmp.path().join("moved.bin");
    fs::rename(&first, &moved).unwrap();

    let run = extract(&first, &out, &[]);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("was moved or deleted"), "{stderr}");
    for p in side_files(&first) {
        assert!(p.exists(), "{} was removed", p.display());
    }

    fs::rename(&moved, &first).unwrap();
    assert_ok(&extract(&first, &out, &[]));
    assert_tree(&out, &files);
    assert_split_gone(&first);
}

/// Refused, with every segment byte for byte as it was and no side file
/// written.
fn assert_split_refused(given: &Path, first: &Path, says: &str) {
    let before: Vec<_> = split_zip_snapshot(first);
    let out = given.parent().unwrap().join("out");
    let run = extract(given, &out, &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{says}: extracted");
    assert!(stderr.contains(says), "{says}: {stderr}");
    assert_unchanged(&before);
    assert_no_side_files(first);
    assert!(!stub_of(first).exists());
}

/// A split set whose first part goes missing while entries are still in it
/// is refused rather than finished: the run only ever shortens that part,
/// so the person took it, and putting it back resumes. Finishing as though
/// the extraction were done would delete the saved index the rest needs.
#[test]
fn a_missing_first_part_with_entries_left_is_refused() {
    // Six stored entries whose sizes place the 200_000-byte boundary of
    // `Split::default` inside the fifth, so the first four sit in `.z01`.
    let mut files = Files::new();
    for (i, size) in [40_000, 40_000, 40_000, 40_000, 100_000, 10_000]
        .into_iter()
        .enumerate()
    {
        files.insert(format!("game/a{i}"), noise(size, i as u64));
    }
    let tmp = TempDir::new().unwrap();
    let whole = zip_of_stored(tmp.path(), "whole.zip", &files);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let first = write_split_zip(
        tmp.path(),
        "game",
        &split_zip_segments(&bytes, &Split::default()),
        false,
    );
    let out = tmp.path().join("out");

    // Three one-entry commits from the end: the cuts delete `.z02`, and
    // the crash lands before the third cut.
    let crashed = extract(
        &first,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "3"),
        ],
    );
    assert!(!crashed.status.success());

    let saved = fs::read(&first).unwrap();
    fs::remove_file(&first).unwrap();
    let run = extract(&first, &out, &[]);
    let text = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{text}");
    assert!(text.contains("before the extraction finished"), "{text}");
    for p in side_files(&first) {
        assert!(p.exists(), "{} was removed", p.display());
    }

    // The first part back, and the same command finishes the set.
    fs::write(&first, saved).unwrap();
    assert_ok(&extract(&first, &out, &[]));
    assert_tree(&out, &files);
    assert_split_gone(&first);
}

/// The bytes of a forged end record appended as the real one's comment: it
/// claims the set holds nothing and points its empty central directory at
/// itself, so on its own it reads as a whole empty archive.
fn forged_end_record(zip: &Path, parts: usize) {
    let mut b = fs::read(zip).unwrap();
    let real = b.len() - 22;
    assert_eq!(
        u32::from_le_bytes(b[real..real + 4].try_into().unwrap()),
        0x0605_4b50,
        "the last segment must end in an end record"
    );
    let mut fake = 0x0605_4b50u32.to_le_bytes().to_vec();
    fake.extend_from_slice(&((parts - 1) as u16).to_le_bytes());
    fake.extend_from_slice(&((parts - 1) as u16).to_le_bytes());
    fake.extend_from_slice(&0u16.to_le_bytes());
    fake.extend_from_slice(&0u16.to_le_bytes());
    fake.extend_from_slice(&0u32.to_le_bytes());
    fake.extend_from_slice(&(b.len() as u32).to_le_bytes());
    fake.extend_from_slice(&0u16.to_le_bytes());
    b[real + 20..real + 22].copy_from_slice(&(fake.len() as u16).to_le_bytes());
    b.extend_from_slice(&fake);
    fs::write(zip, b).unwrap();
}

/// A forged end record inside the real one's comment must not pass for the
/// index: both read as whole archives, and taking the forged one at face
/// value deletes every part with nothing extracted.
#[test]
fn a_forged_end_record_in_the_comment_is_refused() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let parts = split_zip_parts(&first).len();
    forged_end_record(&first.with_extension("zip"), parts);
    assert_split_refused(&first, &first, "more than one readable index");
}

/// A set whose whole index is a forged empty one, with no second record to
/// contradict it, is refused too: extracting it in place would only delete
/// the set.
#[test]
fn a_split_zip_whose_index_names_no_entries_is_refused() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let last = first.with_extension("zip");
    let parts = split_zip_parts(&first).len();
    // Cut the last segment at its central directory and end it in a record
    // that names no entries and points at itself.
    let mut b = fs::read(&last).unwrap();
    let real = b.len() - 22;
    let cd_size = u32::from_le_bytes(b[real + 12..real + 16].try_into().unwrap()) as usize;
    let cd_at = b.len() - 22 - cd_size;
    b.truncate(cd_at);
    let mut fake = 0x0605_4b50u32.to_le_bytes().to_vec();
    fake.extend_from_slice(&((parts - 1) as u16).to_le_bytes());
    fake.extend_from_slice(&((parts - 1) as u16).to_le_bytes());
    fake.extend_from_slice(&0u16.to_le_bytes());
    fake.extend_from_slice(&0u16.to_le_bytes());
    fake.extend_from_slice(&0u32.to_le_bytes());
    fake.extend_from_slice(&(b.len() as u32).to_le_bytes());
    fake.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&fake);
    fs::write(&last, b).unwrap();
    assert_split_refused(&first, &first, "names no entries");
}

/// A lone last segment whose index points into missing parts is refused as
/// such, even with bytes after its comment: a download tool can append
/// them, and the record the archive wrote must still be found.
#[test]
fn a_lone_last_segment_with_bytes_after_its_comment_is_refused() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let last = first.with_extension("zip");
    let mut bytes = fs::read(&last).unwrap();
    bytes.extend_from_slice(b"bytes a download tool appended");
    for part in split_zip_parts(&first) {
        fs::remove_file(part).unwrap();
    }
    fs::write(&last, bytes).unwrap();
    assert_split_refused(&last, &last, "last part of a split ZIP");
}

/// A ZIP cut short behind the marker a spanned or split ZIP starts with is
/// told as cut short, with the advice that goes with it, not as no ZIP.
#[test]
fn a_cut_short_zip_behind_a_split_marker_says_so() {
    let tmp = TempDir::new().unwrap();
    let whole = zip_of(tmp.path(), "whole.zip", &sample_files());
    let bytes = fs::read(&whole).unwrap();
    for marker in [&b"PK\x07\x08"[..], b"PK00"] {
        let mut cut = marker.to_vec();
        cut.extend_from_slice(&bytes[..bytes.len() / 2]);
        let archive = tmp.path().join("cut.zip");
        fs::write(&archive, &cut).unwrap();
        let out = hatchzip(&["check", archive.to_str().unwrap()], &[]);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("it may be cut short"), "{err}");
        assert_eq!(fs::read(&archive).unwrap(), cut);
    }
}

/// A ZIP cut off before its index is damage, so every command exits with
/// the damaged status the help names, 4, and keeps the salvage advice.
#[test]
fn a_cut_short_zip_exits_as_damaged() {
    let tmp = TempDir::new().unwrap();
    let whole = zip_of(tmp.path(), "whole.zip", &sample_files());
    let bytes = fs::read(&whole).unwrap();
    let cut = bytes[..bytes.len() / 2].to_vec();
    let archive = tmp.path().join("cut.zip");
    fs::write(&archive, &cut).unwrap();
    for command in ["check", "list", "test", "extract"] {
        let out = hatchzip(&[command, archive.to_str().unwrap()], &[]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{command}: {err}");
        assert!(err.contains("it may be cut short"), "{command}: {err}");
        assert!(err.contains("--salvage"), "{command}: {err}");
        assert_eq!(fs::read(&archive).unwrap(), cut, "{command}");
    }
}

/// A 7z cut off before its header is damage too: exit 4 from every command,
/// with the advice to download it again, and the archive untouched.
#[test]
fn a_cut_short_7z_exits_as_damaged() {
    let tmp = TempDir::new().unwrap();
    let whole = sevenz_of(tmp.path(), "whole.7z", &sample_files(), true);
    let bytes = fs::read(&whole).unwrap();
    let cut = bytes[..bytes.len() / 2].to_vec();
    let archive = tmp.path().join("cut.7z");
    fs::write(&archive, &cut).unwrap();
    for command in ["check", "list", "test", "extract"] {
        let out = hatchzip(&[command, archive.to_str().unwrap()], &[]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{command}: {err}");
        assert!(err.contains("it was cut short"), "{command}: {err}");
        assert!(err.contains("download it again"), "{command}: {err}");
        assert_eq!(fs::read(&archive).unwrap(), cut, "{command}");
    }
}

/// With every count saturated, the part count is only in the ZIP64 end
/// record, which a set with a gap can't place: the gap is still named as
/// the missing part, not taken for damage.
#[test]
fn a_zip64_split_zip_with_a_part_missing_names_it() {
    let tmp = TempDir::new().unwrap();
    let split = Split {
        zip64: true,
        ..Split::default()
    };
    let first = split_zip_of(tmp.path(), &sample_files(), &split);
    let mut before = split_zip_snapshot(&first);
    let missing = first.with_extension("z02");
    assert!(first.with_extension("z03").exists());
    let says = format!(
        "game.z02 is missing: this split ZIP has {} parts. Put the missing parts",
        before.len()
    );
    fs::remove_file(&missing).unwrap();
    before.retain(|(path, _)| path != &missing);
    assert_split_refused(&first, &first, &says);
    assert_unchanged(&before);
}

#[test]
fn a_native_split_zip_with_a_part_missing_or_extra_is_refused() {
    let files = sample_files();
    let fresh = |tmp: &TempDir| split_zip_of(tmp.path(), &files, &Split::default());

    let tmp = TempDir::new().unwrap();
    let first = fresh(&tmp);
    let mut before = split_zip_snapshot(&first);
    let missing = first.with_extension("z02");
    let later = first.with_extension("z03");
    assert!(later.exists());
    let says = format!(
        "game.z02 is missing: this split ZIP has {} parts. Put the missing parts",
        before.len()
    );
    fs::remove_file(&missing).unwrap();
    before.retain(|(path, _)| path != &missing);
    assert_split_refused(&later, &first, "game.z03 is not part of");
    assert_split_refused(&first, &first, &says);
    assert_unchanged(&before);
    assert!(!tmp.path().join("out").exists());

    let tmp = TempDir::new().unwrap();
    let first = fresh(&tmp);
    fs::remove_file(first.with_extension("zip")).unwrap();
    assert_split_refused(&first, &first, "game.zip is missing");

    // A stray segment after the last.
    let tmp = TempDir::new().unwrap();
    let first = fresh(&tmp);
    let n = split_zip_parts(&first).len();
    let stray = first.with_extension(format!("z{n:02}"));
    fs::copy(&first, &stray).unwrap();
    assert_split_refused(&first, &first, "does not belong to this split ZIP");

    // A `.z01` next to a ZIP that is one file.
    let tmp = TempDir::new().unwrap();
    let whole = zip_of(tmp.path(), "game.zip", &files);
    let other = TempDir::new().unwrap();
    let segment = fs::read(fresh(&other)).unwrap();
    let first = tmp.path().join("game.z01");
    fs::write(&first, segment).unwrap();
    assert_split_refused(&whole, &first, "does not belong to this split ZIP");

    // The last segment on its own.
    let tmp = TempDir::new().unwrap();
    let first = fresh(&tmp);
    let last = first.with_extension("zip");
    let zip = fs::read(&last).unwrap();
    for p in split_zip_parts(&first) {
        fs::remove_file(p).unwrap();
    }
    fs::write(&last, &zip).unwrap();
    let run = extract(&last, &tmp.path().join("out"), &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success());
    assert!(stderr.contains("the last part of a split ZIP"), "{stderr}");
    assert_eq!(fs::read(&last).unwrap(), zip);
    assert_no_side_files(&last);

    // An empty segment.
    let tmp = TempDir::new().unwrap();
    let first = fresh(&tmp);
    fs::write(first.with_extension("z02"), b"").unwrap();
    assert_split_refused(&first, &first, "game.z02 is empty");
}

/// APPNOTE lets a ZIP64 writer saturate the disk numbers to 0xFFFF and keep
/// the real ones in the ZIP64 end record and extra fields. A ZIP that is one
/// file written so extracts, as it did before split ZIP support, and the
/// last segment of a split ZIP written so is still refused on its own.
#[test]
fn a_one_file_zip64_with_saturated_disk_numbers_extracts() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let whole = zip_of(tmp.path(), "whole.zip", &files);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let one = Split {
        size: 1 << 40,
        marker: b"",
        zip64: true,
        ..Split::default()
    };
    let segments = split_zip_segments(&bytes, &one);
    assert_eq!(segments.len(), 1);
    let archive = tmp.path().join("game.zip");
    fs::write(&archive, &segments[0]).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);

    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(
        tmp.path(),
        &files,
        &Split {
            zip64: true,
            ..Split::default()
        },
    );
    let last = first.with_extension("zip");
    let zip = fs::read(&last).unwrap();
    for p in split_zip_parts(&first) {
        fs::remove_file(p).unwrap();
    }
    fs::write(&last, &zip).unwrap();
    let run = extract(&last, &tmp.path().join("out"), &[]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success());
    assert!(stderr.contains("the last part of a split ZIP"), "{stderr}");
    assert_eq!(fs::read(&last).unwrap(), zip);
    assert_no_side_files(&last);
}

#[test]
fn a_native_split_zip_with_a_wrong_index_or_a_foreign_part_is_refused() {
    let files = sample_files();

    // The end record counts one segment more than there are.
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let last = first.with_extension("zip");
    let mut zip = fs::read(&last).unwrap();
    let at = zip.len() - 22 + 4;
    let disk = u16::from_le_bytes([zip[at], zip[at + 1]]) + 1;
    zip[at..at + 2].copy_from_slice(&disk.to_le_bytes());
    fs::write(&last, &zip).unwrap();
    let missing = format!("game.z{:02} is missing", disk);
    assert_split_refused(&first, &first, &missing);

    // A record whose offset lies past the end of its segment. With one
    // entry per segment, the `.zip` holds only the index, so its first
    // record is at its start.
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(
        tmp.path(),
        &files,
        &Split {
            at_headers: true,
            ..Split::default()
        },
    );
    let last = first.with_extension("zip");
    let mut zip = fs::read(&last).unwrap();
    assert_eq!(&zip[..4], b"PK\x01\x02");
    zip[42..46].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
    fs::write(&last, &zip).unwrap();
    assert_split_refused(&first, &first, "past the end of its part");

    // A first segment from another copy, whose settings.ini is different
    // but the same length: everything lines up, and its local header
    // disagrees with the index.
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let mut changed = files.clone();
    changed.insert(
        "game/config/settings.ini".into(),
        b"volume=8\n".repeat(20_000),
    );
    let other = TempDir::new().unwrap();
    let foreign = fs::read(split_zip_of(other.path(), &changed, &Split::default())).unwrap();
    assert_ne!(fs::read(&first).unwrap(), foreign);
    fs::write(&first, foreign).unwrap();
    assert_split_refused(&first, &first, "from another copy of the archive");
}

#[cfg(unix)]
#[test]
fn a_linked_segment_is_refused() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let first = split_zip_of(tmp.path(), &files, &Split::default());
    let second = first.with_extension("z02");
    let elsewhere = tmp.path().join("elsewhere.bin");
    fs::rename(&second, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &second).unwrap();
    let kept = fs::read(&elsewhere).unwrap();
    let run = extract(&first, &tmp.path().join("out"), &[]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("is a link"));
    assert_eq!(fs::read(&elsewhere).unwrap(), kept);

    // A hard link would be emptied under its other name.
    fs::remove_file(&second).unwrap();
    fs::hard_link(&elsewhere, &second).unwrap();
    let before = split_zip_snapshot(&first);
    let run = extract(&first, &tmp.path().join("out"), &[]);
    assert!(!run.status.success());
    assert_unchanged(&before);
    assert_eq!(fs::read(&elsewhere).unwrap(), kept);
}

/// Info-ZIP, where it is installed (CI's Linux and macOS runners): `files`
/// under `<dir>/src`, packed with `zip -r -s 64k` and `extra` into
/// `<dir>/game.z01`, ..., `<dir>/game.zip`. `None` without `zip`.
fn info_zip_split(dir: &Path, files: &Files, extra: &[&str]) -> Option<PathBuf> {
    let src = dir.join("src");
    for (name, data) in files {
        let p = src.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
    fs::create_dir_all(src.join(EMPTY_DIR)).unwrap();
    let run = std::process::Command::new("zip")
        .current_dir(&src)
        .args(["-q", "-r", "-s", "64k"])
        .args(extra)
        .arg(dir.join("game.zip"))
        .arg("game")
        .output()
        .ok()?;
    assert!(
        run.status.success(),
        "zip -s failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    fs::remove_dir_all(&src).unwrap();
    Some(dir.join("game.z01"))
}

/// The sample without its non-ASCII name, which Info-ZIP may store in the
/// system's own encoding instead of UTF-8.
fn ascii_files() -> Files {
    let mut files = sample_files();
    files.retain(|name, _| name.is_ascii());
    files
}

#[test]
fn extracts_split_zips_made_by_info_zip() {
    let mut files = ascii_files();
    // Over 100 segments of 64 KiB, so names go past `.z99`.
    files.insert("game/data/huge.pak".into(), noise(7_000_000, 3));
    for (what, extra, password) in [
        ("plain", &[][..], None),
        ("ZipCrypto", &["-P", "secret"][..], Some("secret")),
        ("ZIP64", &["-fz"][..], None),
    ] {
        let tmp = TempDir::new().unwrap();
        let Some(first) = info_zip_split(tmp.path(), &files, extra) else {
            eprintln!("zip not installed; skipping");
            return;
        };
        assert!(first.exists(), "{what}: no {}", first.display());
        if what == "plain" {
            assert!(first.with_extension("z100").exists(), "{what}: no .z100");
        }
        let out = tmp.path().join("out");
        let env: Vec<(&str, &str)> = password
            .map(|p| ("HATCHZIP_PASSWORD", p))
            .into_iter()
            .collect();
        assert_ok(&extract(&first, &out, &env));
        assert_tree(&out, &files);
        assert_split_gone(&first);
    }
}

#[test]
fn resumes_a_split_zip_made_by_info_zip_after_a_crash() {
    let files = ascii_files();
    let probe = TempDir::new().unwrap();
    if info_zip_split(probe.path(), &files, &[]).is_none() {
        eprintln!("zip not installed; skipping");
        return;
    }
    split_zip_crash_and_resume(
        |d| info_zip_split(d, &files, &[]).unwrap(),
        &files,
        &[0, 4, 20],
    );
}

#[test]
fn ambiguous_numbered_rollover_width_refuses_in_place_extract_without_deleting() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    let files_short = sample_files();
    let zip_short = zip_of(d, "game.zip", &files_short);
    let short_bytes = fs::read(&zip_short).unwrap();
    fs::remove_file(&zip_short).unwrap();
    let mid = short_bytes.len() / 2;
    let p001 = d.join("game.zip.001");
    let p002 = d.join("game.zip.002");
    fs::write(&p001, &short_bytes[..mid]).unwrap();
    fs::write(&p002, &short_bytes[mid..]).unwrap();

    // Put a 4-digit padded set `.0001`..`.1000` in the same folder.
    let mut wide_files = Files::new();
    wide_files.insert("wide.txt".into(), b"wide set content".repeat(200));
    let zip_wide = zip_of(d, "wide.zip", &wide_files);
    let wide_bytes = fs::read(&zip_wide).unwrap();
    fs::remove_file(&zip_wide).unwrap();
    let chunk = (wide_bytes.len() / 1000).max(1);
    for i in 1..=1000usize {
        let start = ((i - 1) * chunk).min(wide_bytes.len());
        let end = if i == 1000 {
            wide_bytes.len()
        } else {
            (i * chunk).min(wide_bytes.len())
        };
        fs::write(d.join(format!("game.zip.{i:04}")), &wide_bytes[start..end]).unwrap();
    }

    let p0001 = d.join("game.zip.0001");
    let p1000 = d.join("game.zip.1000");
    let short_snap = snapshot(&p001);
    let wide_first_bytes = fs::read(&p0001).unwrap();
    let wide_last_bytes = fs::read(&p1000).unwrap();

    let out = d.join("out");
    let run = extract(&p1000, &out, &[]);
    assert!(!run.status.success(), "ambiguous .1000 must refuse");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("game.zip.001"), "{stderr}");
    assert!(stderr.contains("game.zip.0001"), "{stderr}");
    assert!(stderr.contains("Nothing was modified"), "{stderr}");

    // Nothing in either set was modified or deleted, and no progress files exist.
    assert_unchanged(&short_snap);
    assert_no_side_files(&p001);
    assert_no_side_files(&p0001);
    assert_eq!(fs::read(&p0001).unwrap(), wide_first_bytes);
    assert_eq!(fs::read(&p1000).unwrap(), wide_last_bytes);
    assert!(!out.exists());

    // Naming `.001` directly still extracts only the 3-digit set.
    assert_ok(&extract(&p001, &out, &[]));
    assert_tree(&out, &files_short);
    assert_consumed(&p001);
    assert_eq!(fs::read(&p0001).unwrap(), wide_first_bytes);
    assert_eq!(fs::read(&p1000).unwrap(), wide_last_bytes);
}

#[test]
fn ambiguous_split_zip_case_variants_refuse_in_place_extract_without_deleting() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    if !hatchzip_core::session::case_sensitive(d) {
        return;
    }
    let files = sample_files();
    let raw = split_zip_of(d, &files, &Split::default());
    // Rename segments to `Game.Z01`.. and create both `Game.Zip` and `Game.ZIP`.
    let orig_parts = split_zip_parts(&raw);
    assert!(orig_parts.len() >= 2);
    let mut z_parts = Vec::new();
    for (idx, part) in orig_parts.iter().enumerate() {
        if idx + 1 == orig_parts.len() {
            let zip_title = d.join("Game.Zip");
            let zip_upper = d.join("Game.ZIP");
            let bytes = fs::read(part).unwrap();
            fs::remove_file(part).unwrap();
            fs::write(&zip_title, &bytes).unwrap();
            fs::write(&zip_upper, &bytes).unwrap();
        } else {
            let renamed = d.join(format!("Game.Z{:02}", idx + 1));
            fs::rename(part, &renamed).unwrap();
            z_parts.push(renamed);
        }
    }
    let z01 = d.join("Game.Z01");
    let zip_title = d.join("Game.Zip");
    let zip_upper = d.join("Game.ZIP");
    let before: Vec<(PathBuf, Vec<u8>)> = z_parts
        .iter()
        .chain([&zip_title, &zip_upper])
        .map(|p| (p.clone(), fs::read(p).unwrap()))
        .collect();

    for picked in [&z01, &zip_title, &zip_upper] {
        let out = d.join("out");
        let run = extract(picked, &out, &[]);
        assert!(
            !run.status.success(),
            "{} must refuse when Game.Zip and Game.ZIP coexist",
            picked.display()
        );
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(stderr.contains("Game.Zip"), "{stderr}");
        assert!(stderr.contains("Game.ZIP"), "{stderr}");
        assert!(stderr.contains("Nothing was modified"), "{stderr}");
        for (p, bytes) in &before {
            assert_eq!(
                fs::read(p).unwrap(),
                *bytes,
                "{} was modified or deleted",
                p.display()
            );
        }
        assert_no_side_files(&z01);
        assert!(!out.exists());
    }

    // Removing the extra variant lets in-place extraction succeed cleanly.
    fs::remove_file(&zip_upper).unwrap();
    let out = d.join("out");
    assert_ok(&extract(&zip_title, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&z01);
}

#[cfg(feature = "rar")]
#[test]
fn ambiguous_rar_rollover_width_refuses_in_place_extract_without_deleting() {
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5");
    if !fixture_dir.exists() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    let mut copied = Vec::new();
    for entry in fs::read_dir(&fixture_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("set.part") {
            let dest = d.join(&name);
            fs::copy(entry.path(), &dest).unwrap();
            copied.push(dest);
        }
    }
    assert!(copied.len() >= 2);
    let p01 = d.join("set.part01.rar");
    let p10 = d.join("set.part10.rar");
    fs::write(&p01, b"padded first").unwrap();
    fs::write(&p10, b"rollover tenth").unwrap();
    let before: Vec<(PathBuf, Vec<u8>)> = copied
        .iter()
        .chain([&p01, &p10])
        .map(|p| (p.clone(), fs::read(p).unwrap()))
        .collect();

    let out = d.join("out");
    let run = extract(&p10, &out, &[]);
    assert!(
        !run.status.success(),
        "ambiguous set.part10.rar must refuse"
    );
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("set.part1.rar"), "{stderr}");
    assert!(stderr.contains("set.part01.rar"), "{stderr}");
    assert!(stderr.contains("Nothing was modified"), "{stderr}");
    for (p, bytes) in &before {
        assert_eq!(fs::read(p).unwrap(), *bytes, "{} changed", p.display());
    }
    assert!(!out.exists());
}

#[test]
fn reverse_rollover_from_wider_first_volume_refuses_without_deleting() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();

    // Create a 3-digit set `.001`..`.999` and a 4-digit set `.0001`..`.1000`
    // sharing the rollover volume `.1000`.
    for i in 1..=999usize {
        fs::write(d.join(format!("game.zip.{i:03}")), b"narrow").unwrap();
    }
    let mut wide_files = Files::new();
    wide_files.insert("wide.txt".into(), b"wide set content".repeat(200));
    let zip_wide = zip_of(d, "wide.zip", &wide_files);
    let wide_bytes = fs::read(&zip_wide).unwrap();
    fs::remove_file(&zip_wide).unwrap();
    let chunk = (wide_bytes.len() / 1000).max(1);
    for i in 1..=1000usize {
        let start = ((i - 1) * chunk).min(wide_bytes.len());
        let end = if i == 1000 {
            wide_bytes.len()
        } else {
            (i * chunk).min(wide_bytes.len())
        };
        fs::write(d.join(format!("game.zip.{i:04}")), &wide_bytes[start..end]).unwrap();
    }

    let p001 = d.join("game.zip.001");
    let p0001 = d.join("game.zip.0001");
    let p1000 = d.join("game.zip.1000");
    let wide_first_bytes = fs::read(&p0001).unwrap();
    let wide_last_bytes = fs::read(&p1000).unwrap();

    let out = d.join("out");
    let run = extract(&p0001, &out, &[]);
    assert!(
        !run.status.success(),
        "starting from .0001 when .001..999 share .1000 must refuse"
    );
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("game.zip.1000"), "{stderr}");
    assert!(stderr.contains("game.zip.001"), "{stderr}");
    assert!(stderr.contains("Move"), "{stderr}");
    assert!(stderr.contains("Nothing was modified"), "{stderr}");
    assert!(!stderr.contains("Name the first volume"), "{stderr}");

    assert_eq!(fs::read(&p001).unwrap(), b"narrow");
    assert_eq!(fs::read(&p0001).unwrap(), wide_first_bytes);
    assert_eq!(fs::read(&p1000).unwrap(), wide_last_bytes);
    assert_no_side_files(&p001);
    assert_no_side_files(&p0001);
    assert!(!out.exists());
}
