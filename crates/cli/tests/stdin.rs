//! `extract -`: a tar, compressed or not, read from standard input. Nothing
//! is stored or journaled, a rerun keeps whatever is already in the output
//! folder, and formats with their index at the end are refused.

mod common;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use common::*;
use tempfile::TempDir;

fn pipe(bytes: &[u8], out: &Path, more: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
    cmd.args([
        "extract",
        "-",
        "-o",
        out.to_str().unwrap(),
        "--keep-free",
        "0",
    ])
    .args(more)
    .env("HATCHZIP_STATE_DIR", state_dir())
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    feed(cmd.spawn().unwrap(), bytes)
}

fn feed(mut child: std::process::Child, bytes: &[u8]) -> Output {
    let mut stdin = child.stdin.take().unwrap();
    let bytes = bytes.to_vec();
    // A run that stops early closes the pipe; that is its answer.
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    output
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn part_files(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() && !p.is_symlink() {
                found.extend(part_files(&p));
            } else if p.to_string_lossy().ends_with(".hatchzip-pipe") {
                found.push(p.to_string_lossy().into_owned());
            }
        }
    }
    found
}

fn compressed(kind: &str, files: &Files) -> Vec<u8> {
    let tmp = TempDir::new().unwrap();
    let path = match kind {
        "tar" => tar_of(tmp.path(), "a.tar", files),
        "tar.gz" => targz_of(tmp.path(), "a.tar.gz", files),
        "tar.xz" => tarxz_of(tmp.path(), "a.tar.xz", files),
        "tar.zst" => tarzst_of(tmp.path(), "a.tar.zst", files),
        _ => unreachable!(),
    };
    fs::read(path).unwrap()
}

#[test]
fn every_tar_format_extracts_from_a_pipe() {
    let files = sample_files();
    for kind in ["tar", "tar.gz", "tar.xz", "tar.zst"] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(&compressed(kind, &files), &out, &[], &[]);
        assert_ok(&run);
        assert_tree(&out, &files);
        assert!(part_files(&out).is_empty(), "{kind}");
        assert!(
            stdout(&run).contains(&format!("from a {kind} on standard input")),
            "{}",
            stdout(&run)
        );
    }
}

#[cfg(unix)]
#[test]
fn a_backslash_in_a_name_is_part_of_it() {
    let files = Files::from([
        (r"system/a\x2db.mount".to_string(), b"unit".to_vec()),
        ("system/a/x2db.mount".into(), b"file".to_vec()),
    ]);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    assert_ok(&pipe(&tar_bytes_of(&files), &out, &[], &[]));
    assert_tree(&out, &files);
}

fn append_entry(
    tar: &mut tar::Builder<Vec<u8>>,
    path: &str,
    kind: tar::EntryType,
    mode: u32,
    mtime: u64,
    bytes: &[u8],
) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_mtime(mtime);
    header.set_size(bytes.len() as u64);
    tar.append_data(&mut header, path, bytes).unwrap();
}

#[test]
fn reads_bsdtar_style_pax_attributes_with_newlines() {
    let tmp = TempDir::new().unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let payload = b"sample tar member\n";
    let mut attribute = b"line one\nline two\n".to_vec();
    attribute.extend(std::iter::repeat_n(b'x', 512));
    tar.append_pax_extensions([
        ("SCHILY.xattr.user.pax-test", attribute.as_slice()),
        ("path", b"from-pax.txt".as_slice()),
    ])
    .unwrap();
    append_entry(
        &mut tar,
        "header-name.txt",
        tar::EntryType::Regular,
        0o644,
        1,
        payload,
    );
    let bytes = tar.into_inner().unwrap();

    let archive = tmp.path().join("named.tar");
    fs::write(&archive, &bytes).unwrap();
    assert_ok(&hatchzip(
        &["check", archive.to_str().unwrap(), "--keep-free", "0"],
        &[],
    ));
    assert_eq!(fs::read(&archive).unwrap(), bytes);

    let out = tmp.path().join("out");
    assert_ok(&pipe(&bytes, &out, &[], &[]));
    assert_eq!(fs::read(out.join("from-pax.txt")).unwrap(), payload);
}

#[test]
fn a_labelled_tar_extracts_without_its_label() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    assert_ok(&pipe(&labelled_tar_of(&files), &out, &[], &[]));
    assert_tree(&out, &files);
}

fn assert_folder_time(path: &Path, seconds: u64) {
    assert_eq!(
        fs::metadata(path).unwrap().modified().unwrap(),
        UNIX_EPOCH + Duration::from_secs(seconds),
        "{}",
        path.display()
    );
}

#[cfg(unix)]
fn assert_folder_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let actual = fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(actual, mode, "{}", path.display());
}

