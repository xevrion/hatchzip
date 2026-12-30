//! Password-protected archives: the right password extracts, a wrong or
//! missing one is refused before a single byte of the archive changes.

mod common;

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use sevenz_rust2::encoder_options::AesEncoderOptions;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderMethod, Password};
use tempfile::TempDir;
use zip::unstable::write::FileOptionsExt;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::{AesMode, CompressionMethod};

const PW: &str = "correct horse";

enum Crypto {
    Aes,
    /// The original ZIP encryption, still what most tools write by default.
    Legacy,
    /// Only every other file is encrypted, as some tools produce.
    Mixed,
}

fn build_zip(dir: &Path, files: &Files, crypto: Crypto) -> PathBuf {
    build_zip_with(dir, files, crypto, PW)
}

fn build_zip_with(dir: &Path, files: &Files, crypto: Crypto, pw: &str) -> PathBuf {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (i, (name, data)) in files.iter().enumerate() {
        let base = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let opts = match crypto {
            Crypto::Aes => base.with_aes_encryption(AesMode::Aes256, pw),
            Crypto::Legacy => base.with_deprecated_encryption(pw.as_bytes()).unwrap(),
            Crypto::Mixed if i % 2 == 0 => base.with_aes_encryption(AesMode::Aes256, pw),
            Crypto::Mixed => base,
        };
        zip.start_file(name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    let path = dir.join("locked.zip");
    fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
    path
}

/// AES on the data and on the header, so even the file list is secret.
fn build_7z(dir: &Path, files: &Files) -> PathBuf {
    let path = dir.join("locked.7z");
    let mut w = ArchiveWriter::create(&path).unwrap();
    w.set_content_methods(vec![
        AesEncoderOptions::new(Password::new(PW)).into(),
        EncoderMethod::LZMA2.into(),
    ]);
    w.set_encrypt_header(true);
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    for (name, data) in files {
        w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
            .unwrap();
    }
    w.finish().unwrap();
    path
}

fn extract_with(
    archive: &Path,
    out: &Path,
    password: Option<&str>,
    env: &[(&str, &str)],
) -> std::process::Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    if let Some(p) = password {
        args.extend(["--password", p]);
    }
    hatchzip(&args, env)
}

fn assert_untouched(archive: &Path, before: &[u8]) {
    assert_eq!(fs::read(archive).unwrap(), before, "the archive changed");
    for p in side_files(archive) {
        assert!(!p.exists(), "{} should not exist", p.display());
    }
}

#[test]
fn aes_zip_extracts_with_the_right_password() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files, Crypto::Aes);
    let out = tmp.path().join("out");

    assert_ok(&extract_with(&archive, &out, Some(PW), &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// A native split ZIP of AES entries: their 0x9901 fields and AE-2 CRCs of
/// 0 pass the checks against the local headers, and a run killed after
/// some commits resumes with the password given again.
#[test]
fn aes_native_split_zip_extracts_and_resumes() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let whole = build_zip(tmp.path(), &files, Crypto::Aes);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let segments = split_zip_segments(&bytes, &Split::default());
    let first = write_split_zip(tmp.path(), "locked", &segments, false);
    let out = tmp.path().join("out");

    let crashed = extract_with(
        &first,
        &out,
        Some(PW),
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "8"),
        ],
    );
    assert!(!crashed.status.success(), "should have crashed");
    assert_ok(&extract_with(&first, &out, Some(PW), &[]));
    assert_tree(&out, &files);
    assert!(split_zip_parts(&first).is_empty(), "segments left");
}

#[test]
fn zipcrypto_zip_extracts_with_the_password_from_the_environment() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files, Crypto::Legacy);
    let out = tmp.path().join("out");

    assert_ok(&extract_with(
        &archive,
        &out,
        None,
        &[("HATCHZIP_PASSWORD", PW)],
    ));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn partly_encrypted_zip_extracts() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files, Crypto::Mixed);
    let out = tmp.path().join("out");

    assert_ok(&extract_with(&archive, &out, Some(PW), &[]));
    assert_tree(&out, &files);
}

