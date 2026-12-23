//! `extract` with a checksum file next to the archive: `SHA256SUMS`,
//! `sha256sums.txt` or `<archive>.sha256`, or the same for SHA-512, is
//! checked like `--sha256`, before anything is modified.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn files() -> Files {
    let mut files = Files::new();
    files.insert("one.txt".into(), noise(20_000, 1));
    files.insert("sub/two.txt".into(), noise(20_000, 2));
    files.insert("three.txt".into(), noise(20_000, 3));
    files
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn run(archive: &Path, out: &Path, more: &[&str], env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    args.extend(more);
    hatchzip(&args, env)
}

fn stdout(run: &Output) -> String {
    String::from_utf8_lossy(&run.stdout).into_owned()
}

/// The run stopped on the hash, and left everything as it was.
fn assert_refused(run: &Output, before: &[(PathBuf, Vec<u8>)], out: &Path, names: &[&str]) {
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("does not match"), "{stderr}");
    assert!(stderr.contains("Nothing was modified"), "{stderr}");
    for name in names {
        assert!(stderr.contains(name), "{name} is not in: {stderr}");
    }
    assert_unchanged(before);
    assert_no_side_files(&before[0].0);
    assert!(!out.exists(), "the output folder should not exist");
}

#[test]
fn a_matching_sums_file_extracts() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap());
    // Other downloads are listed in the same file.
    let sums = format!(
        "{}  other.iso\n{sha}  game.tar\n{}  game.tar.old\n",
        hex(b"other"),
        hex(b"old")
    );
    fs::write(tmp.path().join("SHA256SUMS"), sums).unwrap();
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    let stdout = stdout(&done);
    assert!(stdout.contains("SHA-256 matches"), "{stdout}");
    assert!(stdout.to_lowercase().contains("sha256sums"), "{stdout}");
    assert_tree(&out, &files());
    assert_consumed(&archive);
}

#[test]
fn a_different_hash_in_a_sidecar_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = snapshot(&archive);
    // The hash alone, as some sites give it.
    fs::write(
        tmp.path().join("game.tar.sha256"),
        format!("{}\n", hex(b"something else")),
    )
    .unwrap();
    let out = tmp.path().join("out");

    let run = run(&archive, &out, &[], &[]);
    assert_refused(
        &run,
        &before,
        &out,
        &[
            "the archive's SHA-256",
            "game.tar.sha256",
            "--no-checksum-file",
        ],
    );
}

#[test]
fn the_name_as_spelled_on_disk_wins_over_another_case() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap());
    // GAME.tar is another file where names keep case apart.
    fs::write(
        tmp.path().join("SHA256SUMS"),
        format!("{}  GAME.tar\n{sha}  game.tar\n", hex(b"something else")),
    )
    .unwrap();
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    assert!(
        stdout(&done).contains("SHA-256 matches"),
        "{}",
        stdout(&done)
    );
    assert_tree(&out, &files());
}

#[test]
fn binary_mode_lines_are_read() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = snapshot(&archive);
    let sums = tmp.path().join("sha256sums.txt");
    let out = tmp.path().join("out");

    fs::write(&sums, format!("{} *game.tar\r\n", hex(b"something else"))).unwrap();
    assert_refused(
        &run(&archive, &out, &[], &[]),
        &before,
        &out,
        &["sha256sums.txt"],
    );

    fs::write(&sums, format!("{} *game.tar\r\n", hex(&before[0].1))).unwrap();
    assert_ok(&run(&archive, &out, &[], &[]));
    assert_tree(&out, &files());
}