#[test]
fn folders_created_for_a_file_take_their_last_header() {
    use tar::EntryType::{Directory, Regular};

    let mut tar = tar::Builder::new(Vec::new());
    append_entry(&mut tar, "parent/child/file", Regular, 0o644, 0, b"first");
    append_entry(
        &mut tar,
        "parent/child/",
        Directory,
        0o755,
        946_684_800,
        b"",
    );
    append_entry(
        &mut tar,
        "parent/child/",
        Directory,
        0o500,
        1_000_000_000,
        b"",
    );
    append_entry(&mut tar, "parent/", Directory, 0o400, 1_100_000_000, b"");
    append_entry(&mut tar, "parent/child/later", Regular, 0o644, 0, b"later");

    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let parent = out.join("parent");
    let child = parent.join("child");
    assert_ok(&pipe(&tar.into_inner().unwrap(), &out, &[], &[]));
    assert_folder_time(&parent, 1_100_000_000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_folder_mode(&parent, 0o400);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_eq!(fs::read(child.join("file")).unwrap(), b"first");
    assert_eq!(fs::read(child.join("later")).unwrap(), b"later");
    assert_folder_time(&child, 1_000_000_000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_folder_mode(&child, 0o500);
        fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn a_new_folder_gets_its_header_under_an_existing_parent() {
    use tar::EntryType::{Directory, Regular};

    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let parent = out.join("parent");
    let existing = out.join("existing");
    let mut initial = tar::Builder::new(Vec::new());
    for path in ["parent/", "existing/"] {
        append_entry(&mut initial, path, Directory, 0o750, 946_684_800, b"");
    }
    assert_ok(&pipe(&initial.into_inner().unwrap(), &out, &[], &[]));
    assert_folder_time(&parent, 946_684_800);
    #[cfg(unix)]
    assert_folder_mode(&parent, 0o750);

    let mut tar = tar::Builder::new(Vec::new());
    append_entry(&mut tar, "parent/new/file", Regular, 0o644, 0, b"new file");
    for path in ["parent/", "existing/"] {
        append_entry(&mut tar, path, Directory, 0o700, 1_000_000_000, b"");
    }
    append_entry(
        &mut tar,
        "parent/new/",
        Directory,
        0o700,
        1_100_000_000,
        b"",
    );

    assert_ok(&pipe(&tar.into_inner().unwrap(), &out, &[], &[]));
    let new = parent.join("new");
    assert_eq!(fs::read(new.join("file")).unwrap(), b"new file");
    assert_folder_time(&new, 1_100_000_000);
    assert!(
        fs::metadata(&parent).unwrap().modified().unwrap()
            > UNIX_EPOCH + Duration::from_secs(1_000_000_000),
        "creating a subfolder should update the parent's mtime"
    );
    assert_folder_time(&existing, 946_684_800);
    #[cfg(unix)]
    {
        assert_folder_mode(&new, 0o700);
        assert_folder_mode(&parent, 0o750);
        assert_folder_mode(&existing, 0o750);
    }
}

#[test]
fn a_rerun_keeps_every_file_already_there() {
    let files = sample_files();
    let bytes = compressed("tar.gz", &files);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    assert_ok(&pipe(&bytes, &out, &[], &[]));
    // The person's own change to one file, and a file the first run never
    // got to.
    let mine = out.join("game/config/settings.ini");
    fs::write(&mine, b"mine").unwrap();
    fs::remove_file(out.join("game/data/small.pak")).unwrap();

    let again = pipe(&bytes, &out, &[], &[]);
    assert_ok(&again);
    assert_eq!(fs::read(&mine).unwrap(), b"mine");
    assert_eq!(
        fs::read(out.join("game/data/small.pak")).unwrap(),
        files["game/data/small.pak"]
    );
    let said = stdout(&again);
    assert!(said.contains("Extracted 1 file"), "{said}");
    assert!(said.contains("were kept as they were"), "{said}");
    // Printed with the system's separator: a backslash on Windows.
    // `Path::new` with slashes would display them as they are, so build it.
    let kept = PathBuf::from_iter(["game", "config", "settings.ini"])
        .display()
        .to_string();
    assert!(said.contains(&kept), "{said}");
}

/// Where files are written under their name plus `.hatchzip-pipe` and
/// renamed: a rerun removes the part file a stopped run left.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_leftover_part_file_is_replaced() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let part = out.join("game/data/big.pak.hatchzip-pipe");
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    fs::write(&part, b"half of it").unwrap();
    assert_ok(&pipe(&compressed("tar", &files), &out, &[], &[]));
    assert_tree(&out, &files);
    assert!(!part.exists());
}

/// The same run on Linux, where a file has no name until it is whole: a
/// part file an older run left is nobody's to remove, and is not in the way.
#[cfg(target_os = "linux")]
#[test]
fn a_leftover_part_file_is_left_alone() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let part = out.join("game/data/big.pak.hatchzip-pipe");
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    fs::write(&part, b"half of it").unwrap();
    assert_ok(&pipe(&compressed("tar", &files), &out, &[], &[]));
    assert_eq!(fs::read(&part).unwrap(), b"half of it");
    assert_eq!(
        fs::read(out.join("game/data/big.pak")).unwrap(),
        files["game/data/big.pak"]
    );
    fs::remove_file(&part).unwrap();
    assert_tree(&out, &files);
}

/// On the older path the same leftover is removed, so a debug build told
/// to take it shows both paths stay as they were.
#[cfg(target_os = "linux")]
#[test]
fn the_older_path_still_replaces_a_leftover_part_file() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let part = out.join("game/data/big.pak.hatchzip-pipe");
    fs::create_dir_all(part.parent().unwrap()).unwrap();
    fs::write(&part, b"half of it").unwrap();
    let env = [("HATCHZIP_PIPE_UNSUPPORTED", "1")];
    assert_ok(&pipe(&compressed("tar", &files), &out, &[], &env));
    assert_tree(&out, &files);
    assert!(!part.exists());
}

#[test]
fn a_cut_stream_exits_4_and_keeps_the_whole_files() {
    let files = sample_files();
    let tar = tar_bytes_of(&files);
    // The first entries are the folder and game/config/settings.ini; cut
    // inside big.pak's data, then right before the end marker, where a tar
    // that was cut between two entries looks whole but for the marker.
    for cut in [400_000, tar.len() - 1024] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(&tar[..cut], &out, &[], &[]);
        assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
        assert!(stderr(&run).contains("cut off"), "{}", stderr(&run));
        assert_eq!(
            fs::read(out.join("game/config/settings.ini")).unwrap(),
            files["game/config/settings.ini"]
        );
        assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
    }
    // A compressed stream cut short.
    let gz = compressed("tar.gz", &files);
    let tmp = TempDir::new().unwrap();
    let run = pipe(&gz[..gz.len() - 20], &tmp.path().join("out"), &[], &[]);
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
}

#[test]
fn zero_padding_after_a_compressed_stream_is_accepted() {
    let files = sample_files();
    let tar = tar_bytes_of(&files);
    let (head, tail) = tar.split_at(tar.len() / 2);
    let gz = |part: &[u8]| {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(part).unwrap();
        e.finish().unwrap()
    };
    let bz2 = |part: &[u8]| {
        let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        e.write_all(part).unwrap();
        e.finish().unwrap()
    };
    // Two members, so that the padding is looked for after the last one.
    for stream in [
        [gz(head), gz(tail)].concat(),
        [bz2(head), bz2(tail)].concat(),
    ] {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let mut padded = stream.clone();
        padded.resize(stream.len() + 100_000, 0);
        assert_ok(&pipe(&padded, &out, &[], &[]));
        assert_tree(&out, &files);

        // Anything else after the zeros is not padding.
        padded.push(1);
        let run = pipe(&padded, &tmp.path().join("damaged"), &[], &[]);
        assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
    }
}

#[test]
fn zip_and_7z_are_refused_with_nothing_written() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let zip = fs::read(zip_of(tmp.path(), "a.zip", &files)).unwrap();
    let sevenz = fs::read(sevenz_of(tmp.path(), "a.7z", &files, true)).unwrap();
    for (bytes, name) in [(zip, "ZIP"), (sevenz, "7z")] {
        let out = tmp.path().join(format!("out-{name}"));
        let run = pipe(&bytes, &out, &[], &[]);
        assert_eq!(run.status.code(), Some(1));
        let said = stderr(&run);
        assert!(said.contains(&format!("a {name} archive")), "{said}");
        assert!(said.contains("Save it to a file first"), "{said}");
        assert!(!out.exists(), "nothing may be written for a refused {name}");
    }
}

#[test]
fn a_file_that_does_not_fit_stops_with_status_3() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(
        &compressed("tar", &files),
        &out,
        &[],
        // settings.ini (180 kB) fits, big.pak (3 MB) does not.
        &[("HATCHZIP_FREE", "1000000")],
    );
    assert_eq!(run.status.code(), Some(3), "{}", stderr(&run));
    let said = stderr(&run);
    assert!(said.contains("big.pak"), "{said}");
    assert!(!out.join("game/data/big.pak").exists());
    assert!(part_files(&out).is_empty());
}

