//! ZIP entry names that are not marked as UTF-8, as Windows Explorer, WinRAR
//! and older tools write them on Japanese, Chinese, Korean and Russian
//! systems: read in the encoding they were written in, not as CP437.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use encoding_rs::Encoding;
use tempfile::TempDir;

/// One entry of a ZIP written byte by byte, so the name goes in exactly as
/// given: raw bytes, the UTF-8 flag or not, and any extra field.
struct Entry {
    name: Vec<u8>,
    utf8: bool,
    extra: Vec<u8>,
    data: Vec<u8>,
}

impl Entry {
    /// A stored file whose name is `name` in `encoding`, without the flag.
    fn legacy(encoding: &'static Encoding, name: &str, data: &[u8]) -> Self {
        let (bytes, _, unmappable) = encoding.encode(name);
        assert!(!unmappable, "{name} in {}", encoding.name());
        Self {
            name: bytes.into_owned(),
            utf8: false,
            extra: Vec::new(),
            data: data.to_vec(),
        }
    }
}

fn zip_bytes(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for e in entries {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(&e.data);
        let flags: u16 = if e.utf8 { 1 << 11 } else { 0 };
        let dir = e.name.ends_with(b"/");
        let mut fixed = Vec::new();
        fixed.extend_from_slice(&20u16.to_le_bytes()); // version needed
        fixed.extend_from_slice(&flags.to_le_bytes());
        fixed.extend_from_slice(&0u16.to_le_bytes()); // stored
        fixed.extend_from_slice(&0u16.to_le_bytes()); // time
        fixed.extend_from_slice(&0x21u16.to_le_bytes()); // 1980-01-01
        fixed.extend_from_slice(&crc.to_le_bytes());
        fixed.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        fixed.extend_from_slice(&(e.extra.len() as u16).to_le_bytes());

        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&fixed);
        out.extend_from_slice(&e.name);
        out.extend_from_slice(&e.extra);
        out.extend_from_slice(&e.data);

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20u16.to_le_bytes()); // made by DOS
        central.extend_from_slice(&fixed);
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal
        central.extend_from_slice(&(if dir { 0x10u32 } else { 0x20 }).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(&e.name);
        central.extend_from_slice(&e.extra);
    }
    let cd_start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn write_zip(dir: &Path, name: &str, entries: &[Entry]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, zip_bytes(entries)).unwrap();
    path
}

/// An Info-ZIP Unicode Path extra field naming `name`, for an entry whose
/// raw name has CRC-32 `crc`.
fn unicode_path(crc: u32, name: &str) -> Vec<u8> {
    let mut field = Vec::new();
    field.extend_from_slice(&0x7075u16.to_le_bytes());
    field.extend_from_slice(&((5 + name.len()) as u16).to_le_bytes());
    field.push(1);
    field.extend_from_slice(&crc.to_le_bytes());
    field.extend_from_slice(name.as_bytes());
    field
}