#[test]
fn wrong_password_changes_nothing() {
    for crypto in [Crypto::Aes, Crypto::Legacy] {
        let tmp = TempDir::new().unwrap();
        let archive = build_zip(tmp.path(), &sample_files(), crypto);
        let before = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");

        let run = extract_with(&archive, &out, Some("not it"), &[]);
        assert_eq!(run.status.code(), Some(5));
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            stderr.contains(
                "error: incorrect password. The password given does not open this archive."
            ),
            "{stderr}"
        );
        // Nothing is asked again, so the error alone says it.
        assert!(!stderr.contains("Incorrect password."), "{stderr}");
        // It was passed with --password; don't tell the person to pass one.
        assert!(!stderr.contains("Pass --password"), "{stderr}");
        assert_untouched(&archive, &before);
        assert!(!out.exists());
    }
}

/// Files bigger than the sample the password check decodes, made small
/// here with `HATCHZIP_PASSWORD_SAMPLE`, and than the 1 MiB it reads at a
/// time.
fn big_files() -> Files {
    let mut files = Files::new();
    files.insert("game/a.bin".into(), noise(3_000_000, 1));
    files.insert("game/b.bin".into(), noise(2_500_000, 2));
    files
}

const SMALL_SAMPLE: (&str, &str) = ("HATCHZIP_PASSWORD_SAMPLE", "65536");

/// Only decrypted, never decompressed: any password decodes the data.
fn build_7z_copy(dir: &Path, files: &Files) -> PathBuf {
    let path = dir.join("locked.7z");
    let mut w = ArchiveWriter::create(&path).unwrap();
    w.set_content_methods(vec![
        AesEncoderOptions::new(Password::new(PW)).into(),
        EncoderMethod::COPY.into(),
    ]);
    // The file list in the clear, as `7z -mx0 -p` writes it, so a wrong
    // password gets past opening the archive.
    w.set_encrypt_header(false);
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    for (name, data) in files {
        w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
            .unwrap();
    }
    w.finish().unwrap();
    path
}

/// A wrong password decodes data that is only encrypted, stored ZIP
/// entries or a 7z of AES and Copy, without an error, so a sample of it
/// proves nothing. It is refused at the first file's CRC, before anything
/// is touched, as a wrong password, and the right one still works.
#[test]
fn a_wrong_password_on_data_that_is_only_encrypted_is_refused() {
    let tmp = TempDir::new().unwrap();
    let files = big_files();
    let sevenz = build_7z_copy(&folder(tmp.path(), "s"), &files);

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    for (name, data) in &files {
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .with_deprecated_encryption(PW.as_bytes())
            .unwrap();
        zip.start_file(name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    let zip_path = folder(tmp.path(), "z").join("locked.zip");
    fs::write(&zip_path, &bytes).unwrap();
    // A wrong password that ZipCrypto's check byte lets through, as about
    // one in 256 does.
    let mut reader = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let smallest = (0..reader.len())
        .filter_map(|i| {
            let e = reader.by_index_raw(i).unwrap();
            (!e.is_dir()).then(|| (e.size(), i))
        })
        .min()
        .unwrap()
        .1;
    let passes = (0..100_000)
        .map(|i| format!("wrong {i}"))
        .find(|p| reader.by_index_decrypt(smallest, p.as_bytes()).is_ok())
        .expect("a wrong password past the check byte");

    for (archive, wrong) in [(&sevenz, "wrong"), (&zip_path, passes.as_str())] {
        let before = fs::read(archive).unwrap();
        let out = archive.with_file_name("out");
        let run = extract_with(archive, &out, Some(wrong), &[SMALL_SAMPLE]);
        assert_eq!(
            run.status.code(),
            Some(5),
            "{}: {}",
            archive.display(),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_untouched(archive, &before);
        assert!(!out.exists());

        assert_ok(&extract_with(archive, &out, Some(PW), &[SMALL_SAMPLE]));
        assert_tree(&out, &files);
        assert_consumed(archive);
    }
}

#[test]
fn missing_password_without_a_terminal_says_how_to_give_one() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let before = fs::read(&archive).unwrap();

    let run = extract_with(&archive, &tmp.path().join("out"), None, &[]);
    assert_eq!(run.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&run.stderr).contains("--password"));
    assert_untouched(&archive, &before);
}

#[test]
fn list_json_reports_encrypted_archive_without_a_terminal() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let before = fs::read(&archive).unwrap();

    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);

    assert_eq!(run.status.code(), Some(5));
    assert!(!run.stderr.is_empty());

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];

    assert_eq!(
        result["archive_path"],
        archive.to_string_lossy().to_string()
    );
    assert!(result["entries"].is_null());

    let error = result["error"].as_str().unwrap();
    assert!(error.contains("password"), "{error}");

    assert_eq!(fs::read(&archive).unwrap(), before);
}