#[test]
fn options_that_need_a_file_are_refused() {
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    for flag in [
        &["--replace"][..],
        &["--keep-archive"],
        &["--only", "x"],
        &["--password-stdin"],
        &["--saved-passwords"],
        &["--parts"],
    ] {
        let run = pipe(b"", &out, flag, &[]);
        assert_eq!(run.status.code(), Some(2), "{flag:?}: {}", stderr(&run));
    }
    assert!(!out.exists());
}

fn tar_with(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, kind, data) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(*kind);
        h.set_mode(0o644);
        if matches!(*kind, tar::EntryType::Symlink | tar::EntryType::Link) {
            h.set_size(0);
            b.append_link(&mut h, name, std::str::from_utf8(data).unwrap())
                .unwrap();
        } else {
            h.set_size(data.len() as u64);
            b.append_data(&mut h, name, *data).unwrap();
        }
    }
    b.into_inner().unwrap()
}

/// Where case is ignored, the second name would land on the first's file.
/// A path the run wrote itself is never "kept" as if it had been there.
#[test]
fn names_that_differ_only_in_case_are_refused_where_case_is_ignored() {
    let tar = tar_with(&[
        ("A.txt", tar::EntryType::Regular, b"upper"),
        ("a.txt", tar::EntryType::Regular, b"lower"),
    ]);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(&tar, &out, &[], &[("HATCHZIP_IGNORE_CASE", "1")]);
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    let said = stderr(&run);
    assert!(said.contains("differ only in case"), "{said}");
    assert!(said.contains("1 file (5 B) was extracted"), "{said}");
    assert!(!stdout(&run).contains("kept"), "{}", stdout(&run));
    assert_eq!(fs::read(out.join("A.txt")).unwrap(), b"upper");
}

/// A link is made after the last entry, so nothing may be written where it
/// will be: a file under it would end up in a folder in its place.
#[test]
fn a_file_under_a_link_entry_is_refused_before_it_is_written() {
    let tar = tar_with(&[
        ("lnk", tar::EntryType::Symlink, b"victim"),
        ("lnk/pwn.txt", tar::EntryType::Regular, b"pwned"),
    ]);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(&tar, &out, &[], &[]);
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    let said = stderr(&run);
    // Windows shows the path with a backslash.
    assert!(
        said.contains("'lnk' is a symbolic link, but 'lnk"),
        "{said}"
    );
    assert!(said.contains("pwn.txt' requires a folder"), "{said}");
    assert!(fs::symlink_metadata(out.join("lnk")).is_err());
    // A rerun stops the same way instead of keeping a folder for the link.
    let again = pipe(&tar, &out, &[], &[]);
    assert_eq!(again.status.code(), Some(1), "{}", stderr(&again));
    assert!(fs::symlink_metadata(out.join("lnk")).is_err());
}

#[test]
fn a_name_hatchzip_writes_under_is_refused() {
    let mut files = Files::new();
    files.insert("x.hatchzip-pipe".into(), b"planted".to_vec());
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(&compressed("tar", &files), &out, &[], &[]);
    assert_eq!(run.status.code(), Some(1));
    assert!(stderr(&run).contains(".hatchzip-pipe"), "{}", stderr(&run));
    assert!(!out.join("x.hatchzip-pipe").exists());
}

/// A tar whose first entry is a header record of type `kind` holding
/// `record`, followed by a file `f.txt`.
fn tar_after_record(kind: u8, record: &[u8]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::new(kind));
    h.set_path("././@LongLink").unwrap();
    h.set_mode(0o644);
    h.set_size(record.len() as u64);
    h.set_cksum();
    b.append(&h, record).unwrap();
    let mut f = tar::Header::new_gnu();
    f.set_entry_type(tar::EntryType::Regular);
    f.set_mode(0o644);
    f.set_size(5);
    b.append_data(&mut f, "f.txt", &b"hello"[..]).unwrap();
    b.into_inner().unwrap()
}

/// One pax record, whose length counts its own digits.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let rest = format!(" {key}={value}\n");
    let mut len = rest.len() + 1;
    while format!("{len}").len() + rest.len() != len {
        len += 1;
    }
    format!("{len}{rest}").into_bytes()
}

/// Long-name, long-link and pax records come before the entry they belong
/// to and are held in memory until it is read. Over 1 MiB of them is
/// refused before their data is read, as it is for a tar file.
#[test]
fn an_oversized_header_record_is_refused_before_it_is_read() {
    let tmp = TempDir::new().unwrap();
    let big = vec![b'a'; 1 << 20];
    for kind in [b'L', b'K', b'x', b'g'] {
        // A global pax record is an entry of its own; its header block and
        // its data count toward the cap.
        let record = if kind == b'g' {
            [&big[..], b"a"].concat()
        } else {
            big.clone()
        };
        let out = tmp.path().join(format!("out-{}", kind as char));
        let run = pipe(&tar_after_record(kind, &record), &out, &[], &[]);
        let said = stderr(&run);
        assert_eq!(run.status.code(), Some(1), "{}: {said}", kind as char);
        assert!(said.contains("exceed"), "{}: {said}", kind as char);
        assert!(said.contains("1 MiB"), "{}: {said}", kind as char);
        assert!(!out.join("f.txt").exists(), "{}", kind as char);
        assert!(part_files(&out).is_empty(), "{}", kind as char);
    }

    // Records of a normal size still name their entry.
    let long = format!("deep/{}", "n".repeat(150));
    for (kind, record) in [
        (b'L', format!("{long}\0").into_bytes()),
        (b'x', pax_record("path", &long)),
    ] {
        let out = tmp.path().join(format!("ok-{}", kind as char));
        let run = pipe(&tar_after_record(kind, &record), &out, &[], &[]);
        assert_ok(&run);
        assert_eq!(fs::read(out.join(&long)).unwrap(), b"hello");
    }
}

/// A long-name record with no entry after it, where the tar's end marker
/// comes instead, is a damaged stream (status 4), not a refusal. The file
/// before it stays.
#[test]
fn a_long_name_record_before_the_end_marker_is_damage() {
    let mut b = tar::Builder::new(Vec::new());
    let mut f = tar::Header::new_gnu();
    f.set_entry_type(tar::EntryType::Regular);
    f.set_mode(0o644);
    f.set_size(5);
    b.append_data(&mut f, "f.txt", &b"hello"[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::GNULongName);
    h.set_path("././@LongLink").unwrap();
    h.set_mode(0o644);
    h.set_size(6);
    h.set_cksum();
    b.append(&h, &b"name\0\0"[..]).unwrap();
    let tar = b.into_inner().unwrap();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(&tar, &out, &[], &[]);
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
    assert!(
        stderr(&run).contains("no entry after it"),
        "{}",
        stderr(&run)
    );
    assert_eq!(fs::read(out.join("f.txt")).unwrap(), b"hello");
    assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
}

/// A tar whose first header is a valid long-name record followed by the end
/// marker is a damaged tar (status 4), not input that is no tar at all.
#[test]
fn a_long_name_record_then_the_end_marker_at_the_start_is_damage() {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::GNULongName);
    h.set_path("././@LongLink").unwrap();
    h.set_mode(0o644);
    h.set_size(6);
    h.set_cksum();
    b.append(&h, &b"name\0\0"[..]).unwrap();
    let tar = b.into_inner().unwrap();
    let tmp = TempDir::new().unwrap();
    let run = pipe(&tar, &tmp.path().join("out"), &[], &[]);
    assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
    assert!(!stderr(&run).contains("not a tar"), "{}", stderr(&run));
    // Input that is no tar still gets the hint.
    let junk = vec![b'L'; 2048];
    let run = pipe(&junk, &tmp.path().join("junk"), &[], &[]);
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    assert!(stderr(&run).contains("not a tar"), "{}", stderr(&run));
}