/// Every file under `root`, relative and with `/`.
fn names_under(root: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy();
                out.insert(rel.replace('\\', "/"));
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

fn stdout(run: &std::process::Output) -> String {
    String::from_utf8_lossy(&run.stdout).into_owned()
}

/// Archives as Japanese, Chinese, Korean and Russian Windows write them.
fn languages() -> Vec<(&'static Encoding, &'static str, Vec<&'static str>)> {
    vec![
        (
            encoding_rs::SHIFT_JIS,
            "CP932 (Shift-JIS)",
            vec!["日本語ファイル.txt", "資料/説明書.txt", "表示.txt"],
        ),
        (
            encoding_rs::GBK,
            "GBK",
            vec!["中文文件.txt", "文档/说明.txt"],
        ),
        (
            encoding_rs::BIG5,
            "Big5",
            vec!["中文檔案.txt", "資料夾/說明.txt"],
        ),
        (
            encoding_rs::EUC_KR,
            "EUC-KR",
            vec!["한국어 문서.txt", "보고서/결과.txt"],
        ),
        (
            encoding_rs::IBM866,
            "CP866",
            vec!["Русский.txt", "Документы/отчёт.txt"],
        ),
    ]
}

#[test]
fn names_in_the_system_code_page_are_detected() {
    for (encoding, label, names) in languages() {
        let tmp = TempDir::new().unwrap();
        let entries: Vec<Entry> = names
            .iter()
            .enumerate()
            .map(|(i, n)| Entry::legacy(encoding, n, &noise(3000, i as u64)))
            .collect();
        let archive = write_zip(tmp.path(), "a.zip", &entries);

        let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
        assert_ok(&check);
        assert!(
            stdout(&check).contains(&format!("names                        {label}")),
            "{label}: {}",
            stdout(&check)
        );

        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        let want: BTreeSet<String> = names.iter().map(|n| n.to_string()).collect();
        assert_eq!(names_under(&out), want, "{label}");
        for (i, n) in names.iter().enumerate() {
            assert_eq!(fs::read(out.join(n)).unwrap(), noise(3000, i as u64), "{n}");
        }
        assert_consumed(&archive);
    }
}

/// The names Windows Explorer wrote in a ZIP on Turkish Windows 11, byte for
/// byte. `encoding_rs` has no CP857 to write them with.
#[test]
fn turkish_names_from_explorer_are_detected() {
    let tmp = TempDir::new().unwrap();
    let raw: [(&[u8], &str); 3] = [
        (b"\x98\x9f foto\xa7raf\x8d.txt", "İş fotoğrafı.txt"),
        (
            b"\x87al\x8d\x9fma ka\xa7\x8dd\x8d.txt",
            "çalışma kağıdı.txt",
        ),
        (b"g\x81nl\x81k \x94dev.txt", "günlük ödev.txt"),
    ];
    let entries = raw.map(|(name, text)| Entry {
        name: name.to_vec(),
        utf8: false,
        extra: Vec::new(),
        data: text.as_bytes().to_vec(),
    });
    let archive = write_zip(tmp.path(), "a.zip", &entries);

    let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert_ok(&check);
    assert!(stdout(&check).contains("CP857"), "{}", stdout(&check));

    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    let want: BTreeSet<String> = raw.iter().map(|(_, text)| text.to_string()).collect();
    assert_eq!(names_under(&out), want);
    for (_, text) in raw {
        assert_eq!(fs::read(out.join(text)).unwrap(), text.as_bytes());
    }
    assert_consumed(&archive);
}

/// A name needs only one of the two groups of Turkish letters to be read as
/// CP857: `ş` or `ğ` with ASCII vowels, or `ı` or `İ` without them.
#[test]
fn turkish_names_with_one_letter_group_are_detected() {
    let tmp = TempDir::new().unwrap();
    let raw: [(&[u8], &str); 5] = [
        (b"\x9eehir.txt", "Şehir.txt"),
        (b"da\xa7.txt", "dağ.txt"),
        (b"s\x8dcak.txt", "sıcak.txt"),
        (b"\x98stanbul.txt", "İstanbul.txt"),
        (b"kad\x8dn.txt", "kadın.txt"),
    ];
    for (i, (name, text)) in raw.iter().enumerate() {
        let archive = write_zip(
            tmp.path(),
            &format!("one-{i}.zip"),
            &[Entry {
                name: name.to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: text.as_bytes().to_vec(),
            }],
        );
        let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
        assert_ok(&check);
        assert!(
            stdout(&check).contains("CP857"),
            "{text}: {}",
            stdout(&check)
        );

        let out = tmp.path().join(format!("out-{i}"));
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(names_under(&out), BTreeSet::from([text.to_string()]));
        assert_eq!(fs::read(out.join(text)).unwrap(), text.as_bytes());
        assert_consumed(&archive);
    }
}

/// One short name says too little: it stays CP437, as before, and nothing
/// about the encoding is printed. `--name-encoding` reads it as asked.
#[test]
fn an_ambiguous_name_stays_cp437_unless_told() {
    let tmp = TempDir::new().unwrap();
    // `あ` in CP932, which is `éá` in CP437 and `Ва` in CP866.
    let entry = || Entry {
        name: b"\x82\xa0.txt".to_vec(),
        utf8: false,
        extra: Vec::new(),
        data: b"short".to_vec(),
    };

    let archive = write_zip(tmp.path(), "a.zip", &[entry()]);
    let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert_ok(&check);
    assert!(!stdout(&check).contains("names "), "{}", stdout(&check));
    let out = tmp.path().join("default");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(names_under(&out), BTreeSet::from(["éá.txt".to_string()]));

    for (given, want) in [
        ("cp932", "あ.txt"),
        ("Shift_JIS", "あ.txt"),
        ("cp866", "Ва.txt"),
    ] {
        let archive = write_zip(tmp.path(), "a.zip", &[entry()]);
        let out = tmp.path().join(given);
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        let run = hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--name-encoding",
                given,
            ],
            &[],
        );
        assert_ok(&run);
        assert_eq!(
            names_under(&out),
            BTreeSet::from([want.to_string()]),
            "{given}"
        );
    }

    let run = hatchzip(
        &[
            "list",
            archive.to_str().unwrap(),
            "--name-encoding",
            "latin1",
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&run.stderr).contains("cp932"));

    // --salvage reads names on its own, without the option, so the two are
    // refused together rather than the option being ignored.
    let archive = write_zip(tmp.path(), "a.zip", &[entry()]);
    let run = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "--salvage",
            "--name-encoding",
            "cp932",
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(2));
    assert!(archive.exists());
}