#[test]
fn encrypted_7z_needs_the_password_even_to_list() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_7z(tmp.path(), &files);
    let a = archive.to_str().unwrap();

    assert_eq!(hatchzip(&["list", a], &[]).status.code(), Some(5));
    assert_eq!(
        hatchzip(&["list", a, "--password", "nope"], &[])
            .status
            .code(),
        Some(5)
    );
    let listed = hatchzip(&["list", a, "--password", PW], &[]);
    assert_ok(&listed);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("big.pak"));

    let out = tmp.path().join("out");
    assert_ok(&extract_with(&archive, &out, Some(PW), &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn a_resumed_encrypted_run_needs_the_password_again() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files, Crypto::Aes);
    let out = tmp.path().join("out");
    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "7"),
    ];
    assert!(
        !extract_with(&archive, &out, Some(PW), &crash)
            .status
            .success()
    );

    // The password was never written down.
    let journal = fs::read_to_string(&side_files(&archive)[0]).unwrap();
    assert!(!journal.contains(PW));
    assert_eq!(
        extract_with(&archive, &out, None, &[]).status.code(),
        Some(5)
    );

    assert_ok(&extract_with(&archive, &out, Some(PW), &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// Debug builds read the answers to password prompts from standard input
/// when this is set, which is how these tests type them.
const ASK: (&str, &str) = ("HATCHZIP_ASK_ANYWAY", "1");

/// A folder of its own for each archive, since the builders name them all
/// `locked`; each is extracted next to itself into `locked`.
fn folder(tmp: &Path, name: &str) -> PathBuf {
    let dir = tmp.join(name);
    fs::create_dir(&dir).unwrap();
    dir
}

fn extract_several(archives: &[&Path], more: &[&str], env: &[(&str, &str)], input: &str) -> Output {
    let mut args = vec!["extract", "--keep-free", "0", "--yes"];
    args.extend(archives.iter().map(|a| a.to_str().unwrap()));
    args.extend(more);
    hatchzip_input(&args, env, input)
}

fn prompts(run: &Output) -> usize {
    String::from_utf8_lossy(&run.stderr)
        .matches("Password: ")
        .count()
}

/// Every file under `dir` that holds `needle`. The state folder is shared
/// with tests running at the same time, so a file that goes away while it
/// is looked at is passed over.
fn files_holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for e in entries {
        let p = e.unwrap().path();
        let Some(m) = gone_is_none(fs::symlink_metadata(&p)) else {
            continue;
        };
        if m.is_dir() {
            found.extend(files_holding(&p, needle));
        } else if m.is_file() {
            let Some(data) = gone_is_none(fs::read(&p)) else {
                continue;
            };
            if data.windows(needle.len()).any(|w| w == needle) {
                found.push(p);
            }
        }
    }
    found
}

/// `None` for a file that no longer exists; any other error panics.
fn gone_is_none<T>(r: std::io::Result<T>) -> Option<T> {
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        r => Some(r.unwrap()),
    }
}