/// The size some writers give a hard link is of data that is not there, also
/// when the link is read past because something is at its path already.
#[test]
fn a_size_on_a_hard_link_hides_no_entry() {
    for size in [8_000, 1_000_000] {
        let (tar, files) = tar_with_sized(tar::EntryType::Link, size);
        for env in [&[][..], &[("HATCHZIP_PIPE_UNSUPPORTED", "1")]] {
            let tmp = TempDir::new().unwrap();
            let out = tmp.path().join("out");
            assert_ok(&pipe(&tar, &out, &[], env));
            let mut all = files.clone();
            all.insert("sized".into(), files["a.bin"].clone());
            let check = || {
                for (file, data) in &all {
                    let there = fs::read(out.join(file)).ok();
                    assert!(there.as_ref() == Some(data), "{env:?} {size}: {file}");
                }
            };
            check();

            fs::remove_file(out.join("after3.bin")).unwrap();
            assert_ok(&pipe(&tar, &out, &[], env));
            check();
        }
    }
}

#[test]
fn hard_links_on_fallback_path_go_only_to_files_this_run_wrote() {
    let mut b = tar::Builder::new(Vec::new());
    let mut add = |name: &str, kind: tar::EntryType, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(0o644);
        if matches!(kind, tar::EntryType::Link | tar::EntryType::Symlink) {
            h.set_size(0);
            b.append_link(&mut h, name, std::str::from_utf8(data).unwrap())
                .unwrap();
        } else {
            h.set_size(data.len() as u64);
            b.append_data(&mut h, name, data).unwrap();
        }
    };
    add("src.txt", tar::EntryType::Regular, b"hello");
    add("l1", tar::EntryType::Link, b"src.txt");
    add("chain", tar::EntryType::Link, b"l1");
    add("pre", tar::EntryType::Link, b"existing.txt");
    add("sym", tar::EntryType::Symlink, b"../secret.txt");
    add("hl", tar::EntryType::Link, b"sym");
    let tar = b.into_inner().unwrap();

    for extra_env in [
        vec![("HATCHZIP_PIPE_UNSUPPORTED", "1")],
        vec![
            ("HATCHZIP_PIPE_UNSUPPORTED", "1"),
            ("HATCHZIP_NO_HARD_LINKS", "1"),
        ],
    ] {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("secret.txt"), b"outside").unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("existing.txt"), b"someone else's").unwrap();

        let run = pipe(&tar, &out, &[], &extra_env);
        assert_ok(&run);
        assert_eq!(fs::read(out.join("l1")).unwrap(), b"hello", "{extra_env:?}");
        assert!(!out.join("chain").exists(), "{extra_env:?}");
        assert!(!out.join("pre").exists(), "{extra_env:?}");
        // The name of a symbolic link, never a copy of what it leads to.
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(out.join("hl")).unwrap(),
            Path::new("../secret.txt"),
            "{extra_env:?}"
        );
        assert!(
            stdout(&run).contains("Did not make 2 hard links"),
            "{extra_env:?}\n{}",
            stdout(&run)
        );
    }
}

/// Linux writes each file with no name and links it into place
/// (`docs/design/stream-batch-flush.md`, step 1). These check what that
/// path promises beyond what every system does.
#[cfg(target_os = "linux")]
mod unnamed {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::process::Child;

    use super::*;