/// The override beats detection, whatever detection would say.
#[test]
fn the_option_overrides_detection() {
    let tmp = TempDir::new().unwrap();
    let names = ["中文文件.txt", "文档/说明.txt"];
    let entries: Vec<Entry> = names
        .iter()
        .map(|n| Entry::legacy(encoding_rs::GBK, n, b"x"))
        .collect();
    let archive = write_zip(tmp.path(), "a.zip", &entries);
    let a = archive.to_str().unwrap();
    let run = hatchzip(&["list", a, "--name-encoding", "cp437"], &[]);
    assert_ok(&run);
    assert!(!stdout(&run).contains("中文文件"), "{}", stdout(&run));
    assert!(!stdout(&run).contains("names read as"), "{}", stdout(&run));
    let run = hatchzip(&["list", a], &[]);
    assert_ok(&run);
    assert!(stdout(&run).contains("中文文件.txt"), "{}", stdout(&run));
    assert!(
        stdout(&run).contains("names read as GBK"),
        "{}",
        stdout(&run)
    );
}

/// `表` in CP932 ends in the byte of `\`, so read in an encoding where that
/// byte is a character of its own, its name ends like a folder's. The entry
/// holds data, so it is a file: as a folder its bytes would be dropped and
/// the archive cut behind it.
#[test]
fn a_name_ending_in_a_backslash_byte_keeps_its_data() {
    for encoding in ["cp437", "cp1251"] {
        let tmp = TempDir::new().unwrap();
        let names = ["日本語ファイル.txt", "表"];
        let entries: Vec<Entry> = names
            .iter()
            .enumerate()
            .map(|(i, n)| Entry::legacy(encoding_rs::SHIFT_JIS, n, &noise(3000, i as u64)))
            .collect();
        let archive = write_zip(tmp.path(), "a.zip", &entries);
        let out = tmp.path().join("out");
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        assert_ok(&hatchzip(
            &[
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--name-encoding",
                encoding,
            ],
            &[],
        ));
        let mut written: Vec<Vec<u8>> = names_under(&out)
            .iter()
            .map(|n| fs::read(out.join(n)).unwrap())
            .collect();
        written.sort();
        let mut want = vec![noise(3000, 0), noise(3000, 1)];
        want.sort();
        assert_eq!(written, want, "{encoding}: {:?}", names_under(&out));
        assert_consumed(&archive);
    }
}

/// Read as detected, `表` is a file even when it is empty: its trailing
/// 0x5C is the second byte of the character, not a folder's mark.
#[test]
fn a_cp932_name_with_a_backslash_trail_byte_is_a_file() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        Entry::legacy(encoding_rs::SHIFT_JIS, "日本語ファイル.txt", b"j"),
        Entry::legacy(encoding_rs::SHIFT_JIS, "資料/表", b""),
        Entry::legacy(encoding_rs::SHIFT_JIS, "表", b"hyou"),
    ];
    let archive = write_zip(tmp.path(), "a.zip", &entries);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from([
            "日本語ファイル.txt".to_string(),
            "資料/表".to_string(),
            "表".to_string()
        ])
    );
    assert!(out.join("資料/表").is_file());
    assert_eq!(fs::read(out.join("表")).unwrap(), b"hyou");
    assert_consumed(&archive);
}

/// The ZIP `zip_bytes` writes, with the DOS folder attribute set on entry
/// `index`, which the writer only sets for a name ending in `/`.
fn with_folder_attribute(mut bytes: Vec<u8>, index: usize) -> Vec<u8> {
    let central = bytes
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"PK\x01\x02")
        .nth(index)
        .unwrap()
        .0;
    // External attributes, 38 bytes into a central header.
    bytes[central + 38..central + 42].copy_from_slice(&0x10u32.to_le_bytes());
    bytes
}

