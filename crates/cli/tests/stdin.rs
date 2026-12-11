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
    let mut child = cmd.spawn().unwrap();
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
            } else if p.to_string_lossy().contains(".hatchzip-pipe") {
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
        if *kind == tar::EntryType::Symlink {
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
        // A global pax record is an entry of its own, so only its data counts.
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

/// A second run into the same folder while one is writing there would
/// remove the first one's part file as a leftover, and the first one would
/// then give the second one's half-written file its name. It is refused.
/// The part file a run is writing for `name` in `dir`, if any: the name
/// plus `.hatchzip-pipe` and the run's id.
fn part_of(dir: &Path, name: &str) -> Option<PathBuf> {
    let prefix = format!("{name}.hatchzip-pipe");
    fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
}

/// `extract -` into `out` with the state folder `state`, its pipes open.
fn slow_run(out: &Path, state: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
    cmd.args([
        "extract",
        "-",
        "-o",
        out.to_str().unwrap(),
        "--keep-free",
        "0",
    ])
    .env("HATCHZIP_STATE_DIR", state)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    cmd
}

/// Feeds `child` the tar up to inside big.pak's data, keeps the pipe open,
/// and returns once big.pak's part file is in `seen_in`, with its path.
/// Should it never come, the panic drops the pipe, which ends the run.
fn feed_until_part(
    child: &mut std::process::Child,
    tar: &[u8],
    seen_in: &Path,
) -> (std::process::ChildStdin, PathBuf) {
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&tar[..400_000]).unwrap();
    let dir = seen_in.join("game/data");
    let started = std::time::Instant::now();
    loop {
        if let Some(part) = part_of(&dir, "big.pak") {
            return (stdin, part);
        }
        assert!(started.elapsed() < Duration::from_secs(60), "no part file");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Two runs into one folder, even with different state folders, leave each
/// other alone: each names only its own part files, a live run's part file
/// is never taken for a leftover, and the run that names a file second
/// keeps the one already there. Both finish with only whole files.
#[test]
fn two_runs_into_one_folder_both_finish_with_whole_files() {
    let files = sample_files();
    let tar = tar_bytes_of(&files);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let (state_a, state_b) = (tmp.path().join("state-a"), tmp.path().join("state-b"));
    let mut first = slow_run(&out, &state_a).spawn().unwrap();
    let (mut first_in, part) = feed_until_part(&mut first, &tar, &out);

    let state_b = state_b.to_str().unwrap();
    let second = pipe(&tar, &out, &[], &[("HATCHZIP_STATE_DIR", state_b)]);
    assert_ok(&second);
    assert!(part.exists(), "the first run's part file was removed");
    // The first run's part files are still there, so each file is compared
    // on its own.
    for (name, data) in &files {
        assert_eq!(fs::read(out.join(name)).unwrap(), *data, "{name}");
    }

    first_in.write_all(&tar[400_000..]).unwrap();
    drop(first_in);
    let first = first.wait_with_output().unwrap();
    assert_ok(&first);
    assert!(stdout(&first).contains("kept"), "{}", stdout(&first));
    assert_tree(&out, &files);
    assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
}

/// A part file a killed run left, under the name this release gives them,
/// is removed by the next run, which writes the file whole.
#[test]
fn a_part_file_a_killed_run_left_is_removed() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let left = out.join("game/data/big.pak.hatchzip-pipe-1f2e3d4c5b");
    fs::create_dir_all(left.parent().unwrap()).unwrap();
    fs::write(&left, b"half of it").unwrap();
    assert_ok(&pipe(&compressed("tar", &files), &out, &[], &[]));
    assert_tree(&out, &files);
    assert!(!left.exists());
    assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
}

/// A folder a run may write in and search but not list (mode 0300) takes a
/// stream: the batch is flushed through one of its files, not the folder.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_listed_takes_a_stream() {
    use std::os::unix::fs::PermissionsExt;
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o300)).unwrap();
    let run = pipe(&compressed("tar", &files), &out, &[], &[]);
    fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
    assert_ok(&run);
    assert_tree(&out, &files);
    assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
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