#[cfg(unix)]
fn only_mine(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn only_mine(_path: &Path) {}

#[test]
fn one_typed_password_opens_every_archive_that_shares_it() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let a = build_zip(&folder(tmp.path(), "a"), &files, Crypto::Aes);
    let b = build_zip(&folder(tmp.path(), "b"), &files, Crypto::Legacy);
    let c = build_7z(&folder(tmp.path(), "c"), &files);

    let run = extract_several(&[&a, &b, &c], &[], &[ASK], &format!("{PW}\n"));
    assert_ok(&run);
    assert_eq!(prompts(&run), 1, "{}", String::from_utf8_lossy(&run.stderr));
    for archive in [&a, &b, &c] {
        assert_tree(&archive.with_file_name("locked"), &files);
        assert_consumed(archive);
    }
}

#[test]
fn a_reused_password_that_does_not_open_the_next_archive_falls_back_to_the_prompt() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let a = build_zip(&folder(tmp.path(), "a"), &files, Crypto::Aes);
    let b = build_zip_with(&folder(tmp.path(), "b"), &files, Crypto::Aes, "another one");

    let run = extract_several(&[&a, &b], &[], &[ASK], &format!("{PW}\nanother one\n"));
    assert_ok(&run);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(prompts(&run), 2, "{stderr}");
    assert!(stderr.contains("does not open this one"), "{stderr}");
    assert!(!stderr.contains("Incorrect password"), "{stderr}");
    for archive in [&a, &b] {
        assert_tree(&archive.with_file_name("locked"), &files);
        assert_consumed(archive);
    }
}

#[test]
fn password_file_opens_every_archive() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let a = build_zip(&folder(tmp.path(), "a"), &files, Crypto::Aes);
    let b = build_7z(&folder(tmp.path(), "b"), &files);
    let file = tmp.path().join("pw.txt");
    // Only the first line counts, without its Windows line ending.
    fs::write(&file, format!("{PW}\r\nnot this line\n")).unwrap();
    only_mine(&file);

    // The option wins over the environment variable.
    let run = extract_several(
        &[&a, &b],
        &["--password-file", file.to_str().unwrap()],
        &[ASK, ("HATCHZIP_PASSWORD", "not it")],
        "",
    );
    assert_ok(&run);
    assert_eq!(prompts(&run), 0);
    for archive in [&a, &b] {
        assert_tree(&archive.with_file_name("locked"), &files);
        assert_consumed(archive);
    }
}

#[test]
fn a_byte_order_mark_is_no_part_of_the_password() {
    // As Windows PowerShell 5.1 saves it with `Set-Content -Encoding UTF8`,
    // and with `>`, which writes UTF-16.
    let utf8 = format!("\u{feff}{PW}\r\n").into_bytes();
    let utf16: Vec<u8> = format!("\u{feff}{PW}\r\nnot this line\r\n")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    for bytes in [&utf8, &utf16] {
        let tmp = TempDir::new().unwrap();
        let files = sample_files();
        let archive = build_zip(tmp.path(), &files, Crypto::Aes);
        let file = tmp.path().join("pw.txt");
        fs::write(&file, bytes).unwrap();
        only_mine(&file);
        let run = extract_several(
            &[&archive],
            &["--password-file", file.to_str().unwrap()],
            &[ASK],
            "",
        );
        assert_ok(&run);
        assert_consumed(&archive);
    }

    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let run = extract_several(
        &[&archive],
        &["--password-stdin"],
        &[ASK],
        &format!("\u{feff}{PW}\n"),
    );
    assert_ok(&run);
}

#[cfg(unix)]
#[test]
fn a_password_file_everyone_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let before = fs::read(&archive).unwrap();
    let file = tmp.path().join("pw.txt");
    fs::write(&file, format!("{PW}\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

    let run = extract_several(
        &[&archive],
        &["--password-file", file.to_str().unwrap()],
        &[],
        "",
    );
    assert_eq!(run.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run.stderr).contains("chmod 600"));
    assert_untouched(&archive, &before);
}