/// Windows PowerShell 5.1 saves `"<hash>  game.tar" > game.tar.sha256` as
/// UTF-16. Read as UTF-8 it listed nothing, and the run went on unchecked.
#[test]
fn a_file_saved_as_utf16_is_read() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = snapshot(&archive);
    let sums = tmp.path().join("game.tar.sha256");
    let out = tmp.path().join("out");
    let utf16 = |line: String| -> Vec<u8> {
        [0xff, 0xfe]
            .into_iter()
            .chain(line.encode_utf16().flat_map(u16::to_le_bytes))
            .collect()
    };

    fs::write(
        &sums,
        utf16(format!("{}  game.tar\r\n", hex(b"something else"))),
    )
    .unwrap();
    assert_refused(
        &run(&archive, &out, &[], &[]),
        &before,
        &out,
        &["game.tar.sha256"],
    );

    fs::write(&sums, utf16(format!("{}  game.tar\r\n", hex(&before[0].1)))).unwrap();
    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    assert!(
        stdout(&done).contains("SHA-256 matches"),
        "{}",
        stdout(&done)
    );
    assert_tree(&out, &files());
}

#[test]
fn a_file_that_does_not_list_the_archive_is_not_used() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let wrong = hex(b"something else");
    // Another name, and the same name in another folder.
    fs::write(
        tmp.path().join("SHA256SUMS"),
        format!("{wrong}  other.tar\n{wrong}  elsewhere/game.tar\n"),
    )
    .unwrap();
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    assert!(!stdout(&done).contains("SHA-256"), "{}", stdout(&done));
    // It was read; it just lists other files.
    assert!(!stdout(&done).contains("was not read"), "{}", stdout(&done));
    assert_tree(&out, &files());
}

/// The lines `sha256sum --tag`, BSD's `sha256` and `openssl dgst` write are
/// checked like any other: a match extracts, a mismatch changes nothing.
#[test]
fn tagged_lines_are_read() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = fs::read(&archive).unwrap();
    let sidecar = tmp.path().join("game.tar.sha256");
    let out = tmp.path().join("out");

    fs::write(&sidecar, format!("SHA256(game.tar)= {}\n", hex(b"other"))).unwrap();
    let refused = run(&archive, &out, &[], &[]);
    assert_refused(
        &refused,
        &[(archive.clone(), before.clone())],
        &out,
        &["game.tar.sha256"],
    );

    fs::write(&sidecar, format!("SHA256 (game.tar) = {}\n", hex(&before))).unwrap();
    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    assert!(
        stdout(&done).contains("SHA-256 matches"),
        "{}",
        stdout(&done)
    );
    assert_tree(&out, &files());
}

/// A file named like a checksum file whose lines HatchZip can't read, such
/// as PowerShell's `Get-FileHash` table or `certutil -hashfile` with its
/// spaced hex, is not passed over silently: the run says it was not read,
/// and goes on as it would without it.
#[test]
fn a_checksum_file_in_another_format_is_noted() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap()).to_uppercase();
    let spaced: Vec<&str> = (0..sha.len()).step_by(2).map(|i| &sha[i..i + 2]).collect();
    let path = archive.display();
    let formats = [
        (
            "game.tar.sha256",
            format!(
                "\r\nAlgorithm       Hash{pad}Path\r\n---------       ----{pad}----\r\n\
                 SHA256          {sha}       {path}\r\n\r\n",
                pad = " ".repeat(60)
            ),
        ),
        (
            "SHA256SUMS",
            format!(
                "SHA256 hash of {path}:\r\n{}\r\nCertUtil: -hashfile command completed \
                 successfully.\r\n",
                spaced.join(" ")
            ),
        ),
    ];
    for (name, text) in formats {
        let tmp_out = TempDir::new().unwrap();
        let sidecar = tmp.path().join(name);
        fs::write(&sidecar, text).unwrap();
        let out = tmp_out.path().join("out");

        let done = run(&archive, &out, &["--keep-archive"], &[]);
        assert_ok(&done);
        let said = stdout(&done);
        assert!(
            said.contains(&format!(
                "{name} was not read: no line in a format HatchZip reads"
            )),
            "{said}"
        );
        assert!(!said.contains("SHA-256 matches"), "{said}");
        assert_tree(&out, &files());
        fs::remove_file(&sidecar).unwrap();
    }
}