/// Runs `extract` on `archive` with `--name-encoding encoding` into `out`.
fn extract_as(archive: &Path, out: &Path, encoding: &str) -> std::process::Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--name-encoding",
            encoding,
        ],
        &[],
    )
}

/// `表` in CP932 ends in 0x5C. An entry so named, marked as a folder and
/// holding data, is neither: as a folder its bytes would be dropped and the
/// archive cut behind them. It is refused, and the archive is untouched.
#[test]
fn a_marked_folder_whose_name_ends_in_a_trail_byte_is_refused() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        Entry::legacy(encoding_rs::SHIFT_JIS, "日本語ファイル.txt", b"j"),
        Entry::legacy(encoding_rs::SHIFT_JIS, "表", b"hyou"),
    ];
    let bytes = with_folder_attribute(zip_bytes(&entries), 1);
    let archive = tmp.path().join("a.zip");
    fs::write(&archive, &bytes).unwrap();
    let run = extract_as(&archive, &tmp.path().join("out"), "cp932");
    assert!(!run.status.success());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("is marked as a folder but holds 4 bytes"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        fs::read(&archive).unwrap(),
        bytes,
        "the archive is untouched"
    );
}

/// Without the folder attribute, `Müll\` holding data is a file, which
/// `Müll\a.txt` can't be inside: the archive is refused, and untouched.
#[test]
fn an_unmarked_backslash_name_with_data_beside_its_contents_is_refused() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        Entry {
            name: b"M\x81ll\\".to_vec(),
            utf8: false,
            extra: Vec::new(),
            data: b"stray bytes".to_vec(),
        },
        Entry {
            name: b"M\x81ll\\a.txt".to_vec(),
            utf8: false,
            extra: Vec::new(),
            data: b"inside".to_vec(),
        },
    ];
    let bytes = zip_bytes(&entries);
    let archive = tmp.path().join("a.zip");
    fs::write(&archive, &bytes).unwrap();
    let out = tmp.path().join("out");
    let run = extract_as(&archive, &out, "cp437");
    assert!(!run.status.success());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("requires a folder"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        fs::read(&archive).unwrap(),
        bytes,
        "the archive is untouched"
    );
    assert!(!out.exists(), "refused before the output folder was made");
}

/// A Windows tool writes `Müll\` in CP437 with the DOS folder attribute,
/// and some record a size for it too. The attribute makes it a folder, so
/// `Müll\a.txt` has somewhere to go, as on main.
#[test]
fn a_backslash_folder_with_the_folder_attribute_stays_a_folder() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        Entry {
            name: b"M\x81ll\\".to_vec(),
            utf8: false,
            extra: Vec::new(),
            data: b"stray bytes".to_vec(),
        },
        Entry {
            name: b"M\x81ll\\a.txt".to_vec(),
            utf8: false,
            extra: Vec::new(),
            data: b"inside".to_vec(),
        },
    ];
    let bytes = with_folder_attribute(zip_bytes(&entries), 0);
    let archive = tmp.path().join("a.zip");
    fs::write(&archive, bytes).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract_as(&archive, &out, "cp437"));
    assert!(out.join("Müll").is_dir());
    assert_eq!(fs::read(out.join("Müll/a.txt")).unwrap(), b"inside");
    assert_eq!(
        names_under(&out),
        BTreeSet::from(["Müll/a.txt".to_string()])
    );
    assert_consumed(&archive);
}