#[test]
fn password_stdin_opens_every_archive_and_never_prompts() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let a = build_zip(&folder(tmp.path(), "a"), &files, Crypto::Legacy);
    let b = build_7z(&folder(tmp.path(), "b"), &files);

    let run = extract_several(&[&a, &b], &["--password-stdin"], &[ASK], &format!("{PW}\n"));
    assert_ok(&run);
    assert_eq!(prompts(&run), 0);
    for archive in [&a, &b] {
        assert_tree(&archive.with_file_name("locked"), &files);
        assert_consumed(archive);
    }

    // A wrong one ends the run: the prompt is not offered even when it
    // could be answered.
    let c = build_zip(&folder(tmp.path(), "c"), &files, Crypto::Aes);
    let before = fs::read(&c).unwrap();
    let run = extract_several(
        &[&c],
        &["--password-stdin"],
        &[ASK],
        &format!("nope\n{PW}\n"),
    );
    assert_eq!(run.status.code(), Some(5));
    assert_eq!(prompts(&run), 0);
    assert_untouched(&c, &before);
}

#[test]
fn password_options_exclude_each_other() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let before = fs::read(&archive).unwrap();
    let file = tmp.path().join("pw.txt");
    fs::write(&file, format!("{PW}\n")).unwrap();
    only_mine(&file);
    let f = file.to_str().unwrap();

    for more in [
        &["--password", PW, "--password-file", f][..],
        &["--password", PW, "--password-stdin"],
        &["--password-file", f, "--password-stdin"],
    ] {
        let run = extract_several(&[&archive], more, &[], &format!("{PW}\n"));
        assert_eq!(run.status.code(), Some(2), "{more:?}");
    }
    assert_untouched(&archive, &before);
}

#[test]
fn a_typed_password_is_never_written_down() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let a = build_zip(&folder(tmp.path(), "a"), &files, Crypto::Aes);
    let b = build_zip(&folder(tmp.path(), "b"), &files, Crypto::Aes);
    let crash = [
        ASK,
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "7"),
    ];

    // The typed password opens the first archive, which crashes part way
    // with its journal written.
    let crashed = extract_several(&[&a, &b], &[], &crash, &format!("{PW}\n"));
    assert!(!crashed.status.success(), "should have crashed");
    assert!(side_files(&a)[0].exists(), "no journal was left");

    let needle = PW.as_bytes();
    assert_eq!(files_holding(tmp.path(), needle), Vec::<PathBuf>::new());
    assert_eq!(files_holding(&state_dir(), needle), Vec::<PathBuf>::new());

    // The resumed run asks again, once for both.
    let resumed = extract_several(&[&a, &b], &[], &[ASK], &format!("{PW}\n"));
    assert_ok(&resumed);
    assert_eq!(prompts(&resumed), 1);
    for archive in [&a, &b] {
        assert_tree(&archive.with_file_name("locked"), &files);
        assert_consumed(archive);
    }
    assert_eq!(files_holding(tmp.path(), needle), Vec::<PathBuf>::new());
}

#[test]
fn test_command_checks_encrypted_data() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let a = archive.to_str().unwrap();
    assert_ok(&hatchzip(&["test", a, "--password", PW], &[]));
    assert_eq!(
        hatchzip(&["test", a, "--password", "nope"], &[])
            .status
            .code(),
        Some(5)
    );
}

