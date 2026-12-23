//! `hatchzip pack --format 7z --keep-source` with a password: every file
//! block and the index are AES-256 encrypted, only the same password opens
//! the archive in HatchZip and 7-Zip, and no option writes before refusing.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use tempfile::TempDir;

use common::{Secret, assert_ok, hatchzip, hatchzip_input, manifest, noise, seven_zip};

static PW: Secret = Secret::new("caf\u{e9} hunter2 ");
static OTHER: Secret = Secret::new("not the one ");

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn wide(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

struct Tree {
    tmp: TempDir,
    src: PathBuf,
    archive: PathBuf,
}

/// Regular files, nested and Unicode names, empty files and folders, and
/// no symbolic links (7z packing refuses them).
fn tree() -> Tree {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("site");
    fs::create_dir_all(src.join("nested/empty")).unwrap();
    fs::write(src.join("index.html"), b"<p>hello</p>\n".repeat(20_000)).unwrap();
    fs::write(src.join("media-noise.bin"), noise(300_000, 7)).unwrap();
    fs::write(src.join("the-hidden-name-7f3a.txt"), b"secret contents").unwrap();
    fs::write(src.join("empty.txt"), []).unwrap();
    let unicode = src.join("na\u{ef}ve r\u{e9}sum\u{e9}/\u{65e5}\u{672c}\u{8a9e}.txt");
    fs::create_dir_all(unicode.parent().unwrap()).unwrap();
    fs::write(unicode, "unicode names survive\n").unwrap();
    for (i, name) in ["index.html", "media-noise.bin", "empty.txt"]
        .into_iter()
        .enumerate()
    {
        common::set_mtime(&src.join(name), 1_000_000_000 + i as u64 * 86_400 * 31);
    }
    Tree {
        archive: tmp.path().join("site.7z"),
        src,
        tmp,
    }
}

fn tiny_tree() -> Tree {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("tiny");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("secret.txt"), b"secret contents\n".repeat(1000)).unwrap();
    Tree {
        archive: tmp.path().join("tiny.7z"),
        src,
        tmp,
    }
}