/// Some writers record a size for a folder entry. A name ending in `/` is
/// a folder whatever its size, in UTF-8 and in a code page alike, so the
/// files inside it still have it.
#[test]
fn a_folder_entry_with_a_size_stays_a_folder() {
    for (folder, file) in [
        (b"dir/".to_vec(), b"dir/x.txt".to_vec()),
        (
            encoding_rs::SHIFT_JIS.encode("資料/").0.into_owned(),
            encoding_rs::SHIFT_JIS
                .encode("資料/説明書.txt")
                .0
                .into_owned(),
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let entries = [
            Entry {
                name: folder.clone(),
                utf8: false,
                extra: Vec::new(),
                data: b"stray bytes".to_vec(),
            },
            Entry {
                name: file,
                utf8: false,
                extra: Vec::new(),
                data: b"inside".to_vec(),
            },
        ];
        let archive = write_zip(tmp.path(), "a.zip", &entries);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        let names = names_under(&out);
        assert_eq!(names.len(), 1, "{names:?}");
        let inside = names.iter().next().unwrap();
        assert!(out.join(inside).parent().unwrap().is_dir(), "{names:?}");
        assert_eq!(fs::read(out.join(inside)).unwrap(), b"inside");
        assert_consumed(&archive);
    }
}

/// A Unicode Path field whose checksum matches the raw name is the name,
/// and the raw name plays no part in detection. One whose checksum does
/// not match is ignored.
#[test]
fn a_matching_unicode_path_field_wins() {
    let tmp = TempDir::new().unwrap();
    let raw = encoding_rs::GBK.encode("中文.txt").0.into_owned();
    let crc = crc32fast::hash(&raw);
    let entry = |crc| Entry {
        name: raw.clone(),
        utf8: false,
        extra: unicode_path(crc, "日本語.txt"),
        data: b"field".to_vec(),
    };

    let archive = write_zip(tmp.path(), "a.zip", &[entry(crc)]);
    let out = tmp.path().join("matching");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(["日本語.txt".to_string()])
    );

    let archive = write_zip(tmp.path(), "a.zip", &[entry(crc ^ 1)]);
    let out = tmp.path().join("stale");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(names_under(&out), BTreeSet::from(["中文.txt".to_string()]));
}

/// Names flagged as UTF-8 are UTF-8 whatever the others are, and do not
/// sway detection.
#[test]
fn flagged_names_stay_utf8_beside_legacy_ones() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        Entry {
            name: "Ünïcode.txt".as_bytes().to_vec(),
            utf8: true,
            extra: Vec::new(),
            data: b"u".to_vec(),
        },
        Entry::legacy(encoding_rs::SHIFT_JIS, "日本語ファイル.txt", b"j"),
    ];
    let archive = write_zip(tmp.path(), "a.zip", &entries);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(["Ünïcode.txt".to_string(), "日本語ファイル.txt".to_string()])
    );
}

fn japanese(dir: &Path) -> PathBuf {
    let entries: Vec<Entry> = [
        "日本語ファイル.txt",
        "資料/説明書.txt",
        "表示.txt",
        "写真.txt",
    ]
    .iter()
    .enumerate()
    .map(|(i, n)| Entry::legacy(encoding_rs::SHIFT_JIS, n, &noise(20_000, i as u64)))
    .collect();
    write_zip(dir, "game.zip", &entries)
}

fn journal_of(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

fn crash(point: &'static str) -> [(&'static str, &'static str); 3] {
    [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", point),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ]
}

/// A run records the encoding it detected, in a journal older builds
/// refuse, and its resume goes on with it even when asked for another.
#[test]
fn a_resume_reads_names_as_the_run_began() {
    let tmp = TempDir::new().unwrap();
    let archive = japanese(tmp.path());
    let out = tmp.path().join("out");
    assert!(
        !extract(&archive, &out, &crash("after-journal"))
            .status
            .success()
    );
    let journal = journal_of(&archive);
    assert_eq!(journal["names"], "cp932");
    assert_eq!(journal["version"], 14);

    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let other = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--name-encoding",
            "gbk",
        ],
        &[],
    );
    assert!(!other.status.success());
    assert!(
        String::from_utf8_lossy(&other.stderr).contains("--name-encoding cp932"),
        "{}",
        String::from_utf8_lossy(&other.stderr)
    );

    let check = hatchzip(&["check", a, "-o", o], &[]);
    assert!(
        stdout(&check).contains("CP932 (Shift-JIS)"),
        "{}",
        stdout(&check)
    );
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(
            [
                "日本語ファイル.txt",
                "資料/説明書.txt",
                "表示.txt",
                "写真.txt"
            ]
            .map(String::from)
        )
    );
    assert_consumed(&archive);
}