/// A list in `sha256sum`'s format whose lines all name files in another
/// folder was read: it just has nothing for this archive, so no note.
#[test]
fn a_list_naming_only_another_folder_is_not_noted() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap());
    fs::write(
        tmp.path().join("SHA256SUMS"),
        format!("{sha}  dist/game.tar\n"),
    )
    .unwrap();
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    let said = stdout(&done);
    assert!(!said.contains("SHA256SUMS"), "{said}");
    assert_tree(&out, &files());
}

/// A checksum file that is there but can't be opened is named, with the
/// reason, instead of being passed over.
#[cfg(unix)]
#[test]
fn a_checksum_file_that_cannot_be_opened_is_noted() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sidecar = tmp.path().join("game.tar.sha256");
    fs::write(&sidecar, hex(&fs::read(&archive).unwrap())).unwrap();
    fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o000)).unwrap();
    // Someone who can read it anyway, such as root, can't test this.
    if fs::read(&sidecar).is_ok() {
        return;
    }
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    let said = stdout(&done);
    assert!(
        said.contains("game.tar.sha256 could not be read: Permission denied"),
        "{said}"
    );
    assert_tree(&out, &files());
}

#[test]
fn a_split_set_is_checked_volume_by_volume() {
    let tmp = TempDir::new().unwrap();
    let whole = tar_of(tmp.path(), "game.tar", &files());
    let first = split_up(&whole, 3);
    let before = snapshot(&first);
    assert_eq!(before.len(), 3);
    let line = |i: usize, bytes: &[u8]| format!("{}  game.tar.00{}\n", hex(bytes), i + 1);
    let sums = tmp.path().join("SHA256SUMS");
    let out = tmp.path().join("out");

    // The second volume is not the one that was listed.
    let listed: String = (0..3)
        .map(|i| {
            line(
                i,
                if i == 1 {
                    b"different"
                } else {
                    &before[i].1[..]
                },
            )
        })
        .collect();
    fs::write(&sums, listed).unwrap();
    assert_refused(
        &run(&first, &out, &[], &[]),
        &before,
        &out,
        &["game.tar.002", "SHA256SUMS"],
    );

    let listed: String = (0..3).map(|i| line(i, &before[i].1)).collect();
    fs::write(&sums, listed).unwrap();
    let done = run(&first, &out, &[], &[]);
    assert_ok(&done);
    assert!(
        stdout(&done).contains("3 of 3 volumes"),
        "{}",
        stdout(&done)
    );
    assert_tree(&out, &files());
}

#[test]
fn a_split_set_listed_under_its_joined_name_is_hashed_joined() {
    let tmp = TempDir::new().unwrap();
    let whole = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&whole).unwrap());
    let first = split_up(&whole, 3);
    let before = snapshot(&first);
    let sums = tmp.path().join("game.tar.sha256");
    let out = tmp.path().join("out");

    // The first volume's hash is not the hash of the set.
    fs::write(&sums, format!("{}  game.tar\n", hex(&before[0].1))).unwrap();
    assert_refused(
        &run(&first, &out, &[], &[]),
        &before,
        &out,
        &["all volumes joined"],
    );

    fs::write(&sums, format!("{sha}  game.tar\n")).unwrap();
    assert_ok(&run(&first, &out, &[], &[]));
    assert_tree(&out, &files());
}

#[test]
fn no_checksum_file_skips_the_file() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    fs::write(
        tmp.path().join("SHA256SUMS"),
        format!("{}  game.tar\n", hex(b"something else")),
    )
    .unwrap();
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &["--no-checksum-file"], &[]);
    assert_ok(&done);
    assert!(!stdout(&done).contains("SHA-256"), "{}", stdout(&done));
    assert_tree(&out, &files());
    assert_consumed(&archive);
}