/// Restore compares a file at the path of an entry the run had not
/// committed with that entry before removing it, and an encrypted entry
/// needs the password for that. Without one it is refused with nothing
/// touched, a wrong one too; with it, the run's own file goes, so the
/// archive extracts again, and a file changed since stays.
#[test]
fn restoring_an_encrypted_zip_needs_the_password_to_check_files() {
    for keep in [false, true] {
        for changed in [false, true] {
            let at = format!("keep {keep}, changed {changed}");
            let tmp = TempDir::new().unwrap();
            let files = Files::from([
                ("a.txt".to_string(), b"the archive's a\n".to_vec()),
                ("b.txt".to_string(), b"the archive's b\n".to_vec()),
                ("c.txt".to_string(), b"the archive's c\n".to_vec()),
            ]);
            let archive = build_zip(tmp.path(), &files, Crypto::Legacy);
            let out = tmp.path().join("out");
            let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
            let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
            args.extend(["--password", PW]);
            if keep {
                args.push("--keep-archive");
            }
            // c.txt is committed, b.txt is extracted and not.
            let crashed = hatchzip(
                &args,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "after-extract"),
                    ("HATCHZIP_CRASH_AFTER", "1"),
                ],
            );
            assert!(!crashed.status.success(), "{at}");
            let b = out.join("b.txt");
            assert_eq!(fs::read(&b).unwrap(), files["b.txt"], "{at}");
            if changed {
                fs::write(&b, b"mine\n").unwrap();
            }
            let held = fs::read(&b).unwrap();
            let before = fs::read(&archive).unwrap();
            let restore = |pw: Option<&str>| {
                let mut args = vec!["restore", a, "-o", o];
                if let Some(pw) = pw {
                    args.extend(["--password", pw]);
                }
                hatchzip(&args, &[])
            };

            for pw in [None, Some("wrong")] {
                let refused = restore(pw);
                assert!(!refused.status.success(), "{at}, {pw:?}");
                assert_eq!(fs::read(&b).unwrap(), held, "{at}, {pw:?}");
                assert_eq!(fs::read(&archive).unwrap(), before, "{at}, {pw:?}");
                assert!(side_files(&archive)[0].exists(), "{at}, {pw:?}");
            }

            let restored = restore(Some(PW));
            assert_ok(&restored);
            let said = String::from_utf8_lossy(&restored.stdout);
            assert!(!said.contains("could not be checked"), "{at}: {said}");
            if changed {
                assert_eq!(fs::read(&b).unwrap(), b"mine\n", "{at}");
                assert!(said.contains("changed after the run"), "{at}: {said}");
            } else {
                assert!(!b.exists(), "{at}");
                // What is left extracts again as any archive would. A kept
                // archive still holds the committed entry, whose file stays.
                let fresh = tmp.path().join("fresh");
                let to = if keep { &fresh } else { &out };
                let t = to.to_str().unwrap();
                let mut again = vec!["extract", a, "-o", t, "--keep-free", "0", "--yes"];
                again.extend(["--password", PW]);
                assert_ok(&hatchzip(&again, &[]));
                assert_tree(to, &files);
            }
            assert_no_side_files(&archive);
        }
    }
}

// -- Saved passwords -----------------------------------------------------------

/// A folder standing in for the system's password store; debug builds read
/// it instead, so no test touches the real one.
fn keychain(tmp: &Path) -> (&'static str, String) {
    let dir = tmp.join("keychain");
    ("HATCHZIP_FAKE_KEYCHAIN", dir.to_str().unwrap().to_string())
}

fn save(tmp: &Path, passwords: &[&str]) {
    let (k, v) = keychain(tmp);
    for p in passwords {
        assert_ok(&hatchzip_input(
            &["passwords", "add"],
            &[(k, &v)],
            &format!("{p}\n"),
        ));
    }
}

fn saved_count(tmp: &Path) -> String {
    let (k, v) = keychain(tmp);
    let run = hatchzip(&["passwords", "list", "--count"], &[(k, &v)]);
    assert_ok(&run);
    String::from_utf8_lossy(&run.stdout).trim().to_string()
}

/// A saved password opens AES and ZipCrypto ZIPs and a 7z with encrypted
/// headers without a prompt, after the wrong ones before it are passed
/// over quietly.
#[test]
fn saved_passwords_open_encrypted_archives_without_asking() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let a = build_zip(&folder(tmp.path(), "a"), &files, Crypto::Aes);
    let b = build_zip(&folder(tmp.path(), "b"), &files, Crypto::Legacy);
    let c = build_7z(&folder(tmp.path(), "c"), &files);
    // The newest is tried first, so PW comes last.
    save(tmp.path(), &[PW, "not this", "nor this"]);
    let (k, v) = keychain(tmp.path());

    let run = extract_several(&[&a, &b, &c], &["--saved-passwords"], &[ASK, (k, &v)], "");
    assert_ok(&run);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(prompts(&run), 0, "{stderr}");
    assert!(!stderr.contains("ncorrect"), "{stderr}");
    for archive in [&a, &b, &c] {
        assert_tree(&archive.with_file_name("locked"), &files);
        assert_consumed(archive);
    }
}