/// A run that began reading names as CP437, as every build before
/// detection did, writes the same journal they wrote: version 3 and no
/// record of names. Its resume keeps CP437, though detection would now
/// choose CP932, so the entries left come out beside the ones already
/// extracted, under the same kind of name.
#[test]
fn a_resume_of_a_cp437_run_keeps_cp437() {
    let tmp = TempDir::new().unwrap();

    // What a whole extraction as CP437 makes of it.
    let dir = tmp.path().join("whole");
    fs::create_dir(&dir).unwrap();
    let whole = japanese(&dir);
    let whole_out = tmp.path().join("whole-out");
    let (a, o) = (whole.to_str().unwrap(), whole_out.to_str().unwrap());
    assert_ok(&hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--name-encoding",
            "cp437",
        ],
        &[],
    ));
    let cp437 = names_under(&whole_out);
    assert!(!cp437.contains("表示.txt"));

    let archive = japanese(tmp.path());
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    // Files of the batch that never committed are on disk under their
    // CP437 names, for the resume to find and delete.
    let crashed = hatchzip(
        &[
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--name-encoding",
            "cp437",
        ],
        &crash("after-extract"),
    );
    assert!(!crashed.status.success());
    let journal = journal_of(&archive);
    assert!(journal.get("names").is_none(), "{journal}");
    assert_eq!(journal["version"], 3);

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(names_under(&out), cp437);
    assert_consumed(&archive);
}

/// Auto-detected GBK keeps valid-UTF-8 unflagged names as UTF-8 on both the
/// first run and resume (never splitting output across two folders), while an
/// explicit `--name-encoding` decodes them consistently across crash/resume.
#[test]
fn resume_preserves_detected_vs_explicit_name_encoding() {
    let tmp = TempDir::new().unwrap();
    let gbk_mixed = |dir: &Path| {
        let entries = [
            Entry::legacy(encoding_rs::GBK, "中文文件.txt", b"one"),
            Entry::legacy(encoding_rs::GBK, "文档/说明.txt", b"two"),
            // GBK for "目录/a.txt" and "目录/b.txt"; bytes C4 BF C2 BC are valid UTF-8 ("Ŀ¼").
            Entry {
                name: b"\xC4\xBF\xC2\xBC/a.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"three".to_vec(),
            },
            Entry {
                name: b"\xC4\xBF\xC2\xBC/b.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"four".to_vec(),
            },
        ];
        write_zip(dir, "mixed.zip", &entries)
    };

    // 1. Auto-detected GBK: both runs keep \xC4\xBF\xC2\xBC as "Ŀ¼".
    let auto_dir = tmp.path().join("auto");
    fs::create_dir(&auto_dir).unwrap();
    let archive = gbk_mixed(&auto_dir);
    let out = tmp.path().join("auto-out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    let journal = journal_of(&archive);
    assert_eq!(journal["names"], "gbk");
    assert!(journal.get("names_explicit").is_none(), "{journal}");

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(["中文文件.txt", "文档/说明.txt", "Ŀ¼/a.txt", "Ŀ¼/b.txt"].map(String::from))
    );
    assert_consumed(&archive);

    // 2. Explicit --name-encoding gbk: both runs decode \xC4\xBF\xC2\xBC as "目录".
    let exp_dir = tmp.path().join("explicit-gbk");
    fs::create_dir(&exp_dir).unwrap();
    let archive = gbk_mixed(&exp_dir);
    let out = tmp.path().join("explicit-gbk-out");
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
            "--name-encoding",
            "gbk",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    let journal = journal_of(&archive);
    assert_eq!(journal["version"], 19);
    assert_eq!(journal["names"], "gbk");
    assert_eq!(journal["names_explicit"], true);

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(
            ["中文文件.txt", "文档/说明.txt", "目录/a.txt", "目录/b.txt"].map(String::from)
        )
    );
    assert_consumed(&archive);

    // 3. Explicit --name-encoding cp437: decodes valid-UTF-8 bytes as CP437 across resume.
    let cp_dir = tmp.path().join("explicit-cp437");
    fs::create_dir(&cp_dir).unwrap();
    let archive = write_zip(
        &cp_dir,
        "cp.zip",
        &[
            Entry {
                name: b"\xC4\xBF/a.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"one".to_vec(),
            },
            Entry {
                name: b"\xC4\xBF/b.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"two".to_vec(),
            },
        ],
    );
    let out = tmp.path().join("explicit-cp437-out");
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
            "--name-encoding",
            "cp437",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    let journal = journal_of(&archive);
    assert_eq!(journal["version"], 19);
    assert_eq!(journal["names"], "cp437");
    assert_eq!(journal["names_explicit"], true);

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(["─┐/a.txt", "─┐/b.txt"].map(String::from))
    );
    assert_consumed(&archive);
}