    fn hatchzip_extract(out: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
        cmd.args(["extract", "-", "-o", out.to_str().unwrap()])
            .args(args)
            .env("HATCHZIP_STATE_DIR", state_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }

    /// A run fed `bytes` 4 KiB at a time, a millisecond apart, so two runs
    /// started together overlap.
    fn slow(bytes: &[u8], out: &Path) -> (Child, std::thread::JoinHandle<()>) {
        let mut child = hatchzip_extract(out, &["--keep-free", "0"], &[])
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let bytes = bytes.to_vec();
        let feeder = std::thread::spawn(move || {
            for chunk in bytes.chunks(4096) {
                if stdin.write_all(chunk).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        (child, feeder)
    }

    fn tar_of_entries(entries: &[(&str, tar::EntryType, u32, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, kind, mode, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_mode(*mode);
            h.set_mtime(1_000_000_000);
            if *kind == tar::EntryType::Link {
                h.set_size(0);
                b.append_link(&mut h, name, std::str::from_utf8(data).unwrap())
                    .unwrap();
            } else {
                h.set_size(data.len() as u64);
                b.append_data(&mut h, name, *data).unwrap();
            }
        }
        b.into_inner().unwrap()
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn many_small_files(n: usize) -> Files {
        let mut files = sample_files();
        for i in 0..n {
            files.insert(
                format!("bulk/d{:03}/f.txt", i % 97),
                noise(300 + i, i as u64),
            );
            files.insert(format!("bulk/top{i:04}.txt"), noise(100, i as u64 + 7));
        }
        files
    }

    #[test]
    fn files_that_look_like_hatchzips_own_are_left_alone() {
        let files = sample_files();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let planted = [
            "x.hatchzip-pipe",
            "report.hatchzip-pipe-backup",
            ".hatchzip-pipe-0123456789abcdef/keep.txt",
            ".HATCHZIP-PIPE-0123456789ABCDEF",
            "game/data/big.pak.hatchzip-pipe",
        ];
        for p in planted {
            fs::create_dir_all(out.join(p).parent().unwrap()).unwrap();
            fs::write(out.join(p), p.as_bytes()).unwrap();
        }
        let inodes: Vec<u64> = planted
            .iter()
            .map(|p| fs::metadata(out.join(p)).unwrap().ino())
            .collect();
        let empty = tar::Builder::new(Vec::new()).into_inner().unwrap();
        assert_ok(&pipe(&empty, &out, &[], &[]));
        assert_ok(&pipe(&compressed("tar", &files), &out, &[], &[]));
        for (p, ino) in planted.iter().zip(inodes) {
            assert_eq!(fs::read(out.join(p)).unwrap(), p.as_bytes(), "{p}");
            assert_eq!(fs::metadata(out.join(p)).unwrap().ino(), ino, "{p}");
        }
        for (name, data) in &files {
            assert_eq!(fs::read(out.join(name)).unwrap(), *data, "{name}");
        }
    }

    /// Two runs of one archive into one folder, overlapping: whichever names
    /// a file first wins, the other keeps it, and nothing else is left.
    #[test]
    fn two_runs_into_one_folder_leave_only_whole_files() {
        let files = many_small_files(400);
        let tar = compressed("tar", &files);
        for round in 0..20 {
            let tmp = TempDir::new().unwrap();
            let out = tmp.path().join("out");
            let (a, fa) = slow(&tar, &out);
            let (b, fb) = slow(&tar, &out);
            let (ra, rb) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
            fa.join().unwrap();
            fb.join().unwrap();
            assert_ok(&ra);
            assert_ok(&rb);
            assert_tree(&out, &files);
            // Every file was written by exactly one of them, and the other
            // kept it.
            let (wa, ka) = (extracted(&ra), kept(&ra));
            let (wb, kb) = (extracted(&rb), kept(&rb));
            assert_eq!(wa + wb, files.len(), "round {round}");
            assert_eq!(ka, files.len() - wa, "round {round}");
            assert_eq!(kb, files.len() - wb, "round {round}");
        }
    }

    /// The files a run reports it extracted.
    fn extracted(run: &Output) -> usize {
        let said = stdout(run);
        let rest = said.split("Extracted ").nth(1).expect("no summary");
        rest.split(' ').next().unwrap().parse().unwrap()
    }

    /// The entries a run reports it kept, 0 when it reports none.
    fn kept(run: &Output) -> usize {
        let said = stdout(run);
        said.lines()
            .find(|l| l.contains("already in the folder"))
            .map_or(0, |l| l.split(' ').next().unwrap().parse().unwrap())
    }

    /// Two different archives that share names: each name holds one of
    /// the two files whole, never a mix and never a short one.
    #[test]
    fn two_runs_of_different_archives_never_mix_files() {
        let mut one = Files::new();
        let mut two = Files::new();
        for i in 0..300 {
            one.insert(format!("d/f{i:03}"), noise(5_000, i));
            two.insert(format!("d/f{i:03}"), noise(7_000, i + 1_000));
        }
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let (a, fa) = slow(&tar_bytes_of(&one), &out);
        let (b, fb) = slow(&tar_bytes_of(&two), &out);
        let (ra, rb) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
        fa.join().unwrap();
        fb.join().unwrap();
        assert_ok(&ra);
        assert_ok(&rb);
        for (name, data) in &one {
            let got = fs::read(out.join(name)).unwrap();
            assert!(
                got == *data || got == two[name],
                "{name} is neither file whole"
            );
        }
        assert_eq!(fs::read_dir(out.join("d")).unwrap().count(), one.len());
    }

    /// A killed run has published whole files and nothing else; there is
    /// no part file to find, and the rerun completes.
    #[test]
    fn a_killed_run_leaves_no_staged_file() {
        let files = many_small_files(300);
        let tar = compressed("tar", &files);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let (mut child, feeder) = slow(&tar, &out);
        let first = out.join("game/data/big.pak");
        let waited = std::time::Instant::now();
        while !first.exists() && waited.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        feeder.join().unwrap();
        for entry in walk_files(&out) {
            let rel = entry
                .strip_prefix(&out)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let want = files
                .get(&rel)
                .unwrap_or_else(|| panic!("{rel} is not the archive's"));
            assert_eq!(&fs::read(&entry).unwrap(), want, "{rel} is short");
        }
        assert_ok(&pipe(&tar, &out, &[], &[]));
        assert_tree(&out, &files);
    }

    fn walk_files(dir: &Path) -> Vec<PathBuf> {
        let mut all = Vec::new();
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() && !p.is_symlink() {
                all.extend(walk_files(&p));
            } else {
                all.push(p);
            }
        }
        all
    }

    /// Once a run is on this path, a failure to name a file stops it: it
    /// never falls back to the part-file path, which removes leftovers.
    #[test]
    fn a_failed_link_stops_the_run_without_falling_back() {
        let files = sample_files();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(
            &compressed("tar", &files),
            &out,
            &[],
            &[("HATCHZIP_PIPE_LINK_ERRNO", "1")],
        );
        assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
        assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
        assert!(walk_files(&out).is_empty(), "{:?}", walk_files(&out));
    }

    #[test]
    fn a_volume_below_the_output_that_cannot_take_it_stops_the_run() {
        let tar = tar_of_entries(&[
            ("a.txt", tar::EntryType::Regular, 0o644, b"a"),
            ("sub/b.txt", tar::EntryType::Regular, 0o644, b"b"),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join("sub")).unwrap();
        let run = pipe(
            &tar,
            &out,
            &[],
            &[("HATCHZIP_PIPE_UNSUPPORTED_BELOW", "sub")],
        );
        assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
        assert!(stderr(&run).contains("separate volume"), "{}", stderr(&run));
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read_dir(out.join("sub")).unwrap().count(), 0);
    }

    /// A rerun with no room left still completes when every file is there.
    #[test]
    fn a_rerun_with_no_room_keeps_what_is_there() {
        let files = sample_files();
        let tar = compressed("tar", &files);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        assert_ok(&pipe(&tar, &out, &[], &[]));
        let mut cmd = hatchzip_extract(&out, &["--keep-free", "1000000TB"], &[]);
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(&tar).unwrap();
        let run = child.wait_with_output().unwrap();
        assert_ok(&run);
        assert!(
            stdout(&run).contains("Extracted 0 files"),
            "{}",
            stdout(&run)
        );
        assert_tree(&out, &files);
    }

    #[test]
    fn modes_and_times_are_set_and_special_bits_dropped() {
        let tar = tar_of_entries(&[
            ("none", tar::EntryType::Regular, 0o000, b"0"),
            ("ro", tar::EntryType::Regular, 0o444, b"1"),
            ("exe", tar::EntryType::Regular, 0o755, b"2"),
            ("suid", tar::EntryType::Regular, 0o7755, b"3"),
            ("dir/", tar::EntryType::Directory, 0o7750, b""),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        assert_ok(&pipe(&tar, &out, &[], &[]));
        for (name, mode) in [
            ("none", 0o000),
            ("ro", 0o444),
            ("exe", 0o755),
            ("suid", 0o755),
            ("dir", 0o750),
        ] {
            assert_eq!(mode_of(&out.join(name)), mode, "{name}");
            assert_eq!(
                fs::symlink_metadata(out.join(name)).unwrap().mtime(),
                1_000_000_000,
                "{name}"
            );
        }
        fs::set_permissions(out.join("none"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn hatchzip_working_folders_in_an_archive_are_skipped() {
        let tar = tar_of_entries(&[
            ("a.txt", tar::EntryType::Regular, 0o644, b"a"),
            (
                ".hatchzip-pipe-0123456789abcdef/x",
                tar::EntryType::Regular,
                0o644,
                b"x",
            ),
            (
                ".HATCHZIP-PIPE-0123456789ABCDEF/y",
                tar::EntryType::Regular,
                0o644,
                b"y",
            ),
            (
                "alias",
                tar::EntryType::Link,
                0o644,
                b".hatchzip-pipe-0123456789abcdef/x",
            ),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(&tar, &out, &[], &[]);
        assert_ok(&run);
        assert!(
            stdout(&run).contains("Skipped 3 entries"),
            "{}",
            stdout(&run)
        );
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    }

    #[test]
    fn a_file_already_there_is_counted_only_as_kept() {
        let tar = tar_of_entries(&[
            ("a.txt", tar::EntryType::Regular, 0o644, b"new a"),
            ("b.txt", tar::EntryType::Regular, 0o644, b"b"),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("a.txt"), b"mine").unwrap();
        let run = pipe(&tar, &out, &[], &[]);
        assert_ok(&run);
        assert!(
            stdout(&run).contains("Extracted 1 file "),
            "{}",
            stdout(&run)
        );
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"mine");
    }

    fn link_archive() -> Vec<u8> {
        tar_of_entries(&[
            ("src.txt", tar::EntryType::Regular, 0o640, b"source bytes"),
            ("l1", tar::EntryType::Link, 0o640, b"src.txt"),
            ("sub/l2", tar::EntryType::Link, 0o640, b"src.txt"),
            ("chain", tar::EntryType::Link, 0o640, b"l1"),
            ("pre", tar::EntryType::Link, 0o640, b"existing.txt"),
            ("taken", tar::EntryType::Link, 0o640, b"src.txt"),
        ])
    }

    #[test]
    fn hard_links_go_only_to_files_this_run_wrote() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("existing.txt"), b"someone else's").unwrap();
        fs::write(out.join("taken"), b"mine").unwrap();
        let run = pipe(&link_archive(), &out, &[], &[]);
        assert_ok(&run);
        let ino = |p: &str| fs::metadata(out.join(p)).unwrap().ino();
        assert_eq!(ino("l1"), ino("src.txt"));
        assert_eq!(ino("sub/l2"), ino("src.txt"));
        assert!(!out.join("chain").exists());
        assert!(!out.join("pre").exists());
        assert_eq!(
            fs::read(out.join("existing.txt")).unwrap(),
            b"someone else's"
        );
        assert_eq!(fs::read(out.join("taken")).unwrap(), b"mine");
        assert!(
            stdout(&run).contains("Did not make 2 hard links"),
            "{}",
            stdout(&run)
        );
    }

    #[test]
    fn a_hard_link_the_volume_cannot_make_is_copied_and_checked() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("existing.txt"), b"x").unwrap();
        let run = pipe(
            &link_archive(),
            &out,
            &[],
            &[("HATCHZIP_PIPE_LINK_COPY", "1")],
        );
        assert_ok(&run);
        let ino = |p: &str| fs::metadata(out.join(p)).unwrap().ino();
        assert_ne!(ino("l1"), ino("src.txt"));
        assert_eq!(fs::read(out.join("l1")).unwrap(), b"source bytes");
        assert_eq!(fs::read(out.join("sub/l2")).unwrap(), b"source bytes");
        assert_eq!(mode_of(&out.join("l1")), 0o640);
        assert!(
            stdout(&run).contains("Made 3 hard links as copies"),
            "{}",
            stdout(&run)
        );
    }

    #[test]
    fn a_hard_link_to_an_unreadable_file_is_not_copied() {
        let tar = tar_of_entries(&[
            ("secret", tar::EntryType::Regular, 0o000, b"s"),
            ("alias", tar::EntryType::Link, 0o000, b"secret"),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(&tar, &out, &[], &[("HATCHZIP_PIPE_LINK_COPY", "1")]);
        assert_ok(&run);
        // Root reads any file, so there the copy is made.
        let root = fs::metadata(out.join("secret")).unwrap().uid() == 0;
        assert_eq!(out.join("alias").exists(), root);
        fs::set_permissions(out.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn an_output_that_can_be_written_but_not_listed_works() {
        let files = sample_files();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o300)).unwrap();
        let run = pipe(&compressed("tar", &files), &out, &[], &[]);
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
        assert_ok(&run);
        assert_tree(&out, &files);
    }

    /// A folder made under one anyone may rename entries in could be
    /// swapped for someone else's, so its mode is left alone and listed.
    #[test]
    fn a_folder_under_a_folder_others_can_change_keeps_its_default_mode() {
        let tar = tar_of_entries(&[
            ("d/", tar::EntryType::Directory, 0o700, b""),
            ("d/f.txt", tar::EntryType::Regular, 0o644, b"f"),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o777)).unwrap();
        let run = pipe(&tar, &out, &[], &[]);
        assert_ok(&run);
        assert_ne!(mode_of(&out.join("d")), 0o700);
        assert!(
            stdout(&run).contains("Did not set the mode and time of 1 folder"),
            "{}",
            stdout(&run)
        );
        // The sticky bit keeps others from renaming it, so there it is set.
        let sticky = tmp.path().join("sticky");
        fs::create_dir_all(&sticky).unwrap();
        fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).unwrap();
        assert_ok(&pipe(&tar, &sticky, &[], &[]));
        assert_eq!(mode_of(&sticky.join("d")), 0o700);
    }

    #[test]
    fn a_folder_that_was_already_there_keeps_its_mode() {
        let tar = tar_of_entries(&[("e/", tar::EntryType::Directory, 0o700, b"")]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join("e")).unwrap();
        fs::set_permissions(out.join("e"), fs::Permissions::from_mode(0o755)).unwrap();
        let before = fs::metadata(out.join("e")).unwrap().mtime();
        assert_ok(&pipe(&tar, &out, &[], &[]));
        assert_eq!(mode_of(&out.join("e")), 0o755);
        assert_eq!(fs::metadata(out.join("e")).unwrap().mtime(), before);
    }

    /// With a umask that leaves new folders searchable but not readable by
    /// their owner, the archive's mode is still set, through the folder the
    /// run holds open.
    #[test]
    fn folder_modes_are_set_under_a_strict_umask() {
        let tar = tar_of_entries(&[
            ("d/", tar::EntryType::Directory, 0o750, b""),
            ("d/f.txt", tar::EntryType::Regular, 0o644, b"f"),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
        let run = pipe_with_umask(&tar, &out, "0477", &[]);
        assert_ok(&run);
        assert_eq!(mode_of(&out.join("d")), 0o750);
        assert_eq!(fs::read(out.join("d/f.txt")).unwrap(), b"f");
    }

    #[test]
    fn folder_metadata_is_set_under_a_group_writable_umask() {
        let tar = tar_of_entries(&[
            (
                "parent/implicit/child/data",
                tar::EntryType::Regular,
                0o644,
                b"data",
            ),
            (
                "parent/implicit/child/",
                tar::EntryType::Directory,
                0o710,
                b"",
            ),
            ("parent/", tar::EntryType::Directory, 0o770, b""),
            (
                "links/alias",
                tar::EntryType::Link,
                0o644,
                b"parent/implicit/child/data",
            ),
        ]);
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("new/out");
        let run = pipe_with_umask(&tar, &out.join("./"), "0002", &[]);
        assert_ok(&run);
        assert!(
            !stdout(&run).contains("Did not set the mode and time"),
            "{}",
            stdout(&run)
        );

        let parent = out.join("parent");
        let implicit = parent.join("implicit");
        let child = implicit.join("child");
        assert_folder_mode(&parent, 0o770);
        assert_folder_time(&parent, 1_000_000_000);
        assert_folder_mode(&child, 0o710);
        assert_folder_time(&child, 1_000_000_000);
        assert_eq!(fs::read(child.join("data")).unwrap(), b"data");
        for path in [tmp.path().join("new"), out.join("links"), out, implicit] {
            assert_folder_mode(&path, 0o775);
        }

        let existing = tmp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        assert_ok(&pipe_with_umask(&tar, &existing, "0002", &[]));
        assert_folder_mode(&existing, 0o755);
        assert_folder_mode(&existing.join("parent"), 0o770);
    }

    #[test]
    fn a_cut_stream_restores_only_new_implicit_folders() {
        let tmp = TempDir::new().unwrap();
        let tar = tar_of_entries(&[
            ("archived/", tar::EntryType::Directory, 0o710, b""),
            (
                "archived/implicit/f",
                tar::EntryType::Regular,
                0o644,
                &[0; 4096],
            ),
        ]);
        for existing in [false, true] {
            let out = tmp.path().join(if existing { "existing" } else { "new" });
            if existing {
                fs::create_dir(&out).unwrap();
                fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let run = pipe_with_umask(&tar[..1536], &out, "0002", &[]);
            assert_eq!(run.status.code(), Some(4), "{}", stderr(&run));
            assert_folder_mode(&out, if existing { 0o755 } else { 0o775 });
            assert_folder_mode(&out.join("archived"), 0o755);
            assert_folder_mode(&out.join("archived/implicit"), 0o775);
        }
    }

    #[test]
    fn implicit_folders_under_a_shared_output_have_no_metadata_to_warn_about() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o775)).unwrap();
        let tar = tar_of_entries(&[("implicit/f", tar::EntryType::Regular, 0o644, b"f")]);
        let run = pipe_with_umask(&tar, &out, "0002", &[]);
        assert_ok(&run);
        assert!(
            !stdout(&run).contains("Did not set the mode and time"),
            "{}",
            stdout(&run)
        );
        assert_folder_mode(&out, 0o775);
        assert_folder_mode(&out.join("implicit"), 0o755);
        assert_eq!(fs::read(out.join("implicit/f")).unwrap(), b"f");
    }

    #[test]
    fn default_folder_modes_keep_inherited_setgid() {
        let tmp = TempDir::new().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o2775)).unwrap();
        let tar = tar_of_entries(&[
            ("implicit/f", tar::EntryType::Regular, 0o644, b"f"),
            ("archived/", tar::EntryType::Directory, 0o7775, b""),
        ]);
        let fallback = [("HATCHZIP_PIPE_UNSUPPORTED", "1")];
        for (name, env) in [("unnamed", &[][..]), ("fallback", &fallback[..])] {
            let out = tmp.path().join(name);
            assert_ok(&pipe_with_umask(&tar, &out, "0002", env));
            assert_folder_mode(&out, 0o2775);
            assert_folder_mode(&out.join("implicit"), 0o2775);
            assert_folder_mode(&out.join("archived"), 0o775);
            assert_eq!(fs::read(out.join("implicit/f")).unwrap(), b"f");
        }
    }

    #[test]
    fn a_missing_output_ending_in_dot_dot_creates_no_folders() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("a/b/..");
        let tar = tar_of_entries(&[("f", tar::EntryType::Regular, 0o644, &[0; 128 * 1024])]);
        let run = pipe_with_umask(&tar, &out, "0002", &[]);
        assert!(!run.status.success());
        assert!(stderr(&run).contains("trailing .."), "{}", stderr(&run));
        assert!(!tmp.path().join("a").exists());
    }

    #[test]
    fn the_probe_restores_a_new_output_before_falling_back() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let tar = tar::Builder::new(Vec::new()).into_inner().unwrap();
        let env = [("HATCHZIP_PIPE_UNSUPPORTED", "1")];
        assert_ok(&pipe_with_umask(&tar, &out, "0012", &env));
        assert_folder_mode(&out, 0o765);
        assert_ok(&pipe_with_umask(&tar, &out, "0002", &env));
        assert_folder_mode(&out, 0o765);
    }

    #[test]
    fn implicit_folders_are_set_before_their_parent_loses_search_permission() {
        use tar::EntryType::{Directory, Regular};

        let mut tar = tar::Builder::new(Vec::new());
        // More children than the run keeps open, so some must be reopened.
        for i in 0..100 {
            append_entry(&mut tar, &format!("parent/{i}/f"), Regular, 0o644, 0, b"f");
        }
        append_entry(&mut tar, "parent/", Directory, 0o400, 0, b"");
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe_with_umask(&tar.into_inner().unwrap(), &out, "0002", &[]);
        let parent = out.join("parent");
        let mode = parent.exists().then(|| {
            let mode = mode_of(&parent);
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
            mode
        });
        assert_ok(&run);
        assert_eq!(mode, Some(0o400));
        assert_folder_mode(&parent.join("0"), 0o775);
    }

    fn pipe_with_umask(tar: &[u8], out: &Path, umask: &str, env: &[(&str, &str)]) -> Output {
        let child = Command::new("sh")
            .args([
                "-c",
                r#"umask "$1" && exec "$2" extract - -o "$3" --keep-free 0 --yes"#,
                "sh",
                umask,
                env!("CARGO_BIN_EXE_hatchzip"),
                out.to_str().unwrap(),
            ])
            .env("HATCHZIP_STATE_DIR", out.with_extension("state"))
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        feed(child, tar)
    }

    /// More folders than the run keeps open at once, with and without the
    /// birth times that let it open one again safely.
    #[test]
    fn more_folders_than_the_run_keeps_open() {
        let mut files = Files::new();
        for i in 0..150 {
            files.insert(format!("a{i:03}/b/c.txt"), noise(10, i));
        }
        // Each folder again after the others, so it is opened a second time.
        let mut entries: Vec<(String, Vec<u8>)> = files.clone().into_iter().collect();
        for i in 0..150 {
            entries.push((format!("a{i:03}/again.txt"), b"again".to_vec()));
        }
        let mut b = tar::Builder::new(Vec::new());
        for (name, data) in &entries {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(data.len() as u64);
            b.append_data(&mut h, name, data.as_slice()).unwrap();
        }
        let tar = b.into_inner().unwrap();
        for env in [&[][..], &[("HATCHZIP_PIPE_NO_BTIME", "1")][..]] {
            let tmp = TempDir::new().unwrap();
            let out = tmp.path().join("out");
            assert_ok(&pipe(&tar, &out, &[], env));
            for (name, data) in &entries {
                assert_eq!(fs::read(out.join(name)).unwrap(), *data, "{name}");
            }
        }
        // A folder replaced while the run had let it go stops the run
        // before anything is written into the other folder.
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(
            &tar,
            &out,
            &[],
            &[("HATCHZIP_PIPE_REPLACE_EVICTED", "a000")],
        );
        assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
        assert!(
            stderr(&run).contains("another folder took the place of"),
            "{}",
            stderr(&run)
        );
        assert!(!out.join("a000/again.txt").exists());
    }

    /// A published file changed before links to it are made is not linked
    /// to: not when bytes were added, and not when a FIFO took its name,
    /// which the check must not wait on.
    #[test]
    fn a_source_changed_after_it_was_written_is_not_linked() {
        for knob in ["HATCHZIP_PIPE_TOUCH_SOURCE", "HATCHZIP_PIPE_FIFO_SOURCE"] {
            let tmp = TempDir::new().unwrap();
            let out = tmp.path().join("out");
            fs::create_dir_all(&out).unwrap();
            fs::write(out.join("existing.txt"), b"x").unwrap();
            let run = pipe(&link_archive(), &out, &[], &[(knob, "src.txt")]);
            assert_ok(&run);
            assert!(!out.join("l1").exists(), "{knob}");
            assert!(!out.join("sub/l2").exists(), "{knob}");
            assert!(
                stdout(&run).contains("Did not make 5 hard links"),
                "{knob}: {}",
                stdout(&run)
            );
        }
    }

    /// The copy made where a link can't be is checked against what was
    /// written; a write to the source while it is read fails that check.
    #[test]
    fn a_source_written_to_while_it_is_copied_is_not_linked() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("existing.txt"), b"x").unwrap();
        let env = [
            ("HATCHZIP_PIPE_LINK_COPY", "1"),
            ("HATCHZIP_PIPE_WRITE_DURING_COPY", "1"),
        ];
        let run = pipe(&link_archive(), &out, &[], &env);
        assert_ok(&run);
        assert!(!out.join("l1").exists());
        assert!(!out.join("sub/l2").exists());
        assert!(!stdout(&run).contains("as copies"), "{}", stdout(&run));
    }

    /// Without birth times the published file stays open, so links to it
    /// still reach that very file.
    #[test]
    fn hard_links_without_birth_times_reach_the_written_file() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(
            &link_archive(),
            &out,
            &[],
            &[("HATCHZIP_PIPE_NO_BTIME", "1")],
        );
        assert_ok(&run);
        let ino = |p: &str| fs::metadata(out.join(p)).unwrap().ino();
        assert_eq!(ino("l1"), ino("src.txt"));
        assert_eq!(ino("sub/l2"), ino("src.txt"));
    }

    /// Without birth times the source is the inode kept open; once its name
    /// is gone (a FIFO in its place) it has no link left and is not linked
    /// to.
    #[test]
    fn a_kept_open_source_whose_name_is_gone_is_not_linked() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("existing.txt"), b"x").unwrap();
        let env = [
            ("HATCHZIP_PIPE_NO_BTIME", "1"),
            ("HATCHZIP_PIPE_FIFO_SOURCE", "src.txt"),
        ];
        let run = pipe(&link_archive(), &out, &[], &env);
        assert_ok(&run);
        assert!(!out.join("l1").exists());
        assert!(!out.join("sub/l2").exists());
        assert!(
            stdout(&run).contains("Did not make 5 hard links"),
            "{}",
            stdout(&run)
        );
    }