/// The run's lock lives in the state folder, so a file of the person's at
/// `<out>/.hatchzip-pipe` is neither taken for a stale lock nor removed.
#[test]
fn a_file_at_the_old_lock_name_in_the_output_is_kept() {
    let files = sample_files();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::write(out.join(".hatchzip-pipe"), b"mine").unwrap();
    assert_ok(&pipe(&compressed("tar", &files), &out, &[], &[]));
    for (name, data) in &files {
        assert_eq!(fs::read(out.join(name)).unwrap(), *data, "{name}");
    }
    assert_eq!(fs::read(out.join(".hatchzip-pipe")).unwrap(), b"mine");
}

/// A hard link to `.hatchzip-pipe` with no such entry before it points at
/// nothing, and is reported as such rather than made to a lock file.
#[test]
fn a_hard_link_to_the_pipe_name_is_not_made() {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Link);
    h.set_mode(0o644);
    h.set_size(0);
    b.append_link(&mut h, "alias", ".hatchzip-pipe").unwrap();
    let tar = b.into_inner().unwrap();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    let run = pipe(&tar, &out, &[], &[]);
    assert_ne!(run.status.code(), Some(0), "{}", stderr(&run));
    assert!(fs::symlink_metadata(out.join("alias")).is_err());
    assert!(fs::symlink_metadata(out.join(".hatchzip-pipe")).is_err());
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

/// A run that started through a link to a folder writes there to the end,
/// even once the link points elsewhere, and never touches the part file a
/// run into the new folder is writing.
#[cfg(unix)]
#[test]
fn a_run_through_a_retargeted_link_stays_in_its_folder() {
    let files = sample_files();
    let tar = tar_bytes_of(&files);
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let link = tmp.path().join("out");
    std::os::unix::fs::symlink(&a, &link).unwrap();
    let mut first = slow_run(&link, &state_dir()).spawn().unwrap();
    let (first_in, first_part) = feed_until_part(&mut first, &tar, &a);
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&b, &link).unwrap();
    let mut second = slow_run(&link, &state_dir()).spawn().unwrap();
    let (second_in, second_part) = feed_until_part(&mut second, &tar, &b);

    drop(first_in);
    let first = first.wait_with_output().unwrap();
    assert_eq!(first.status.code(), Some(4), "{}", stderr(&first));
    assert!(!first_part.exists(), "the first run left its part file");
    assert!(
        second_part.exists(),
        "the first run removed the second one's part file"
    );
    assert_eq!(
        fs::read(a.join("game/config/settings.ini")).unwrap(),
        files["game/config/settings.ini"]
    );
    drop(second_in);
    let second = second.wait_with_output().unwrap();
    assert_eq!(second.status.code(), Some(4), "{}", stderr(&second));
    assert!(part_files(&b).is_empty(), "{:?}", part_files(&b));
}

/// A writable folder inside a read-only output folder (0555) takes a stream
/// whose entries are all inside it; nothing is created in the output itself.
#[cfg(unix)]
#[test]
fn a_writable_folder_in_a_read_only_output_takes_a_stream() {
    use std::os::unix::fs::PermissionsExt;
    let tar = tar_with(&[
        ("sub/a.txt", tar::EntryType::Regular, b"alpha"),
        ("sub/deep/b.txt", tar::EntryType::Regular, b"beta"),
    ]);
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir_all(out.join("sub")).unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o555)).unwrap();
    let run = pipe(&tar, &out, &[], &[]);
    fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
    assert_ok(&run);
    assert_eq!(fs::read(out.join("sub/a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(out.join("sub/deep/b.txt")).unwrap(), b"beta");
}

/// A hard link in a folder that can be written but not listed (0300) is
/// made without opening the folder to flush it.
#[cfg(unix)]
#[test]
fn a_hard_link_in_a_folder_that_cannot_be_listed_is_made() {
    use std::os::unix::fs::PermissionsExt;
    let mut b = tar::Builder::new(Vec::new());
    let mut f = tar::Header::new_gnu();
    f.set_entry_type(tar::EntryType::Regular);
    f.set_mode(0o644);
    f.set_size(5);
    b.append_data(&mut f, "a.txt", &b"hello"[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Link);
    h.set_mode(0o644);
    h.set_size(0);
    b.append_link(&mut h, "b.txt", "a.txt").unwrap();
    let tar = b.into_inner().unwrap();
    let tmp = TempDir::new().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o300)).unwrap();
    let run = pipe(&tar, &out, &[], &[]);
    fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
    assert_ok(&run);
    assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"hello");
}