#[test]
fn restore_verifies_explicit_and_detected_name_encodings() {
    let tmp = TempDir::new().unwrap();

    // 1. Explicit --name-encoding cp1251.
    let cp_dir = tmp.path().join("cp1251");
    fs::create_dir(&cp_dir).unwrap();
    let archive = write_zip(
        &cp_dir,
        "cp1251.zip",
        &[
            Entry::legacy(encoding_rs::WINDOWS_1251, "отчёт.txt", b"one"),
            Entry::legacy(encoding_rs::WINDOWS_1251, "данные.txt", b"two"),
        ],
    );
    let out = tmp.path().join("cp1251-out");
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
            "--name-encoding",
            "cp1251",
        ],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    assert_ok(&hatchzip(&["restore", a], &[]));
    assert_eq!(
        names_under(&out),
        BTreeSet::from(["данные.txt".to_string()])
    );
    let listed = hatchzip(&["list", a, "--name-encoding", "cp1251"], &[]);
    assert_ok(&listed);
    assert!(stdout(&listed).contains("отчёт.txt"), "{}", stdout(&listed));

    // 2. Auto-detected CP857 whose remaining entry alone no longer triggers detection.
    let tr_dir = tmp.path().join("cp857");
    fs::create_dir(&tr_dir).unwrap();
    let archive = write_zip(
        &tr_dir,
        "cp857.zip",
        &[
            Entry {
                name: b"da\xa7.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"one".to_vec(),
            },
            Entry {
                name: b"\x9fark\x8d.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"two".to_vec(),
            },
        ],
    );
    let out = tmp.path().join("cp857-out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let crashed = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--yes"],
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success());
    assert_ok(&hatchzip(&["restore", a], &[]));
    assert_eq!(names_under(&out), BTreeSet::from(["şarkı.txt".to_string()]));
}

#[test]
fn convert_resume_keeps_auto_detected_names_without_promoting_to_explicit() {
    let tmp = TempDir::new().unwrap();
    let archive = write_zip(
        tmp.path(),
        "mixed.zip",
        &[
            Entry {
                name: b"\x9fark\x8d.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"one".to_vec(),
            },
            Entry {
                name: "café.txt".as_bytes().to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"two".to_vec(),
            },
        ],
    );
    let out = tmp.path().join("converted.zip");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let crashed = hatchzip(
        &["convert", a, "-o", o, "--keep-free", "0", "--yes"],
        &[("HATCHZIP_CRASH_AT", "convert-after-journal")],
    );
    assert!(!crashed.status.success());
    assert_ok(&hatchzip(
        &["convert", a, "-o", o, "--keep-free", "0", "--yes"],
        &[],
    ));
    let listed = hatchzip(&["list", o], &[]);
    assert_ok(&listed);
    let text = stdout(&listed);
    assert!(text.contains("şarkı.txt"), "{text}");
    assert!(text.contains("café.txt"), "{text}");
}

#[test]
fn convert_resume_of_detected_names_accepts_the_same_name_encoding() {
    let tmp = TempDir::new().unwrap();
    let archive = write_zip(
        tmp.path(),
        "mixed.zip",
        &[
            Entry {
                name: b"\x9fark\x8d.txt".to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"one".to_vec(),
            },
            Entry {
                name: "café.txt".as_bytes().to_vec(),
                utf8: false,
                extra: Vec::new(),
                data: b"two".to_vec(),
            },
        ],
    );
    let out = tmp.path().join("converted.zip");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let crashed = hatchzip(
        &["convert", a, "-o", o, "--keep-free", "0", "--yes"],
        &[("HATCHZIP_CRASH_AT", "convert-after-journal")],
    );
    assert!(!crashed.status.success());
    // Another encoding than the detected one is refused, naming it.
    let other = hatchzip(
        &[
            "convert",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--name-encoding",
            "cp437",
        ],
        &[],
    );
    assert!(!other.status.success());
    let said = String::from_utf8_lossy(&other.stderr);
    assert!(said.contains("reading the archive's names as"), "{said}");
    // The detected one goes on, reading the UTF-8 name as UTF-8 still.
    assert_ok(&hatchzip(
        &[
            "convert",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--name-encoding",
            "cp857",
        ],
        &[],
    ));
    let listed = hatchzip(&["list", o], &[]);
    assert_ok(&listed);
    let text = stdout(&listed);
    assert!(text.contains("şarkı.txt"), "{text}");
    assert!(text.contains("café.txt"), "{text}");
}