#[test]
fn a_hash_that_was_given_wins_over_the_file() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = snapshot(&archive);
    let sha = hex(&before[0].1);
    let wrong = hex(b"something else");
    let sums = tmp.path().join("SHA256SUMS");
    let out = tmp.path().join("out");

    // A file that matches does not let a wrong --sha256 through.
    fs::write(&sums, format!("{sha}  game.tar\n")).unwrap();
    assert_refused(
        &run(&archive, &out, &["--sha256", &wrong], &[]),
        &before,
        &out,
        &[],
    );

    fs::write(&sums, format!("{wrong}  game.tar\n")).unwrap();
    let done = run(&archive, &out, &["--sha256", &sha], &[]);
    assert_ok(&done);
    assert!(!stdout(&done).contains("SHA256SUMS"), "{}", stdout(&done));
    assert_tree(&out, &files());
}

#[test]
fn a_resumed_extraction_skips_the_file() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha = hex(&fs::read(&archive).unwrap());
    fs::write(tmp.path().join("SHA256SUMS"), format!("{sha}  game.tar\n")).unwrap();
    let out = tmp.path().join("out");

    let crashed = run(
        &archive,
        &out,
        &[],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    assert!(stdout(&crashed).contains("SHA-256 matches"));
    assert!(side_files(&archive)[0].exists());

    // The archive is cut now, so the listed hash cannot match, and is not
    // asked to.
    let resumed = run(&archive, &out, &[], &[]);
    assert_ok(&resumed);
    let stdout = stdout(&resumed);
    assert!(
        stdout.contains("Skipping the check against SHA256SUMS"),
        "{stdout}"
    );
    assert_tree(&out, &files());
    assert_consumed(&archive);
}

/// `sha512sum a.zip > a.zip.sha512` next to the archive: `check` is fine
/// with it, a match extracts, and an archive changed since stops the run
/// with nothing touched.
#[test]
fn a_sha512_sidecar_is_checked_too() {
    use sha2::Sha512;
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "a.zip", &files());
    let sha512: String = Sha512::digest(fs::read(&archive).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    // What sha512sum writes, made here since Windows has no sha512sum.
    fs::write(
        tmp.path().join("a.zip.sha512"),
        format!("{sha512}  a.zip\n"),
    )
    .unwrap();

    let checked = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert_ok(&checked);

    // A byte of the first entry's data, so the archive still opens.
    let mut bytes = fs::read(&archive).unwrap();
    bytes[100] ^= 0xff;
    fs::write(&archive, &bytes).unwrap();
    let before = snapshot(&archive);
    let out = tmp.path().join("out");
    assert_refused(
        &run(&archive, &out, &[], &[]),
        &before,
        &out,
        &["the archive's SHA-512", "a.zip.sha512", &sha512],
    );

    bytes[100] ^= 0xff;
    fs::write(&archive, &bytes).unwrap();
    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    assert!(stdout(&done).contains(&sha512), "{}", stdout(&done));
    assert!(
        stdout(&done).contains("SHA-512 matches"),
        "{}",
        stdout(&done)
    );
    assert!(!stdout(&done).contains("SHA-256"), "{}", stdout(&done));
    assert_tree(&out, &files());
    assert_consumed(&archive);
}

#[test]
fn a_sha512sums_file_says_sha512() {
    use sha2::Sha512;
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let sha512: String = Sha512::digest(fs::read(&archive).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    fs::write(
        tmp.path().join("SHA512SUMS"),
        format!("{sha512}  game.tar\n"),
    )
    .unwrap();
    let out = tmp.path().join("out");

    let done = run(&archive, &out, &[], &[]);
    assert_ok(&done);
    assert!(
        stdout(&done).contains("SHA-512 matches"),
        "{}",
        stdout(&done)
    );
    assert!(stdout(&done).contains("SHA512SUMS"), "{}", stdout(&done));
    assert_tree(&out, &files());
    assert_consumed(&archive);
}