    /// With few open files allowed and no birth times, folders take the
    /// room first; files the run could not keep open are linked to as
    /// checked copies, and the run completes.
    #[test]
    fn hard_links_under_a_low_file_limit_become_checked_copies() {
        let mut b = tar::Builder::new(Vec::new());
        for i in 0..100 {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            let data = format!("file {i}\n");
            h.set_size(data.len() as u64);
            b.append_data(&mut h, format!("d{i:03}/f"), data.as_bytes())
                .unwrap();
        }
        for i in 0..100 {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_mode(0o644);
            h.set_size(0);
            b.append_link(&mut h, format!("l{i:03}"), format!("d{i:03}/f"))
                .unwrap();
        }
        let tar = b.into_inner().unwrap();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let mut child = Command::new("sh")
            .args([
                "-c",
                "ulimit -n 200; exec \"$0\" extract - -o \"$1\" --keep-free 0",
                env!("CARGO_BIN_EXE_hatchzip"),
                out.to_str().unwrap(),
            ])
            .env("HATCHZIP_STATE_DIR", state_dir())
            .env("HATCHZIP_PIPE_NO_BTIME", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&tar).unwrap();
        let run = child.wait_with_output().unwrap();
        assert_ok(&run);
        for i in 0..100 {
            assert_eq!(
                fs::read(out.join(format!("l{i:03}"))).unwrap(),
                format!("file {i}\n").as_bytes()
            );
        }
        assert!(stdout(&run).contains("as copies"), "{}", stdout(&run));
    }