/// None of the saved passwords opens it: the prompt comes next, with no
/// "Incorrect password" for guesses the person never made.
#[test]
fn a_saved_list_that_does_not_open_it_falls_back_to_the_prompt() {
    let tmp = TempDir::new().unwrap();
    let files = sample_files();
    let archive = build_zip(tmp.path(), &files, Crypto::Aes);
    save(tmp.path(), &["wrong", "also wrong"]);
    let (k, v) = keychain(tmp.path());

    let run = extract_several(
        &[&archive],
        &["--saved-passwords"],
        &[ASK, (k, &v)],
        &format!("{PW}\n"),
    );
    assert_ok(&run);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(prompts(&run), 1, "{stderr}");
    assert!(!stderr.contains("ncorrect"), "{stderr}");
    assert_tree(&archive.with_file_name("locked"), &files);
    assert_consumed(&archive);
}

/// Without a terminal to ask on, a saved list that does not open the
/// archive ends with the password status, and nothing has changed.
#[test]
fn a_wrong_saved_list_without_a_prompt_exits_5_and_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let archive = build_7z(tmp.path(), &sample_files());
    let before = fs::read(&archive).unwrap();
    save(tmp.path(), &["wrong", "also wrong"]);
    let (k, v) = keychain(tmp.path());

    let run = extract_several(&[&archive], &["--saved-passwords"], &[(k, &v)], "");
    assert_eq!(
        run.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_untouched(&archive, &before);

    // A wrong --password is followed by the list, which opens it.
    save(tmp.path(), &[PW]);
    let run = extract_several(
        &[&archive],
        &["--saved-passwords", "--password", "given"],
        &[(k, &v)],
        "",
    );
    assert_ok(&run);
    assert_consumed(&archive);
}

/// The list is only read with --saved-passwords, so a script that never
/// asked for it behaves the same as before.
#[test]
fn the_saved_list_is_not_used_unless_asked_for() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let before = fs::read(&archive).unwrap();
    save(tmp.path(), &[PW]);
    let (k, v) = keychain(tmp.path());

    let run = extract_several(&[&archive], &[], &[(k, &v)], "");
    assert_eq!(run.status.code(), Some(5));
    assert_untouched(&archive, &before);
}

/// list and test take the list too.
#[test]
fn list_and_test_take_saved_passwords() {
    let tmp = TempDir::new().unwrap();
    let archive = build_7z(tmp.path(), &sample_files());
    save(tmp.path(), &[PW, "wrong"]);
    let (k, v) = keychain(tmp.path());
    let a = archive.to_str().unwrap();
    for command in ["list", "test"] {
        let run = hatchzip(&[command, a, "--saved-passwords"], &[(k, &v)]);
        assert_ok(&run);
        let run = hatchzip(&[command, a], &[(k, &v)]);
        assert_eq!(run.status.code(), Some(5), "{command}");
    }
}