fn pack(t: &Tree, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec![
        "pack",
        s(&t.src),
        "-o",
        s(&t.archive),
        "--keep-source",
        "--format",
        "7z",
    ];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

fn pw(password: &str) -> [(&str, &str); 1] {
    [("HATCHZIP_PASSWORD", password)]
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

fn assert_opens_with_password_only(archive: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let mut reader = sevenz_rust2::ArchiveReader::new(
        fs::File::open(archive).unwrap(),
        sevenz_rust2::Password::new(&PW),
    )
    .unwrap();
    for (name, data) in files {
        assert_eq!(reader.read_file(name).unwrap(), *data, "{name}");
    }
    assert!(
        sevenz_rust2::ArchiveReader::new(
            fs::File::open(archive).unwrap(),
            sevenz_rust2::Password::empty()
        )
        .is_err(),
        "opened without a password"
    );
    assert!(
        sevenz_rust2::ArchiveReader::new(
            fs::File::open(archive).unwrap(),
            sevenz_rust2::Password::new(&OTHER)
        )
        .is_err(),
        "opened with another password"
    );
}

#[test]
fn a_seven_z_pack_opens_with_its_password_only() {
    let t = tree();
    let files = files_of(&t.src);
    let before = manifest(&t.src);
    let out = pack(&t, &["--encrypt"], &pw(&PW));
    assert_ok(&out);
    assert!(text(&out.stdout).contains("AES-256"), "{out:?}");
    assert_eq!(manifest(&t.src), before, "the folder changed");
    assert_opens_with_password_only(&t.archive, &files);

    // Neither the plain nor the UTF-16LE name is readable in the archive:
    // the index is encrypted too.
    let bytes = fs::read(&t.archive).unwrap();
    for name in ["the-hidden-name-7f3a.txt", "empty.txt"] {
        let plain = name.as_bytes();
        let wide = wide(name);
        assert!(
            !bytes.windows(plain.len()).any(|w| w == plain)
                && !bytes.windows(wide.len()).any(|w| w == wide),
            "{name} is readable in the archive"
        );
    }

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
        eprintln!("7-Zip is not installed; only HatchZip and sevenz-rust2 read the archive");
    }

    // Extract refuses no password and a wrong one, and removes nothing.
    let packed = fs::read(&t.archive).unwrap();
    let out_dir = t.tmp.path().join("out");
    assert_status(&extract(&t.archive, &out_dir, &[]), 5, "no password");
    assert_status(&extract(&t.archive, &out_dir, &pw(&OTHER)), 5, "wrong");
    assert_eq!(fs::read(&t.archive).unwrap(), packed);
    assert_ok(&extract(&t.archive, &out_dir, &pw(&PW)));
    assert!(!t.archive.exists());
    assert_eq!(manifest(&out_dir), before);
}

#[test]
fn every_pack_password_way_encrypts_7z() {
    let t = tiny_tree();
    let files = files_of(&t.src);
    let pw_file = t.tmp.path().join("pw.txt");
    fs::write(&pw_file, format!("{PW}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pw_file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_ok(&pack(&t, &["--password-file", s(&pw_file)], &[]));
    assert_opens_with_password_only(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    let args = [
        "pack",
        s(&t.src),
        "--format",
        "7z",
        "--keep-source",
        "-o",
        s(&t.archive),
        "--password-stdin",
    ];
    assert_ok(&hatchzip_input(&args, &[], &format!("{PW}\n")));
    assert_opens_with_password_only(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    assert_ok(&pack(&t, &["--password", &*PW], &[]));
    assert_opens_with_password_only(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    // Typed twice at the prompt; two that differ write nothing.
    let ask = [("HATCHZIP_ASK_ANYWAY", "1")];
    let mut args = vec!["pack", s(&t.src), "-o", s(&t.archive), "--keep-source"];
    args.extend_from_slice(&["--format", "7z", "--encrypt"]);
    let out = hatchzip_input(&args, &ask, &format!("{PW}\n{OTHER}\n"));
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("differ"), "{out:?}");
    assert!(!t.archive.exists());
    assert_ok(&hatchzip_input(&args, &ask, &format!("{PW}\n{PW}\n")));
    assert_opens_with_password_only(&t.archive, &files);
    fs::remove_file(&t.archive).unwrap();

    // HATCHZIP_PASSWORD alone does not encrypt: it may be set for extract.
    assert_ok(&pack(&t, &[], &pw(&PW)));
    let mut reader = sevenz_rust2::ArchiveReader::new(
        fs::File::open(&t.archive).unwrap(),
        sevenz_rust2::Password::empty(),
    )
    .unwrap();
    assert_eq!(reader.read_file("secret.txt").unwrap(), files["secret.txt"]);
}

#[test]
fn seven_z_password_check_reads_the_password_file() {
    let t = tiny_tree();
    let missing = t.tmp.path().join("missing-password.txt");
    let out = pack(&t, &["--check", "--password-file", s(&missing)], &[]);
    assert!(!out.status.success(), "stdout:\n{}", text(&out.stdout));
    let said = text(&out.stderr);
    assert!(said.contains("cannot open"), "{said}");
    assert!(said.contains("missing-password.txt"), "{said}");
    assert!(!t.archive.exists());
}

#[test]
fn seven_z_password_check_writes_nothing_and_refuses_an_empty_password() {
    let t = tiny_tree();
    let before = manifest(t.tmp.path());
    let out = pack(&t, &["--check", "--encrypt"], &pw(&PW));
    assert_ok(&out);
    let said = text(&out.stdout);
    assert!(said.contains("AES-256"), "{said}");
    assert!(said.contains("Nothing was written"), "{said}");
    assert_eq!(manifest(t.tmp.path()), before);

    let out = pack(&t, &["--password", ""], &[]);
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("password is empty"), "{out:?}");
    assert!(!t.archive.exists());
}