    /// A file whose flush fails never gets its name.
    #[test]
    fn a_failed_flush_publishes_nothing() {
        let files = sample_files();
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        let run = pipe(
            &compressed("tar", &files),
            &out,
            &[],
            &[("HATCHZIP_PIPE_FAIL_FSYNC", "1")],
        );
        assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
        assert!(
            stderr(&run).contains("simulated flush failure"),
            "{}",
            stderr(&run)
        );
        assert!(walk_files(&out).is_empty(), "{:?}", walk_files(&out));
    }

    /// Streams with no file in them take the path chosen at the start too,
    /// and make what they hold.
    #[test]
    fn streams_without_files_extract_on_either_path() {
        let folders = tar_of_entries(&[
            ("a/", tar::EntryType::Directory, 0o750, b""),
            ("a/b/", tar::EntryType::Directory, 0o700, b""),
        ]);
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "to-elsewhere", "elsewhere/x")
            .unwrap();
        let links = b.into_inner().unwrap();
        let empty = tar::Builder::new(Vec::new()).into_inner().unwrap();
        for env in [&[][..], &[("HATCHZIP_PIPE_UNSUPPORTED", "1")][..]] {
            let tmp = TempDir::new().unwrap();
            let out = tmp.path().join("out");
            assert_ok(&pipe(&folders, &out, &[], env));
            assert_eq!(mode_of(&out.join("a")), 0o750);
            assert_eq!(mode_of(&out.join("a/b")), 0o700);
            assert_ok(&pipe(&links, &out, &[], env));
            assert_eq!(
                fs::read_link(out.join("to-elsewhere")).unwrap(),
                Path::new("elsewhere/x")
            );
            let nothing = tmp.path().join("nothing");
            let run = pipe(&empty, &nothing, &[], env);
            assert_ok(&run);
            assert!(
                stdout(&run).contains("Extracted 0 files"),
                "{}",
                stdout(&run)
            );
            assert_eq!(fs::read_dir(&nothing).unwrap().count(), 0);
        }
    }
}