/// Add, count, remove and clear, and no output ever holds a password.
#[test]
fn the_passwords_command_manages_the_list_and_never_prints_one() {
    let tmp = TempDir::new().unwrap();
    let (k, v) = keychain(tmp.path());
    let env = [(k, v.as_str())];
    let mut outputs = Vec::new();
    let mut run = |args: &[&str], input: &str| {
        let out = hatchzip_input(args, &env, input);
        outputs.push(out.clone());
        out
    };

    assert_eq!(saved_count(tmp.path()), "0");
    assert_ok(&run(&["passwords", "add"], "first secret\n"));
    assert_ok(&run(&["passwords", "add"], "second secret\r\n"));
    let again = run(&["passwords", "add"], "first secret\n");
    assert_ok(&again);
    assert!(String::from_utf8_lossy(&again.stdout).contains("saved already"));
    assert_eq!(saved_count(tmp.path()), "2");
    let listed = run(&["passwords", "list"], "");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout).trim(),
        "2 passwords are saved."
    );

    let missing = run(&["passwords", "remove"], "never saved\n");
    assert_eq!(missing.status.code(), Some(1));
    assert_ok(&run(&["passwords", "remove"], "second secret\n"));
    assert_eq!(saved_count(tmp.path()), "1");
    assert_eq!(run(&["passwords", "add"], "\n").status.code(), Some(1));
    // A byte order mark is not part of the password, nor a password by itself.
    assert_ok(&run(&["passwords", "add"], "\u{feff}third secret\r\n"));
    assert_ok(&run(&["passwords", "remove"], "third secret\n"));
    assert_eq!(
        run(&["passwords", "add"], "\u{feff}\n").status.code(),
        Some(1)
    );

    let cleared = run(&["passwords", "clear"], "");
    assert_ok(&cleared);
    assert!(String::from_utf8_lossy(&cleared.stdout).contains("Removed 1 saved password."));
    assert_eq!(saved_count(tmp.path()), "0");

    for out in &outputs {
        let text = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
        let text = String::from_utf8_lossy(&text);
        assert!(!text.contains("secret"), "{text}");
    }
}

/// A list the program can't read is refused before anything is touched,
/// with the way out in the message.
#[test]
fn a_damaged_saved_list_is_refused_before_anything_changes() {
    let tmp = TempDir::new().unwrap();
    let archive = build_zip(tmp.path(), &sample_files(), Crypto::Aes);
    let before = fs::read(&archive).unwrap();
    let (k, v) = keychain(tmp.path());
    fs::create_dir(&v).unwrap();
    fs::write(Path::new(&v).join("saved-passwords"), "garbage").unwrap();

    let run = extract_several(&[&archive], &["--saved-passwords"], &[(k, &v)], "");
    assert_eq!(run.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("hatchzip passwords clear"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_untouched(&archive, &before);
    assert_ok(&hatchzip(&["passwords", "clear"], &[(k, &v)]));
    assert_eq!(saved_count(tmp.path()), "0");
}

/// restore takes the saved passwords too: a wrong one in front is passed
/// over without a word, and the right one checks the files it removes.
#[test]
fn restore_takes_saved_passwords() {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([
        ("a.txt".to_string(), b"the archive's a\n".to_vec()),
        ("b.txt".to_string(), b"the archive's b\n".to_vec()),
        ("c.txt".to_string(), b"the archive's c\n".to_vec()),
    ]);
    let archive = build_zip(tmp.path(), &files, Crypto::Legacy);
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let crashed = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--password",
            PW,
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(!crashed.status.success());
    save(tmp.path(), &[PW, "not it"]);
    let (k, v) = keychain(tmp.path());

    let refused = hatchzip(&["restore", a, "-o", o], &[(k, &v)]);
    assert!(!refused.status.success());
    let restored = hatchzip(&["restore", a, "-o", o, "--saved-passwords"], &[(k, &v)]);
    assert_ok(&restored);
    let said = String::from_utf8_lossy(&restored.stderr);
    assert!(!said.contains("ncorrect"), "{said}");
    assert!(!out.join("b.txt").exists());
    assert_no_side_files(&archive);
}

#[test]
fn watch_ignores_environment_passwords_and_accepts_a_file() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let files = sample_files();
    let archive = build_zip(dir, &files, Crypto::Aes);
    let args = [
        "watch",
        dir.to_str().unwrap(),
        "--once",
        "--settle",
        "0",
        "--keep-free",
        "0",
    ];
    let refused = hatchzip(&args, &[("HATCHZIP_PASSWORD", PW)]);
    assert!(!refused.status.success());
    assert!(!dir.join("locked").exists());
    let password = tempfile::NamedTempFile::new().unwrap();
    fs::write(password.path(), PW).unwrap();
    fs::rename(archive, dir.join("retry.zip")).unwrap();
    let mut args = args.to_vec();
    args.extend(["--password-file", password.path().to_str().unwrap()]);
    assert_ok(&hatchzip(&args, &[]));
    assert_tree(&dir.join("retry"), &files);
}
