//! `hatchzip pack` with a password: every file a WinZip AES-256 entry that
//! extract, the zip crate and 7-Zip open with that password only, and a
//! pack that removes its sources killed and resumed or restored, where a
//! missing or wrong password is refused before anything changes and the
//! journal never holds the password.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Output;

use tempfile::TempDir;

use common::{Secret, assert_ok, hatchzip, hatchzip_input, manifest, sample, seven_zip};

/// The passwords the tests use. The right one keeps a letter outside ASCII.
static PW: Secret = Secret::new("caf\u{e9} hunter2 ");
static OTHER: Secret = Secret::new("not the one ");
/// A password with a letter that Central European Windows writes in its
/// code page and Western European Windows does not, so its form there is
/// never the one this system writes.
static CENTRAL: Secret = Secret::new("k\u{151} hunter2 ");

/// `CENTRAL` in Windows-1250, the form a Central European Windows computer
/// encrypts it with.
fn central_1250() -> Vec<u8> {
    CENTRAL
        .chars()
        .map(|c| if c == '\u{151}' { 0xf5 } else { c as u8 })
        .collect()
}

/// The bytes HatchZip encrypts `password` with on this system, which is
/// what a reader that takes bytes, such as the zip crate, needs.
fn bytes_of(password: &str) -> Vec<u8> {
    hatchzip_core::pack::Password::new(password)
        .unwrap()
        .as_bytes()
        .to_vec()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

struct Tree {
    tmp: TempDir,
    src: PathBuf,
    archive: PathBuf,
    work: PathBuf,
    journal: PathBuf,
}

fn tree() -> Tree {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    Tree {
        archive: tmp.path().join("site.zip"),
        work: tmp.path().join("site.zip.hatchzip-packing"),
        journal: tmp.path().join("site.zip.hatchzip-pack"),
        src,
        tmp,
    }
}

fn pw(password: &str) -> [(&str, &str); 1] {
    [("HATCHZIP_PASSWORD", password)]
}

fn keep(t: &Tree, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec!["pack", s(&t.src), "-o", s(&t.archive), "--keep-source"];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn remove(t: &Tree, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec![
        "pack",
        s(&t.src),
        "-o",
        s(&t.archive),
        "--remove-sources",
        "--yes",
        "--keep-free",
        "0",
    ];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn restore(t: &Tree, env: &[(&str, &str)]) -> Output {
    hatchzip(
        &["pack", "--restore", s(&t.archive), "--keep-free", "0"],
        env,
    )
}

/// `extract --yes`, which removes the archive as it goes.
fn extract(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    hatchzip(
        &[
            "extract",
            s(archive),
            "-o",
            s(out),
            "--keep-free",
            "0",
            "--yes",
        ],
        env,
    )
}

fn assert_status(out: &Output, code: i32, when: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{when}\nstdout:\n{}\nstderr:\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

/// Every file of the archive is encrypted and opens with `PW` only, and
/// no folder or link is.
fn assert_encrypted(archive: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    let mut seen = 0;
    for i in 0..zip.len() {
        let raw = zip.by_index_raw(i).unwrap();
        let name = raw.name().unwrap().into_owned();
        let file = !raw.is_dir() && !raw.is_symlink();
        assert_eq!(raw.encrypted(), file, "{name}");
        drop(raw);
        if !file {
            continue;
        }
        assert!(zip.by_index(i).is_err(), "{name} opens without a password");
        assert!(
            zip.by_index_decrypt(i, &bytes_of(&OTHER)).is_err(),
            "{name} opens with another password"
        );
        let mut data = Vec::new();
        zip.by_index_decrypt(i, &bytes_of(&PW))
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        assert!(data == files[&name], "{name} differs");
        seen += 1;
    }
    assert_eq!(seen, files.len());
}

fn files_of(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let m = fs::symlink_metadata(&p).unwrap();
            if m.is_dir() {
                walk(root, &p, out);
            } else if m.is_file() {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy();
                out.insert(rel.replace('\\', "/"), fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn a_packed_folder_opens_with_its_password_only() {
    let t = tree();
    let files = files_of(&t.src);
    let before = manifest(&t.src);
    let out = keep(&t, &["--encrypt"], &pw(&PW));
    assert_ok(&out);
    assert!(text(&out.stdout).contains("AES-256"), "{out:?}");
    assert_eq!(manifest(&t.src), before, "the folder changed");
    assert_encrypted(&t.archive, &files);
    let packed = fs::read(&t.archive).unwrap();

    // 7-Zip tests every entry: it decrypts each file and checks its
    // authentication code. Extracting would stop at the sample's link to
    // ../index.html, which 7-Zip refuses as a way out of the folder.
    if let Some(seven) = seven_zip() {
        let test = |password: &str| {
            std::process::Command::new(seven)
                .args(["t", &format!("-p{password}")])
                .arg(&t.archive)
                .output()
                .unwrap()
        };
        let o = test(&PW);
        assert!(o.status.success(), "7-Zip failed: {}", text(&o.stdout));
        assert!(
            text(&o.stdout).contains("Everything is Ok"),
            "{}",
            text(&o.stdout)
        );
        assert!(
            !test(&OTHER).status.success(),
            "7-Zip took the wrong password"
        );
    } else {
        eprintln!("7-Zip is not installed; only HatchZip and the zip crate read the archive");
    }

    // Extract refuses no password and a wrong one, and removes nothing.
    let out_dir = t.tmp.path().join("out");
    assert_status(&extract(&t.archive, &out_dir, &[]), 5, "no password");
    assert_status(&extract(&t.archive, &out_dir, &pw(&OTHER)), 5, "wrong");
    assert_eq!(fs::read(&t.archive).unwrap(), packed);
    assert_ok(&extract(&t.archive, &out_dir, &pw(&PW)));
    assert!(!t.archive.exists());
    assert_eq!(manifest(&out_dir), before);
}

#[test]
fn every_way_extract_takes_a_password_packs_with_it() {
    let t = tree();
    let files = files_of(&t.src);
    let file = t.tmp.path().join("pw.txt");
    fs::write(&file, format!("{PW}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_ok(&keep(&t, &["--password-file", s(&file)], &[]));
    assert_encrypted(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    let mut args = vec!["pack", s(&t.src), "-o", s(&t.archive), "--keep-source"];
    args.push("--password-stdin");
    assert_ok(&hatchzip_input(&args, &[], &format!("{PW}\n")));
    assert_encrypted(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    assert_ok(&keep(&t, &["--password", &*PW], &[]));
    assert_encrypted(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    // Typed twice at the prompt; two that differ write nothing.
    let ask = [("HATCHZIP_ASK_ANYWAY", "1")];
    let mut args = vec!["pack", s(&t.src), "-o", s(&t.archive), "--keep-source"];
    args.push("--encrypt");
    let out = hatchzip_input(&args, &ask, &format!("{PW}\n{OTHER}\n"));
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("differ"), "{out:?}");
    assert!(!t.archive.exists());
    assert_ok(&hatchzip_input(&args, &ask, &format!("{PW}\n{PW}\n")));
    assert_encrypted(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    // HATCHZIP_PASSWORD alone does not encrypt: it may be set for extract.
    assert_ok(&keep(&t, &[], &pw(&PW)));
    let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
    assert!(!zip.by_name("index.html").unwrap().encrypted());
}

/// Neither the password nor its bytes in any encoding are in the journal,
/// and no encrypted entry there carries a CRC of its content.
fn assert_journal_holds_no_secret(t: &Tree) {
    let bytes = fs::read(&t.journal).unwrap();
    let latin1: Vec<u8> = PW.chars().map(|c| c as u8).collect();
    for needle in [PW.as_bytes(), PW.tail().as_bytes(), &latin1, &bytes_of(&PW)] {
        assert!(
            !bytes.windows(needle.len()).any(|w| w == needle),
            "the journal holds the password"
        );
    }
    let snapshot = &bytes[..bytes.iter().position(|&b| b == b'\n').unwrap()];
    let j: serde_json::Value = serde_json::from_slice(snapshot).unwrap();
    assert_eq!(j["version"], 3, "an encrypted pack's journal is version 3");
    assert_eq!(j["encrypted"], true);
    let text = text(&bytes);
    for key in ["password", "salt", "key", "verif"] {
        assert!(!text.contains(key), "the journal names a {key}");
    }
}

/// What is in the folder, the archive being written and the journal, byte
/// for byte, to tell that a refused run changed none of them.
fn state(t: &Tree) -> (BTreeMap<String, Vec<u8>>, Vec<u8>, Vec<u8>) {
    (
        files_of(&t.src),
        fs::read(&t.work).unwrap_or_default(),
        fs::read(&t.journal).unwrap(),
    )
}

/// Killed after the second batch's files were removed, so the archive
/// holds encrypted entries and the folder holds the rest.
fn killed_halfway(t: &Tree) {
    let out = remove(
        t,
        &["--encrypt"],
        &[
            ("HATCHZIP_PASSWORD", &*PW),
            ("HATCHZIP_BATCH_ENTRIES", "3"),
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ("HATCHZIP_CRASH_AFTER", "4"),
        ],
    );
    assert!(!out.status.success(), "should have crashed: {out:?}");
    assert!(t.journal.exists() && t.work.exists());
    assert_journal_holds_no_secret(t);
}

/// The first batch is already gone when the next encrypted entry is
/// interrupted. Both recovery paths must discard the unfinished entry.
#[test]
fn encrypted_pieces_can_be_resumed_or_restored_on_another_core_count() {
    for undo in [false, true] {
        let t = tree();
        let first = t.src.join("00-first.log");
        let second = t.src.join("01-second.bin");
        fs::write(&first, b"first entry\n").unwrap();
        let mut data = common::noise(2 << 20, 42);
        data.resize(3 << 20, 0);
        fs::write(&second, data).unwrap();
        let files = files_of(&t.src);
        let before = manifest(&t.src);
        let out = remove(
            &t,
            &["--encrypt"],
            &[
                ("HATCHZIP_PASSWORD", &*PW),
                ("HATCHZIP_CORES", "4"),
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "pack-after-piece"),
            ],
        );
        assert!(!out.status.success(), "should have crashed: {out:?}");
        assert!(!first.exists() && t.journal.exists());
        assert!(fs::read(&second).unwrap() == files["01-second.bin"]);
        // The interrupted entry has ciphertext on disk beyond the commit.
        assert!(fs::metadata(&t.work).unwrap().len() > 1 << 20);

        let env = [("HATCHZIP_PASSWORD", &*PW), ("HATCHZIP_CORES", "1")];
        if undo {
            assert_ok(&restore(&t, &env));
        } else {
            assert_ok(&remove(&t, &[], &env));
            assert!(!t.src.exists());
            assert_encrypted(&t.archive, &files);
            assert_ok(&extract(&t.archive, &t.src, &env));
        }
        assert_eq!(manifest(&t.src), before);
        assert!(!t.journal.exists() && !t.work.exists() && !t.archive.exists());
    }
}

#[test]
fn a_resume_needs_the_same_password_and_changes_nothing_without_it() {
    let t = tree();
    let before = manifest(&t.src);
    let files = files_of(&t.src);
    killed_halfway(&t);
    let halfway = state(&t);
    assert!(halfway.0.len() < files.len(), "nothing was removed yet");

    // No password where none can be asked for, and a wrong one.
    assert_status(&remove(&t, &[], &[]), 5, "no password");
    assert_eq!(
        state(&t),
        halfway,
        "a resume with no password changed something"
    );
    let out = remove(&t, &[], &pw(&OTHER));
    assert_status(&out, 5, "wrong password");
    assert_eq!(
        state(&t),
        halfway,
        "a resume with a wrong password changed something"
    );
    // Wrong at the prompt three times.
    let ask = [("HATCHZIP_ASK_ANYWAY", "1")];
    let mut args = vec![
        "pack",
        s(&t.src),
        "-o",
        s(&t.archive),
        "--remove-sources",
        "--yes",
        "--keep-free",
        "0",
    ];
    let three = format!("{OTHER}\n{OTHER}\n{OTHER}\n");
    assert_status(&hatchzip_input(&args, &ask, &three), 5, "typed wrong");
    assert_eq!(state(&t), halfway);

    // The same password goes on, typed at the prompt after a wrong one.
    args.push("--encrypt");
    let out = hatchzip_input(&args, &ask, &format!("{OTHER}\n{PW}\n"));
    assert_ok(&out);
    assert!(text(&out.stderr).contains("Incorrect password"), "{out:?}");
    assert!(!t.src.exists() && !t.journal.exists() && !t.work.exists());
    assert_encrypted(&t.archive, &files);
    assert_ok(&extract(&t.archive, &t.src, &pw(&PW)));
    assert_eq!(manifest(&t.src), before);
}

#[test]
fn every_crash_point_resumes_with_the_password() {
    for (point, after) in [
        ("pack-after-entry", "1"),
        ("pack-after-flush", "1"),
        ("pack-after-verify", "1"),
        ("pack-after-journal", "1"),
        ("pack-after-remove", "1"),
        ("pack-after-index", "0"),
    ] {
        let t = tree();
        let before = manifest(&t.src);
        let files = files_of(&t.src);
        let out = remove(
            &t,
            &["--encrypt"],
            &[
                ("HATCHZIP_PASSWORD", &*PW),
                ("HATCHZIP_BATCH_ENTRIES", "3"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ],
        );
        assert!(!out.status.success(), "{point} should have crashed");
        if t.journal.exists() {
            assert_journal_holds_no_secret(&t);
        }
        assert_ok(&remove(&t, &[], &pw(&PW)));
        assert!(!t.src.exists(), "{point}");
        assert_encrypted(&t.archive, &files);
        assert_ok(&extract(&t.archive, &t.src, &pw(&PW)));
        assert_eq!(manifest(&t.src), before, "{point}");
    }
}

/// Until an encrypted file is committed, nothing can tell a mistyped
/// password from the one the pack began with, so it is asked for twice. One
/// given another way is taken, and the output says every file gets it.
#[test]
fn a_typo_before_the_first_commit_does_not_encrypt_the_pack() {
    let ask = [("HATCHZIP_ASK_ANYWAY", "1")];
    for point in ["pack-after-start", "pack-after-entry", "pack-after-verify"] {
        let begun = || {
            let t = tree();
            let out = remove(
                &t,
                &["--encrypt"],
                &[
                    ("HATCHZIP_PASSWORD", &*PW),
                    ("HATCHZIP_BATCH_ENTRIES", "3"),
                    ("HATCHZIP_CRASH_AT", point),
                ],
            );
            assert!(!out.status.success(), "{point} should have crashed");
            t
        };
        let t = begun();
        let before = manifest(&t.src);
        let files = files_of(&t.src);
        let halfway = state(&t);
        let args = [
            "pack",
            s(&t.src),
            "-o",
            s(&t.archive),
            "--remove-sources",
            "--yes",
            "--keep-free",
            "0",
        ];
        assert_status(&remove(&t, &[], &[]), 5, "no password");
        for typed in [format!("{OTHER}\n"), format!("{OTHER}\n{PW}\n")] {
            let out = hatchzip_input(&args, &ask, &typed);
            assert!(!out.status.success(), "{point}: {out:?}");
            assert!(!text(&out.stderr).contains("it began with"), "{out:?}");
            assert_eq!(state(&t), halfway, "{point}: {typed:?}");
        }
        assert_ok(&hatchzip_input(&args, &ask, &format!("{PW}\n{PW}\n")));
        assert_encrypted(&t.archive, &files);
        assert_ok(&extract(&t.archive, &t.src, &pw(&PW)));
        assert_eq!(manifest(&t.src), before, "{point}");

        let t = begun();
        let out = remove(&t, &[], &pw(&OTHER));
        assert_ok(&out);
        assert!(
            text(&out.stderr).contains("every file gets the password given now"),
            "{out:?}"
        );
        assert_ok(&extract(&t.archive, &t.src, &pw(&OTHER)));
        assert_eq!(manifest(&t.src), before, "{point}");

        // Nothing is encrypted, so putting the files back needs none.
        let t = begun();
        assert_ok(&restore(&t, &[]));
        assert_eq!(manifest(&t.src), before, "{point}");
        assert!(!t.work.exists() && !t.journal.exists());
    }
}

/// A restore killed when the pack had already removed the folder: the pack
/// says to go on with the restore, not that the folder cannot be opened.
#[test]
fn a_pack_whose_restore_was_killed_names_the_restore() {
    let t = tree();
    let before = manifest(&t.src);
    for _ in 0..50 {
        if !t.src.exists() {
            break;
        }
        remove(&t, &[], &[("HATCHZIP_CRASH_AT", "pack-after-rmdir")]);
    }
    assert!(!t.src.exists() && t.journal.exists());
    restore(&t, &[("HATCHZIP_CRASH_AT", "pack-restore-marked")]);
    let out = remove(&t, &[], &[]);
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("pack --restore"), "{out:?}");
    assert_ok(&restore(&t, &[]));
    assert_eq!(manifest(&t.src), before);
}

#[test]
fn a_restore_needs_the_password() {
    let t = tree();
    let before = manifest(&t.src);
    killed_halfway(&t);
    let halfway = state(&t);
    assert_status(&restore(&t, &[]), 5, "no password");
    assert_eq!(state(&t), halfway);
    assert_status(&restore(&t, &pw(&OTHER)), 5, "wrong password");
    assert_eq!(state(&t), halfway);
    assert_ok(&restore(&t, &pw(&PW)));
    assert_eq!(manifest(&t.src), before);
    assert!(!t.archive.exists() && !t.work.exists() && !t.journal.exists());
}

#[test]
fn a_pack_that_began_without_a_password_is_not_resumed_with_one() {
    let t = tree();
    let out = remove(
        &t,
        &[],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "3"),
            ("HATCHZIP_CRASH_AT", "pack-after-remove"),
            ("HATCHZIP_CRASH_AFTER", "4"),
        ],
    );
    assert!(!out.status.success());
    let halfway = state(&t);
    // A password given, and --encrypt with the password from the
    // environment or with none at all: each would finish it in the clear.
    for (extra, env) in [
        (&["--password", &*PW][..], &[][..]),
        (&["--encrypt"][..], &pw(&PW)[..]),
        (&["--encrypt"][..], &[][..]),
    ] {
        let out = remove(&t, extra, env);
        assert!(!out.status.success(), "{extra:?}: {out:?}");
        assert!(
            text(&out.stderr).contains("began without a password"),
            "{extra:?}: {out:?}"
        );
        assert_eq!(state(&t), halfway, "{extra:?}");
    }
    assert_ok(&remove(&t, &[], &[]));
    let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
    assert!(!zip.by_name("index.html").unwrap().encrypted());
}

/// The records appended to a journal after its snapshot, applied: every
/// committed entry. Each record is its length and CRC-32, 4 bytes each,
/// then its JSON.
fn committed_entries(journal: &Path) -> Vec<serde_json::Value> {
    let bytes = fs::read(journal).unwrap();
    let line = bytes.iter().position(|&b| b == b'\n').unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&bytes[..line]).unwrap();
    let mut entries = snapshot["entries"].as_array().unwrap().clone();
    let mut at = line + 1;
    while let Some(head) = bytes.get(at..at + 8) {
        let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
        let Some(body) = bytes.get(at + 8..at + 8 + len) else {
            break;
        };
        if len == 0 {
            break;
        }
        let r: serde_json::Value = serde_json::from_slice(body).unwrap();
        if let Some(c) = r.get("commit") {
            entries.push(c["entry"].clone());
        }
        at += 8 + len;
    }
    entries
}

/// The smallest committed file is damaged: its authentication code no
/// longer matches. The password is checked on the next one instead, so the
/// right one still goes on and a wrong one is still refused as wrong.
#[test]
fn a_damaged_entry_does_not_hide_a_right_or_a_wrong_password() {
    let t = tree();
    killed_halfway(&t);
    let entries = committed_entries(&t.journal);
    let smallest = entries
        .iter()
        .filter(|e| e["encrypted"] == true)
        .min_by_key(|e| e["compressed"].as_u64().unwrap())
        .unwrap();
    let mut work = fs::read(&t.work).unwrap();
    let at = smallest["offset"].as_u64().unwrap() as usize;
    let len = |i: usize| usize::from(u16::from_le_bytes([work[at + i], work[at + i + 1]]));
    let last = at + 30 + len(26) + len(28) + smallest["compressed"].as_u64().unwrap() as usize - 1;
    work[last] ^= 0xff;
    fs::write(&t.work, &work).unwrap();
    let damaged = state(&t);

    assert_status(&remove(&t, &[], &pw(&OTHER)), 5, "wrong password");
    assert_eq!(state(&t), damaged);
    assert_ok(&remove(&t, &[], &pw(&PW)));
    assert!(!t.src.exists() && t.archive.exists());
}

/// A pack killed once its index is written has only its name left, which
/// needs no password: a wrong one given is not checked and does no harm.
#[test]
fn a_finished_pack_needs_no_password_to_take_its_name() {
    let t = tree();
    let before = manifest(&t.src);
    let out = remove(
        &t,
        &["--encrypt"],
        &[
            ("HATCHZIP_PASSWORD", &*PW),
            ("HATCHZIP_CRASH_AT", "pack-after-done"),
        ],
    );
    assert!(!out.status.success(), "should have crashed: {out:?}");
    assert_ok(&remove(&t, &["--password", &*OTHER], &[]));
    assert!(t.archive.exists() && !t.journal.exists());
    assert_ok(&extract(&t.archive, &t.src, &pw(&PW)));
    assert_eq!(manifest(&t.src), before);
}

#[test]
fn restore_after_pack_done_checks_password_before_renaming_work_file() {
    let t = tree();
    let before = manifest(&t.src);
    let out = remove(
        &t,
        &["--encrypt"],
        &[
            ("HATCHZIP_PASSWORD", &*PW),
            ("HATCHZIP_CRASH_AT", "pack-after-done"),
        ],
    );
    assert!(!out.status.success(), "should have crashed: {out:?}");
    let crashed = state(&t);

    assert_status(&restore(&t, &pw(&OTHER)), 5, "wrong password");
    assert_eq!(state(&t), crashed, "wrong password must modify nothing");

    assert_ok(&restore(&t, &pw(&PW)));
    assert_eq!(manifest(&t.src), before);
    assert!(!t.archive.exists() && !t.journal.exists());
}

/// A pack begun on a computer that encrypts the password in another form
/// (forced here with the debug knob, as a Central European Windows would)
/// goes on and is put back on this one with the same password: the check
/// finds the form the archive holds and the run keeps to it, so every entry
/// of the finished archive is in that one form.
#[test]
fn a_pack_begun_where_the_password_has_another_form_resumes_and_restores() {
    assert_ne!(
        bytes_of(&CENTRAL),
        central_1250(),
        "this system writes 1250"
    );
    let begun = |t: &Tree| {
        let out = remove(
            t,
            &["--encrypt"],
            &[
                ("HATCHZIP_PASSWORD", &*CENTRAL),
                ("HATCHZIP_PACK_PASSWORD_FORM", "windows-1250"),
                ("HATCHZIP_BATCH_ENTRIES", "3"),
                ("HATCHZIP_CRASH_AT", "pack-after-remove"),
                ("HATCHZIP_CRASH_AFTER", "4"),
            ],
        );
        assert!(!out.status.success(), "should have crashed: {out:?}");
    };

    let t = tree();
    let before = manifest(&t.src);
    begun(&t);
    assert_ok(&remove(&t, &[], &pw(&CENTRAL)));
    assert!(!t.src.exists() && t.archive.exists());
    let mut zip = zip::ZipArchive::new(fs::File::open(&t.archive).unwrap()).unwrap();
    for i in 0..zip.len() {
        let raw = zip.by_index_raw(i).unwrap();
        let name = raw.name().unwrap().into_owned();
        let file = raw.encrypted();
        drop(raw);
        if file {
            let mut data = Vec::new();
            zip.by_index_decrypt(i, &central_1250())
                .unwrap_or_else(|e| panic!("{name} is not in the form it began with: {e}"))
                .read_to_end(&mut data)
                .unwrap();
        }
    }
    drop(zip);
    assert_ok(&extract(&t.archive, &t.src, &pw(&CENTRAL)));
    assert_eq!(manifest(&t.src), before);

    let t = tree();
    begun(&t);
    assert_status(&restore(&t, &pw(&OTHER)), 5, "wrong password");
    assert_ok(&restore(&t, &pw(&CENTRAL)));
    assert_eq!(manifest(&t.src), before);
    assert!(!t.archive.exists() && !t.work.exists() && !t.journal.exists());
}
