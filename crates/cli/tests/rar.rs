//! RAR archives, extracted in place file by file and compared byte for byte
//! with what they were made from.
//!
//! Two kinds of archives: sets made by the real RAR (`tests/fixtures/rar/`),
//! and archives of stored files written here, for layouts a fixture can't
//! cover cheaply (big files, hostile names, many volumes). The fixtures hold
//! `sample()`, `small()`, `solid()` or `repeats()`; they are rebuilt from the
//! trees the ignored test `write_sample_trees` writes
//! (`HATCHZIP_RAR_SAMPLE_DIR=<empty folder>
//! cargo test -p hatchzip --features rar --test rar -- --ignored`), with RAR
//! 6.24 for Linux, from inside `<folder>/sample` or `<folder>/small`:
//!
//!   sample: rar a -r -idq -ma5 -m3 -v16k     <fixtures>/rar5/set.rar game
//!   sample: rar a -r -idq -ma4 -m3 -v16k -vn <fixtures>/rar4/set.rar game
//!   small:  rar a -r -idq -ma5 -m3 -v4k -psecret <fixtures>/rar5-pw/set.rar game
//!   small:  rar a -r -idq -ma4 -m3 -psecret  <fixtures>/rar4-pw/set.rar game
//!   small:  rar a -r -idq -ma5 -m3 -v4k -s   <fixtures>/rar5-solid/set.rar game
//!   small:  rar a -r -idq -ma4 -m3 -s        <fixtures>/rar4-solid/set.rar game
//!   small:  rar a -r -idq -ma5 -m3 -qo+ -rr5% -zREADME <fixtures>/rar5-extras/set.rar game
//!   small:  rar a -r -idq -ma5 -m3 -hpsecret <fixtures>/rar5-hp/set.rar game
//!   small:  rar a -r -idq -ma5 -m3 -v4k -hpsecret <fixtures>/rar5-hp-set/set.rar game
//!   small:  rar a -r -idq -ma4 -m3 -v4k -hpsecret <fixtures>/rar4-hp-set/set.rar game
//!
//! The `rar5-solid-*` sets hold `solid()`, made with RAR 7.00 for Linux from
//! inside `<folder>/solid`, with a 256 KiB dictionary that the tree fills
//! almost three times. `crates/core/src/archive/rar/snapshot.rs` restores
//! UnRAR's decoder at every file of them:
//!
//!   rar a -r -idq -s -m3 -md256k                <fixtures>/rar5-solid-one/set.rar game
//!   rar a -r -idq -s -m3 -md256k -v6k           <fixtures>/rar5-solid-set/set.rar game
//!   rar a -r -idq -s -m3 -md256k -v6k -psecret  <fixtures>/rar5-solid-pw/set.rar game
//!   rar a -r -idq -s -m3 -md256k -v6k -hpsecret <fixtures>/rar5-solid-hp/set.rar game
//!
//! RAR numbers those volumes `part001`; they are renamed to `part1`, which
//! it does not store.
//!
//! `rar5-solid-repeats` holds `repeats()`, made the same way from inside
//! `<folder>/repeats`:
//!
//!   rar a -r -idq -s -m3 -md256k <fixtures>/rar5-solid-repeats/set.rar game
//!
//! `rar5-hp-extras` is the small tree archived with RAR 7.23 for Android:
//! RAR 5, normal compression, password `hi123` with encrypted file names
//! and a 5% recovery record. RAR added the quick open record by itself,
//! so the encrypted main header's locator holds both offsets.
//!
//! `README` in the small tree is the archive comment, not part of it. The
//! `-hp-long` fixtures hold one file, `hello.txt` ("hello\n"), made with
//! `rar a -idq -ma4 -m3 "-hp$LONG_PW"` and the same with `-ma5`.
//!
//! The link fixtures were made with RAR 6.24 for macOS from trees made with
//! `ln`: `links` is `link_files()` plus the links in `LINKS`, archived with
//! `rar a -r -idq -ma5 -m3 -ol` into `rar5-links` and with `-ma4` into
//! `rar4-links`. `through` is `a`, a link to `/tmp`, added with
//! `rar a -idq -ol`, then `a/b`, a link to `x` inside a real folder `a`,
//! appended the same way, into `rar5-through` (`-ma5`) and `rar4-through`
//! (`-ma4`). `rar5-hardlink` is `game/hard.txt` ("hello\n") and its hard
//! link `game/a.txt`, made with `rar a -r -idq -ma5 -m3 -oh`.
//!
//! RAR 7.30 for macOS made `rar5-refs-p` and `rar5-refs-hp` from `a`
//! ("hello from HatchZip\n" repeated 1,000 times), its hard link `b`,
//! `c` (noise(4600, 3)) and its independent copy `d`:
//!
//!   rar a -idq -m3 -oi1:1 -oh -v4k -psecret  set.rar a b c d
//!   rar a -idq -m3 -oi1:1 -oh -v4k -hpsecret set.rar a b c d

#![cfg(feature = "rar")]

mod common;
#[path = "rar/solid.rs"]
mod solid_in_place;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

fn sample() -> Files {
    let mut files = small();
    // Big enough to span volumes of 16 KB, in an order that gives most
    // volumes files of their own.
    for (i, (name, len)) in [
        ("a.pak", 30_000),
        ("b.pak", 20_000),
        ("c.pak", 36_000),
        ("e.pak", 6_000),
    ]
    .into_iter()
    .enumerate()
    {
        files.insert(format!("game/{name}"), noise(len, i as u64 + 1));
    }
    files
}

fn small() -> Files {
    let mut files = Files::new();
    files.insert("game/d.pak".into(), noise(6_000, 9));
    files.insert(
        "game/config/settings.ini".into(),
        b"volume=7\n".repeat(2_000),
    );
    files.insert("game/empty.txt".into(), Vec::new());
    files.insert(
        "game/naïve résumé/日本語.txt".into(),
        "unicode names survive\n".into(),
    );
    for i in 0..10 {
        files.insert(
            format!("game/many/file{i:02}.txt"),
            format!("file number {i}\n").into(),
        );
    }
    files
}

/// The tree of the `rar5-solid-*` sets, 700 KB that pack to about 20 KB:
/// 216 KiB that hold a slice of noise every 9 KiB, over and over. Every
/// slice is found again only 216 KiB back, across the end of a 256 KiB
/// window, so a file decodes only with the window the files before it left.
fn solid() -> Files {
    let mut world = Vec::new();
    for i in 0..78u64 {
        world.extend(noise(512, 100 + i % 24));
        let line = format!("line {:02} fills the window up to the next slice\n", i % 24);
        world.extend(line.bytes().cycle().take(9 * 1024 - 512));
    }
    let mut files = Files::new();
    let mut at = 0;
    for i in 0.. {
        // Uneven, so that the files start all over the window.
        let end = (at + 31_000 + i * 2_777).min(world.len());
        let mut data = world[at..end].to_vec();
        // Something of its own, so later volumes hold files too.
        data.extend(noise(400, 200 + i as u64));
        files.insert(format!("game/world/{i:02}.dat"), data);
        at = end;
        if at == world.len() {
            break;
        }
    }
    // A stereo triangle wave, which RAR packs with its delta filter.
    let wave = |i: i32, period: i32| ((i % period - period / 2).abs() * 200 - 6_000) as i16;
    let sound = (0..6_000).flat_map(|i| [wave(i, 131), wave(i, 97)]);
    files.insert(
        "game/sound.wav".into(),
        sound.flat_map(i16::to_le_bytes).collect(),
    );
    files.insert("game/empty.txt".into(), Vec::new());
    files.insert("game/one.txt".into(), b"x".to_vec());
    files.insert("game/twin-a.dat".into(), noise(700, 9));
    files.insert("game/twin-b.dat".into(), noise(700, 9));
    files.insert("game/world/zz.txt".into(), b"the last of it\n".to_vec());
    files
}

/// The tree of `rar5-solid-repeats`: records cut into files between two of
/// them, so that RAR could start a file with the distance and the length of a
/// match in the file before. In `length` that would be the last match. In
/// `turns` four fields come back after 5, 7, 8 and 9 records, so four
/// distances take turns. RAR 7.00 gives them again in every file instead.
fn repeats() -> Files {
    let mut files = Files::new();
    for (name, periods) in [("length", &[1][..]), ("turns", &[5, 7, 8, 9])] {
        for file in 0..5 {
            let mut data = Vec::new();
            for record in file * 40..(file + 1) * 40 {
                for (field, period) in (1..).zip(periods) {
                    data.extend(noise(24, field * 100 + record % period));
                    // Different every time, so the match ends here.
                    data.extend(noise(3, field * 1_000 + record));
                }
            }
            // One folder: RAR sorts by name before folder.
            files.insert(format!("game/{name}{file}.dat"), data);
        }
    }
    files
}

#[test]
#[ignore = "regenerates the fixtures' source trees"]
fn write_sample_trees() {
    let dir = PathBuf::from(std::env::var("HATCHZIP_RAR_SAMPLE_DIR").unwrap());
    for (tree, files) in [
        ("sample", sample()),
        ("small", small()),
        ("solid", solid()),
        ("repeats", repeats()),
    ] {
        for (name, data) in files {
            let path = dir.join(tree).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        fs::create_dir_all(dir.join(tree).join(EMPTY_DIR)).unwrap();
    }
    fs::write(dir.join("small/README"), "an archive comment\n").unwrap();
}

/// Copies a fixture set into `to` and returns its first volume.
fn copy_set(set: &str, to: &Path) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rar")
        .join(set);
    let mut first = None;
    for e in fs::read_dir(&from).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        fs::copy(e.path(), to.join(&name)).unwrap();
        if name == "set.rar" || name == "set.part1.rar" {
            first = Some(to.join(&name));
        }
    }
    first.unwrap_or_else(|| panic!("{set} has no first volume"))
}

/// The volumes in `dir`, sorted, without HatchZip's side files.
fn volumes(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("set.") && !n.contains("hatchzip"))
        .collect();
    v.sort();
    v
}

/// Every volume in `dir` with its bytes.
fn snapshot_dir(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    volumes(dir)
        .into_iter()
        .map(|n| {
            let p = dir.join(n);
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

fn on_disk(dir: &Path) -> u64 {
    volumes(dir)
        .iter()
        .map(|n| fs::metadata(dir.join(n)).unwrap().len())
        .sum()
}

fn committed_len(archive: &Path) -> u64 {
    let [journal, _] = side_files(archive);
    let j: serde_json::Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
    j["committed_len"].as_u64().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn extract_with(archive: &Path, out: &Path, password: Option<&str>) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    if let Some(p) = password {
        args.extend(["--password", p]);
    }
    hatchzip(&args, &[])
}

fn extracts(build: impl Fn(&Path) -> PathBuf, files: &Files) {
    extracts_with(build, files, &[]);
}

fn extracts_with(build: impl Fn(&Path) -> PathBuf, files: &Files, env: &[(&str, &str)]) {
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path());
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, env));
    assert_tree(&out, files);
    assert_consumed(&archive);
    assert!(volumes(tmp.path()).is_empty(), "no volume should be left");
}

/// The run fails and nothing changed: every volume as it was, no side
/// files, no output.
fn refused_untouched(tmp: &Path, out: &Output) {
    let _ = out;
    assert!(!tmp.join("out").exists(), "the output folder was created");
    assert!(
        fs::read_dir(tmp).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("hatchzip")),
        "side files were left"
    );
}

// -- Archives written here --------------------------------------------------
//
// Stored files only, which is all a layout needs. UnRAR reads these like any
// other, and the checksums are the real ones.

#[derive(Clone, Copy, PartialEq)]
enum Naming {
    /// `set.rar`, `set.r00`, `set.r01`, ...
    Old,
    /// `set.part1.rar`, `set.part2.rar`, ...
    Part,
}

struct Entry {
    /// The name as stored in the header. In RAR 4, a UTF-8 name that is not
    /// ASCII gets its Unicode form as well, as RAR writes it; other bytes
    /// are a legacy name in the OEM code page, with no Unicode form.
    name: Vec<u8>,
    data: Vec<u8>,
    dir: bool,
    /// RAR 5 compression information: 0 is RAR 5's algorithm, stored.
    info: u64,
    /// A symbolic link: its redirection type and target. RAR 4 writes a
    /// Unix link with the target as its data, which `data` must hold; RAR 5
    /// a redirection record, with no data.
    link: Option<(u64, Vec<u8>)>,
    unix: Option<(u32, u32)>,
}

fn entry(name: &str, data: Vec<u8>) -> Entry {
    Entry {
        name: name.as_bytes().to_vec(),
        data,
        dir: false,
        info: 0,
        link: None,
        unix: None,
    }
}

fn entries_of(files: &Files) -> Vec<Entry> {
    let mut entries: Vec<Entry> = files.iter().map(|(n, d)| entry(n, d.clone())).collect();
    entries.push(Entry {
        name: EMPTY_DIR.as_bytes().to_vec(),
        data: Vec::new(),
        dir: true,
        info: 0,
        link: None,
        unix: None,
    });
    entries
}

fn crc16(bytes: &[u8]) -> u16 {
    (crc32fast::hash(bytes) & 0xFFFF) as u16
}

fn block4(kind: u8, flags: u16, body: &[u8]) -> Vec<u8> {
    let mut b = vec![0, 0, kind];
    b.extend(flags.to_le_bytes());
    b.extend(((body.len() + 7) as u16).to_le_bytes());
    b.extend(body);
    let crc = crc16(&b[2..]);
    b[..2].copy_from_slice(&crc.to_le_bytes());
    b
}

fn vint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A RAR 5 header: CRC-32, size, then `body` (type and flags first).
fn block5(body: &[u8]) -> Vec<u8> {
    let mut sized = Vec::new();
    vint(body.len() as u64, &mut sized);
    sized.extend(body);
    let mut b = crc32fast::hash(&sized).to_le_bytes().to_vec();
    b.extend(sized);
    b
}

/// The Unicode form of a RAR 4 name, which follows the plain form and a NUL,
/// encoded as RAR does: a high byte, then two-bit opcodes, four to a flags
/// byte from the top bits down, each followed by its operands. 0 is a
/// character below 256, 1 a character in the high byte's page, 2 any UTF-16
/// unit, 3 a run of `n + 2` characters copied from the plain form at the
/// same positions.
fn unicode_name4(plain: &[u8], name: &str) -> Vec<u8> {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let high = wide.iter().map(|&c| c >> 8).find(|&h| h != 0).unwrap_or(0) as u8;
    let mut ops: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut i = 0;
    while i < wide.len() {
        let run = wide[i..]
            .iter()
            .zip(plain.get(i..).unwrap_or_default())
            .take_while(|&(&c, &b)| b.is_ascii() && c == u16::from(b))
            .count()
            .min(0x7F + 2);
        if run >= 3 {
            ops.push((3, vec![(run - 2) as u8]));
            i += run;
            continue;
        }
        let c = wide[i];
        ops.push(match c >> 8 {
            0 => (0, vec![c as u8]),
            h if h == u16::from(high) => (1, vec![c as u8]),
            _ => (2, c.to_le_bytes().to_vec()),
        });
        i += 1;
    }
    let mut out = vec![high];
    for group in ops.chunks(4) {
        let flags = group
            .iter()
            .enumerate()
            .fold(0u8, |f, (k, (op, _))| f | op << (6 - 2 * k));
        out.push(flags);
        for (_, operands) in group {
            out.extend(operands);
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Version {
    Four,
    Five,
}

/// The header of one piece of a file, `chunk` of `total`, followed by it.
fn file_piece(v: Version, e: &Entry, chunk: &[u8], before: bool, after: bool) -> Vec<u8> {
    match v {
        Version::Four => {
            let mut flags = 0x8000u16 | u16::from(before) | u16::from(after) << 1;
            if e.dir {
                flags |= 0xE0;
            }
            let mut name: Vec<u8> = e
                .name
                .iter()
                .map(|&b| if b == b'/' { b'\\' } else { b })
                .collect();
            // Without its Unicode form, UnRAR reads a name in the OEM code
            // page on Windows and as UTF-8 elsewhere.
            if let Ok(text) = std::str::from_utf8(&name).map(str::to_string)
                && !text.is_ascii()
            {
                flags |= 0x200;
                let unicode = unicode_name4(&name, &text);
                name.push(0);
                name.extend(unicode);
            }
            let mut body = Vec::new();
            body.extend((chunk.len() as u32).to_le_bytes());
            body.extend((e.data.len() as u32).to_le_bytes());
            body.push(if e.link.is_some() { 3 } else { 2 }); // Unix, Windows
            body.extend(crc32fast::hash(&e.data).to_le_bytes());
            body.extend(0x5821_0000u32.to_le_bytes()); // 2024-01-01, DOS time
            body.push(29);
            body.push(0x30); // stored
            body.extend((name.len() as u16).to_le_bytes());
            let attr = match (e.dir, &e.link) {
                (_, Some(_)) => 0o120_777u32,
                (true, None) => 0x10,
                (false, None) => 0x20,
            };
            body.extend(attr.to_le_bytes());
            body.extend(&name);
            let mut out = block4(0x74, flags, &body);
            out.extend(chunk);
            out
        }
        Version::Five => {
            let mut extra = Vec::new();
            if let Some((kind, target)) = &e.link {
                let mut record = Vec::new();
                vint(5, &mut record); // redirection
                vint(*kind, &mut record);
                vint(0, &mut record);
                vint(target.len() as u64, &mut record);
                record.extend(target);
                vint(record.len() as u64, &mut extra);
                extra.extend(record);
            }
            let mut body = Vec::new();
            vint(2, &mut body); // file header
            vint(
                0x02 | u64::from(!extra.is_empty())
                    | u64::from(before) << 3
                    | u64::from(after) << 4,
                &mut body,
            );
            if !extra.is_empty() {
                vint(extra.len() as u64, &mut body);
            }
            vint(chunk.len() as u64, &mut body);
            vint(
                u64::from(e.dir) | 0x04 | (u64::from(e.unix.is_some()) << 1),
                &mut body,
            ); // CRC-32 present
            vint(e.data.len() as u64, &mut body);
            let (attr, host) = match (e.dir, &e.link) {
                (_, Some(_)) => (0o120_777, 1), // Unix
                (true, None) => (0x10, 0),      // Windows
                (false, None) => (0x20, 0),
            };
            let (attr, host) = e
                .unix
                .map_or((attr, host), |(mode, _)| (u64::from(mode | 0o100000), 1));
            vint(attr, &mut body);
            if let Some((_, mtime)) = e.unix {
                body.extend(mtime.to_le_bytes());
            }
            body.extend(crc32fast::hash(&e.data).to_le_bytes());
            vint(e.info, &mut body);
            vint(host, &mut body);
            vint(e.name.len() as u64, &mut body);
            body.extend(&e.name);
            body.extend(&extra);
            let mut out = block5(&body);
            out.extend(chunk);
            out
        }
    }
}

/// Writes `entries` as volumes of at most `cap` bytes (one volume if `cap`
/// is `None`), a file running from one into the next as RAR splits it.
fn write_rar(
    dir: &Path,
    v: Version,
    entries: &[Entry],
    cap: Option<usize>,
    naming: Naming,
) -> PathBuf {
    let cap = cap.unwrap_or(usize::MAX / 2);
    let overhead = match v {
        Version::Four => 7 + 13 + 7,
        Version::Five => 8 + 16 + 8,
    };
    let mut volumes: Vec<Vec<u8>> = vec![Vec::new()];
    let room = |vol: &Vec<u8>| cap - overhead - vol.len();
    for e in entries {
        let header = file_piece(v, e, &[], false, false).len() + 2;
        let mut at = 0;
        let mut first = true;
        loop {
            if room(volumes.last().unwrap()) < header + 1 {
                volumes.push(Vec::new());
            }
            let left = room(volumes.last().unwrap()) - header;
            let take = (e.data.len() - at).min(left);
            let last = at + take == e.data.len();
            let chunk = &e.data[at..at + take];
            volumes
                .last_mut()
                .unwrap()
                .extend(file_piece(v, e, chunk, !first, !last));
            at += take;
            first = false;
            if last {
                break;
            }
            volumes.push(Vec::new());
        }
    }

    let count = volumes.len();
    let multi = count > 1;
    let name_of = |i: usize| match naming {
        Naming::Old if i == 0 => "set.rar".to_string(),
        Naming::Old => format!("set.r{:02}", i - 1),
        Naming::Part => format!("set.part{}.rar", i + 1),
    };
    for (i, body) in volumes.iter().enumerate() {
        let more = i + 1 < count;
        let mut file = Vec::new();
        match v {
            Version::Four => {
                let mut main = u16::from(multi);
                if i == 0 {
                    main |= 0x0100;
                }
                if naming == Naming::Part {
                    main |= 0x0010;
                }
                file.extend(b"Rar!\x1A\x07\x00");
                file.extend(block4(0x73, main, &[0; 6]));
                file.extend(body);
                file.extend(block4(0x7B, 0x4000 | u16::from(more), &[]));
            }
            Version::Five => {
                file.extend(b"Rar!\x1A\x07\x01\x00");
                let mut main = Vec::new();
                vint(1, &mut main);
                vint(0, &mut main);
                if multi {
                    vint(0x01 | 0x02, &mut main);
                    vint(i as u64, &mut main);
                } else {
                    vint(0, &mut main);
                }
                file.extend(block5(&main));
                file.extend(body);
                let mut end = Vec::new();
                vint(5, &mut end);
                vint(0, &mut end);
                vint(u64::from(more), &mut end);
                file.extend(block5(&end));
            }
        }
        let name = if multi || naming == Naming::Part {
            name_of(i)
        } else {
            "set.rar".to_string()
        };
        fs::write(dir.join(name), file).unwrap();
    }
    dir.join(if multi || naming == Naming::Part {
        name_of(0)
    } else {
        "set.rar".to_string()
    })
}

/// One RAR 5 volume of stored files followed by a quick open record holding
/// a copy of every file header, as `rar -qo+` writes it. `copy` gets each
/// file's index and header and returns what the record keeps for it.
fn rar5_with_quick_open(
    dir: &Path,
    entries: &[Entry],
    copy: impl Fn(usize, Vec<u8>) -> Vec<u8>,
) -> PathBuf {
    // The main header points at the record with a locator in its extra
    // area. The offset takes three bytes whatever its value, so the record's
    // position doesn't change the main header's length.
    let main = |offset: usize| {
        let mut locator = Vec::new();
        vint(1, &mut locator); // locator
        vint(1, &mut locator); // quick open offset present
        locator.extend([
            0x80 | (offset & 0x7F) as u8,
            0x80 | (offset >> 7 & 0x7F) as u8,
            (offset >> 14) as u8,
        ]);
        let mut extra = Vec::new();
        vint(locator.len() as u64, &mut extra);
        extra.extend(locator);
        let mut body = Vec::new();
        vint(1, &mut body); // main header
        vint(0x01, &mut body); // with an extra area
        vint(extra.len() as u64, &mut body);
        vint(0, &mut body); // archive flags
        body.extend(extra);
        block5(&body)
    };
    let pieces: Vec<Vec<u8>> = entries
        .iter()
        .map(|e| file_piece(Version::Five, e, &e.data, false, false))
        .collect();
    let mut at = 8 + main(0).len();
    let mut starts = Vec::new();
    for p in &pieces {
        starts.push(at);
        at += p.len();
    }
    let record_at = at;

    let mut copies = Vec::new();
    for (i, (piece, e)) in pieces.iter().zip(entries).enumerate() {
        let header = copy(i, piece[..piece.len() - e.data.len()].to_vec());
        let mut body = Vec::new();
        vint(0, &mut body); // flags
        vint((record_at - starts[i]) as u64, &mut body);
        vint(header.len() as u64, &mut body);
        body.extend(header);
        copies.extend(block5(&body));
    }
    let mut service = Vec::new();
    vint(3, &mut service); // service header
    vint(0x02, &mut service); // with data
    vint(copies.len() as u64, &mut service);
    vint(0, &mut service); // no time, no CRC
    vint(copies.len() as u64, &mut service);
    vint(0, &mut service); // attributes
    vint(0, &mut service); // stored
    vint(0, &mut service); // Windows
    vint(2, &mut service);
    service.extend(b"QO");

    let mut file = b"Rar!\x1A\x07\x01\x00".to_vec();
    file.extend(main(record_at - 8));
    file.extend(pieces.concat());
    file.extend(block5(&service));
    file.extend(copies);
    file.extend(block5(&[5, 0, 0]));
    let path = dir.join("set.rar");
    fs::write(&path, file).unwrap();
    path
}

fn two_files() -> (Files, Vec<Entry>) {
    let mut files = Files::new();
    files.insert("a.bin".into(), noise(3000, 1));
    files.insert("b.bin".into(), noise(2000, 2));
    let entries = files.iter().map(|(n, d)| entry(n, d.clone())).collect();
    (files, entries)
}

/// Copies that match what they stand for change nothing.
#[test]
fn a_quick_open_record_written_here_extracts() {
    let tmp = TempDir::new().unwrap();
    let (files, entries) = two_files();
    let archive = rar5_with_quick_open(tmp.path(), &entries, |_, h| h);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    for (name, data) in &files {
        assert_eq!(&fs::read(out.join(name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}

/// Bzip2 is found by its signature, so a RAR behind a bzip2 tar name still
/// extracts as a RAR.
#[test]
fn a_rar_with_a_bzip2_tar_name_extracts_as_a_rar() {
    for name in ["game.tar.bz2", "game.tbz2"] {
        let tmp = TempDir::new().unwrap();
        let (files, entries) = two_files();
        let built = write_rar(tmp.path(), Version::Five, &entries, None, Naming::Old);
        let archive = tmp.path().join(name);
        fs::rename(&built, &archive).unwrap();
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        for (n, data) in &files {
            assert_eq!(&fs::read(out.join(n)).unwrap(), data, "{name}: {n}");
        }
        assert_consumed(&archive);
    }
}

/// UnRAR reads the copy, HatchZip the header itself. A copy of `a.bin`'s
/// header with a checksum of other data would have UnRAR fail on it once
/// `b.bin` is out and the archive cut down to `a.bin`.
#[test]
fn a_quick_open_copy_that_differs_is_refused_untouched() {
    let tmp = TempDir::new().unwrap();
    let (_, entries) = two_files();
    let archive = rar5_with_quick_open(tmp.path(), &entries, |i, h| {
        if i > 0 {
            return h;
        }
        let other = entry("a.bin", noise(3000, 7));
        let mut piece = file_piece(Version::Five, &other, &other.data, false, false);
        piece.truncate(h.len());
        assert_ne!(piece, h);
        piece
    });
    let before = snapshot_dir(tmp.path());
    let out = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("does not match the headers it copies"),
        "{}",
        stderr(&out)
    );
    assert_unchanged(&before);
    refused_untouched(tmp.path(), &out);
}

/// RAR 4 marks a size it doesn't know as 0xFFFFFFFF, which UnRAR reads as
/// unknown and HatchZip as 4 GB. Anything but the name read differently is
/// caught before the archive is touched, as a different name is.
#[test]
fn a_header_unrar_reads_differently_is_refused_untouched() {
    let tmp = TempDir::new().unwrap();
    let (_, entries) = two_files();
    let archive = write_rar(tmp.path(), Version::Four, &entries, None, Naming::Old);
    let mut bytes = fs::read(&archive).unwrap();
    // The first file header follows the signature and the main header.
    let at = 7 + 13;
    let size = usize::from(u16::from_le_bytes([bytes[at + 5], bytes[at + 6]]));
    bytes[at + 11..at + 15].copy_from_slice(&u32::MAX.to_le_bytes());
    let crc = crc16(&bytes[at + 2..at + size]);
    bytes[at..at + 2].copy_from_slice(&crc.to_le_bytes());
    fs::write(&archive, &bytes).unwrap();

    let before = snapshot_dir(tmp.path());
    let out = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("UnRAR reads the header of 'a.bin' differently"),
        "{}",
        stderr(&out)
    );
    assert_unchanged(&before);
    refused_untouched(tmp.path(), &out);
}

// -- Extraction --------------------------------------------------------------

#[test]
fn rar5_volumes_made_by_rar() {
    extracts(|d| copy_set("rar5", d), &sample());
}

#[test]
fn rar4_volumes_made_by_rar() {
    extracts(|d| copy_set("rar4", d), &sample());
}

// -- Damaged data (--skip-damaged) ---------------------------------------------

/// What `extract --skip-damaged` exits with once it went past damage.
const SKIPPED: i32 = 6;

/// The list such a run leaves in the output folder.
const LIST: &str = "hatchzip-damaged-entries.txt";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .replace('\\', "/")
}

fn skip_with(archive: &Path, out: &Path, more: &[&str], env: &[(&str, &str)]) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    args.push("--skip-damaged");
    args.extend(more);
    hatchzip(&args, env)
}

/// Flips one byte `after` bytes past the first time `name` appears in the
/// volume `vol`: in a file's data, for the offsets the tests use.
fn damage_after_name(vol: &Path, name: &[u8], after: usize) -> usize {
    let mut bytes = fs::read(vol).unwrap();
    let at = bytes
        .windows(name.len())
        .position(|w| w == name)
        .unwrap_or_else(|| panic!("{} does not name the file", vol.display()))
        + name.len()
        + after;
    bytes[at] ^= 0x55;
    fs::write(vol, bytes).unwrap();
    at
}

/// Flips the byte `at` of `data` where it is stored in `dir`'s volumes,
/// which hold it as it is. Returns the data as it now reads.
fn damage_stored(dir: &Path, data: &[u8], at: usize) -> Vec<u8> {
    // Long enough to be found once only.
    let probe = &data[at..at + 64];
    let mut hits = 0;
    for v in volumes(dir) {
        let path = dir.join(v);
        let mut bytes = fs::read(&path).unwrap();
        if let Some(i) = bytes.windows(probe.len()).position(|w| w == probe) {
            bytes[i] ^= 0x55;
            fs::write(&path, bytes).unwrap();
            hits += 1;
        }
    }
    assert_eq!(hits, 1, "the stored data was not found once");
    let mut damaged = data.to_vec();
    damaged[at] ^= 0x55;
    damaged
}

/// A finished run past damage: exit 6, every file of `files` but `damaged`
/// byte for byte, `damaged` only under its `.damaged` name and listed, and
/// every volume gone. `saved` is what the `.damaged` file must hold, where
/// the test knows it.
fn assert_skipped(
    run: &Output,
    archive: &Path,
    out: &Path,
    files: &Files,
    damaged: &str,
    saved: Option<&[u8]>,
) {
    let said = text(run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(
        said.contains("1 entry is damaged in the archive")
            && said.contains(&format!("{damaged}: ")),
        "{said}"
    );
    let kept = out.join(format!("{damaged}.damaged"));
    assert!(
        !out.join(damaged).exists(),
        "{damaged} is there under its own name"
    );
    let got = fs::read(&kept).unwrap_or_else(|e| panic!("{}: {e}", kept.display()));
    assert!(!got.is_empty());
    if let Some(saved) = saved {
        assert!(got == saved, "{damaged}.damaged holds other bytes");
    }
    let list = fs::read_to_string(out.join(LIST))
        .unwrap()
        .replace('\\', "/");
    assert!(list.contains(&format!("\n{damaged}: ")), "{list}");
    assert_eq!(list.lines().skip(4).count(), 1, "{list}");
    let mut rest = files.clone();
    rest.remove(damaged);
    for (name, data) in &rest {
        let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(got == *data, "{name} differs from the archive");
    }
    let mut expected: Vec<String> = rest.keys().cloned().collect();
    expected.extend([format!("{damaged}.damaged"), LIST.to_string()]);
    expected.sort();
    assert_eq!(
        files_under(out, out),
        expected,
        "what is in the output folder"
    );
    assert_consumed(archive);
    assert!(
        volumes(archive.parent().unwrap()).is_empty(),
        "no volume should be left"
    );
}

/// Every file under `dir`, relative to `out`, with `/` separators, sorted.
fn files_under(dir: &Path, out: &Path) -> Vec<String> {
    let mut all = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            all.extend(files_under(&p, out));
        } else {
            all.push(
                p.strip_prefix(out)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
    all.sort();
    all
}

/// Makes an archive in the folder it is given and returns its first volume.
type Build<'a> = dyn Fn(&Path) -> PathBuf + 'a;

/// A RAR 5 set made by RAR with a byte flipped in `name`, `after` bytes
/// past its name in the volume `vol`.
fn damaged_set(set: &str, vol: &str, name: &str, after: usize) -> impl Fn(&Path) -> PathBuf {
    let (set, vol, name) = (set.to_string(), vol.to_string(), name.to_string());
    move |d: &Path| {
        let first = copy_set(&set, d);
        damage_after_name(&d.join(&vol), name.as_bytes(), after);
        first
    }
}

/// Compressed files of a set made by RAR, one within a volume and one that
/// spans four: with the flag each is saved as `.damaged`, listed, its
/// volumes freed like the rest, every other file comes out byte for byte,
/// and the run exits 6. Without it, damage stops the run with the file
/// still in the archive.
#[test]
fn a_damaged_file_in_a_rar_set_is_saved_and_the_rest_come_out() {
    for (vol, name) in [
        ("set.part1.rar", "game/d.pak"),
        ("set.part3.rar", "game/c.pak"),
    ] {
        let build = damaged_set("rar5", vol, name, 500);
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path());
        let out = tmp.path().join("out");

        let stopped = extract_with(&archive, &out, None);
        let said = text(&stopped);
        assert_eq!(stopped.status.code(), Some(1), "{said}");
        assert!(
            said.contains(name) && said.contains("--skip-damaged"),
            "{said}"
        );
        assert!(!out.join(name).exists());
        assert!(!volumes(tmp.path()).is_empty());

        let run = skip_with(&archive, &out, &[], &[]);
        assert_skipped(&run, &archive, &out, &sample(), name, None);
    }
}

/// The archive offset of the byte `after` bytes past the first time `name`
/// appears in the volume `vol` of the set in `dir`, whose volumes follow
/// one another in name order.
fn offset_after_name(dir: &Path, vol: &str, name: &[u8], after: usize) -> u64 {
    let before: u64 = volumes(dir)
        .iter()
        .take_while(|v| *v != vol)
        .map(|v| fs::metadata(dir.join(v)).unwrap().len())
        .sum();
    let bytes = fs::read(dir.join(vol)).unwrap();
    let at = bytes
        .windows(name.len())
        .position(|w| w == name)
        .unwrap_or_else(|| panic!("{vol} does not name the file"));
    before + (at + name.len() + after) as u64
}

/// The system's cache holding a wrong byte of a compressed file, which
/// UnRAR reads the volumes through: the file fails to decode the same way
/// twice, but read past the cache its data differs from what the cache
/// holds, so the second decoding proves nothing. The run stops with
/// nothing saved as damaged, and the next one, reading the byte as it is,
/// extracts every file.
#[test]
fn a_misread_the_cache_keeps_in_a_compressed_file_is_not_taken_for_damage() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5", tmp.path());
    let name = "game/c.pak";
    let misread = offset_after_name(tmp.path(), "set.part3.rar", name.as_bytes(), 500);
    let misread = misread.to_string();
    let out = tmp.path().join("out");

    let run = skip_with(
        &archive,
        &out,
        &[],
        &[("HATCHZIP_MISREAD_CACHED", &misread)],
    );
    let said = text(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(
        said.contains("could not be read past the system's cache") && said.contains(name),
        "{said}"
    );
    assert_stopped_not_damaged(&run, &archive, &out);
    assert!(!out.join(name).exists());

    let run = skip_with(&archive, &out, &[], &[]);
    assert_ok(&run);
    assert_tree(&out, &sample());
    assert_consumed(&archive);
    assert!(volumes(tmp.path()).is_empty(), "no volume should be left");
}

/// Stored files in one volume and in a set written here, RAR 4 and RAR 5:
/// the `.damaged` file holds every byte, the one that was flipped included,
/// since UnRAR hands out the whole file before its checksum fails.
#[test]
fn a_damaged_stored_file_is_saved_whole_in_one_volume_and_in_a_set() {
    const NAME: &str = "game/b.pak";
    let files = sample();
    for v in [Version::Five, Version::Four] {
        for cap in [None, Some(16_384)] {
            let tmp = TempDir::new().unwrap();
            let archive = write_rar(tmp.path(), v, &entries_of(&files), cap, Naming::Part);
            let saved = damage_stored(tmp.path(), &files[NAME], 10_000);
            let out = tmp.path().join("out");
            let run = skip_with(&archive, &out, &[], &[]);
            assert_skipped(&run, &archive, &out, &files, NAME, Some(&saved));
        }
    }
}

/// Killed around the commit of every file, then run again with the flag:
/// the same output each time, the damaged file listed by the last run even
/// when an earlier one committed it.
#[test]
fn a_crash_around_every_commit_resumes_to_the_same_result() {
    let set = damaged_set("rar5", "set.part3.rar", "game/c.pak", 500);
    let files = sample();
    let single = |d: &Path| {
        let archive = write_rar(d, Version::Five, &entries_of(&files), None, Naming::Old);
        damage_stored(d, &files["game/b.pak"], 10_000);
        archive
    };
    let cases: [(&Build<'_>, &str); 2] = [(&set, "game/c.pak"), (&single, "game/b.pak")];
    for (build, name) in cases {
        for point in ["after-extract", "after-journal"] {
            for after in 0u32.. {
                let tmp = TempDir::new().unwrap();
                let archive = build(tmp.path());
                let out = tmp.path().join("out");
                let n = after.to_string();
                let crash = [
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", n.as_str()),
                ];
                let crashed = skip_with(&archive, &out, &[], &crash);
                if crashed.status.code() == Some(SKIPPED) {
                    assert!(after > 0, "{point} never crashed");
                    break;
                }
                assert!(!crashed.status.success(), "{}", text(&crashed));
                let run = skip_with(&archive, &out, &[], &[("HATCHZIP_BATCH_ENTRIES", "1")]);
                assert_skipped(&run, &archive, &out, &files, name, None);
            }
        }
    }
}

/// Encrypted RAR 5 proves the password for every file by its headers, so
/// data that fails its checksum with that password is damage: saved and
/// gone past like any other. A wrong password is still exit 5 with nothing
/// touched.
#[test]
fn a_damaged_file_in_an_encrypted_rar5_set_is_saved_and_the_rest_come_out() {
    let build = damaged_set("rar5-pw", "set.part1.rar", "game/d.pak", 500);
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path());
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let wrong = skip_with(&archive, &out, &["--password", "wrong"], &[]);
    assert_eq!(wrong.status.code(), Some(5), "{}", text(&wrong));
    assert_eq!(snapshot_dir(tmp.path()), before);
    refused_untouched(tmp.path(), &wrong);

    let run = skip_with(&archive, &out, &["--password", PW], &[]);
    assert_skipped(&run, &archive, &out, &small(), "game/d.pak", None);
}

/// RAR 4 has no check value for the password, so in an encrypted file a
/// wrong one cannot be told from damage: the flag is refused, saying so,
/// with every volume as it was. Without it the archive extracts as always.
#[test]
fn skip_damaged_is_refused_for_encrypted_rar4() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar4-pw", tmp.path());
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    for keep in [&[][..], &["--keep-archive"][..]] {
        let mut more = vec!["--password", PW];
        more.extend(keep);
        let run = skip_with(&archive, &out, &more, &[]);
        let said = text(&run);
        assert_eq!(run.status.code(), Some(1), "{said}");
        assert!(
            said.contains("RAR 4") && said.contains("Nothing was modified"),
            "{said}"
        );
        assert_eq!(snapshot_dir(tmp.path()), before);
        refused_untouched(tmp.path(), &run);
    }
    assert_ok(&extract_with(&archive, &out, Some(PW)));
    assert_tree(&out, &small());
}

/// The run stopped with nothing taken for damage: no `.damaged` file, no
/// list, and the archive still there with its progress saved.
fn assert_stopped_not_damaged(run: &Output, archive: &Path, out: &Path) {
    let said = text(run);
    assert!(
        !run.status.success() && run.status.code() != Some(SKIPPED),
        "{said}"
    );
    assert!(!said.contains("damaged in the archive and was"), "{said}");
    if out.exists() {
        let files = files_under(out, out);
        assert!(
            !files.iter().any(|n| n.ends_with(".damaged") || n == LIST),
            "{files:?}"
        );
    }
    assert!(archive.exists(), "the archive was removed");
}

/// A RAR 5 file whose data ends before its recorded size, as a volume cut
/// short during the run leaves it, without a CRC-32 or with one that
/// matches what is left: UnRAR has no checksum to fail and hands out the
/// short data without an error. That is never taken for damage.
#[test]
fn a_file_that_ends_early_without_an_error_is_never_damage() {
    for crc in [false, true] {
        let tmp = TempDir::new().unwrap();
        let data = noise(2_000, 3);
        // A file header as `file_piece` writes it, with a recorded size
        // larger than the data stored.
        let mut body = Vec::new();
        vint(2, &mut body); // file header
        vint(0x02, &mut body); // with data
        vint(data.len() as u64, &mut body);
        vint(if crc { 0x04 } else { 0 }, &mut body);
        vint(data.len() as u64 + 1_000, &mut body);
        vint(0x20, &mut body);
        if crc {
            body.extend(crc32fast::hash(&data).to_le_bytes());
        }
        vint(0, &mut body); // stored
        vint(0, &mut body); // Windows
        vint(5, &mut body);
        body.extend(b"b.bin");
        let mut file = b"Rar!\x1A\x07\x01\x00".to_vec();
        file.extend(block5(&[1, 0, 0]));
        let a = noise(3_000, 1);
        file.extend(file_piece(
            Version::Five,
            &entry("a.bin", a.clone()),
            &a,
            false,
            false,
        ));
        file.extend(block5(&body));
        file.extend(&data);
        file.extend(block5(&[5, 0, 0]));
        let archive = tmp.path().join("set.rar");
        fs::write(&archive, &file).unwrap();
        let out = tmp.path().join("out");
        let run = skip_with(&archive, &out, &[], &[("HATCHZIP_BATCH_ENTRIES", "1")]);
        assert_stopped_not_damaged(&run, &archive, &out);
        assert!(
            text(&run).contains("b.bin") && text(&run).contains("without an error"),
            "crc {crc}: {}",
            text(&run)
        );
    }
}

/// Reads a RAR 5 number in a test, as `vint` writes it.
fn read_vint(b: &[u8], at: &mut usize) -> u64 {
    let mut v = 0;
    for shift in (0..).step_by(7) {
        let byte = b[*at];
        *at += 1;
        v |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return v;
        }
    }
    unreachable!()
}

/// Where the CRC-32 field of the RAR 5 file header at `at` is, and where
/// the header ends, as `file_piece` writes it: no extra area, no time.
fn crc_field5(vol: &[u8], at: usize) -> (Option<usize>, usize) {
    let mut p = at + 4;
    let size = read_vint(vol, &mut p);
    let end = p + size as usize;
    read_vint(vol, &mut p); // type
    read_vint(vol, &mut p); // flags
    read_vint(vol, &mut p); // data size
    let flags = read_vint(vol, &mut p);
    read_vint(vol, &mut p); // unpacked size
    read_vint(vol, &mut p); // attributes
    ((flags & 0x04 != 0).then_some(p), end)
}

/// `a.bin` in the first volume, `b.bin` from there into the second, whose
/// only header, after the signature and the main header, is `b.bin`'s.
fn spanning_set(dir: &Path) -> (Files, PathBuf) {
    let mut files = Files::new();
    files.insert("a.bin".into(), noise(3_000, 1));
    files.insert("b.bin".into(), noise(20_000, 2));
    let entries: Vec<Entry> = files.iter().map(|(n, d)| entry(n, d.clone())).collect();
    let archive = write_rar(dir, Version::Five, &entries, Some(16_384), Naming::Part);
    assert_eq!(volumes(dir).len(), 2);
    (files, archive)
}

/// Where `b.bin`'s continuation header begins in the second volume.
const CONTINUATION: usize = 17;

/// The RAR 5 file header at `at` in `vol`, as `file_piece` writes it,
/// written anew with `more` added to the size it records and, unless
/// `crc`, without its CRC-32. Returns the volume.
fn rewrite_header5(vol: &[u8], at: usize, more: u64, crc: bool) -> Vec<u8> {
    let (crc_at, end) = crc_field5(vol, at);
    let mut p = at + 4;
    read_vint(vol, &mut p);
    let mut fields = Vec::new();
    for _ in 0..6 {
        let from = p;
        let v = read_vint(vol, &mut p);
        fields.push((from, v));
    }
    let mut body = Vec::new();
    vint(fields[0].1, &mut body); // type
    vint(fields[1].1, &mut body); // flags
    vint(fields[2].1, &mut body); // data size
    vint(
        if crc {
            fields[3].1
        } else {
            fields[3].1 & !0x04
        },
        &mut body,
    );
    vint(fields[4].1 + more, &mut body); // unpacked size
    vint(fields[5].1, &mut body); // attributes
    let rest = match crc_at {
        Some(c) if crc => c,
        Some(c) => c + 4,
        None => p,
    };
    body.extend(&vol[rest..end]);
    let mut out = vol[..at].to_vec();
    out.extend(block5(&body));
    out.extend(&vol[end..]);
    out
}

/// A file split over two volumes whose data ends before the size its
/// headers record, with a CRC-32 on its first piece and none on its last:
/// UnRAR checks no checksum that is not there and hands out the short data
/// without an error. That is never taken for damage.
#[test]
fn a_split_file_that_ends_early_without_an_error_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = spanning_set(tmp.path());
    let first = fs::read(&archive).unwrap();
    // After the signature and the main header, all of `a.bin`.
    let a = &files["a.bin"];
    let start =
        CONTINUATION + file_piece(Version::Five, &entry("a.bin", a.clone()), a, false, false).len();
    let (_, end) = crc_field5(&first, start);
    assert_eq!(&first[end - 5..end], b"b.bin", "b.bin's header");
    fs::write(&archive, rewrite_header5(&first, start, 1_000, true)).unwrap();
    let second = tmp.path().join("set.part2.rar");
    let vol = fs::read(&second).unwrap();
    fs::write(&second, rewrite_header5(&vol, CONTINUATION, 1_000, false)).unwrap();
    let out = tmp.path().join("out");
    let run = skip_with(&archive, &out, &[], &[("HATCHZIP_BATCH_ENTRIES", "1")]);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert!(
        text(&run).contains("b.bin") && text(&run).contains("without an error"),
        "{}",
        text(&run)
    );
}

/// The first volume renamed over during the run, by a copy in which an
/// encrypted file's header holds another AES IV: UnRAR opens the new file
/// by its name and decrypts data that is fine to something else, while the
/// handle the run holds on the first volume still reads the old one, whose
/// headers are as they were. The name no longer names the file the run
/// opened, so that is never taken for damage.
#[test]
fn a_first_volume_renamed_over_during_the_run_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-pw", tmp.path());
    let vol = fs::read(&archive).unwrap();
    let name = vol.windows(10).position(|w| w == b"game/d.pak").unwrap();
    let (header, extra, end) = header_around5(&vol, name);
    let mut at = record5(&vol, extra, end, 1);
    read_vint(&vol, &mut at);
    read_vint(&vol, &mut at);
    let iv = at + 1 + 16;
    let out = tmp.path().join("out");
    let knob = format!("set.part1.rar:{iv}:{header}");
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", knob.as_str()),
        ("HATCHZIP_RAR_FLIP_RENAME", "1"),
    ];
    let run = skip_with(&archive, &out, &["--password", PW], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert_ne!(fs::read(&archive).unwrap(), vol, "the knob changed nothing");
}

/// A volume replaced by a copy with the same bytes after the set's headers
/// were read and before UnRAR checks the set. The headers were read from
/// the file that was there, so the open is refused with nothing changed.
#[test]
fn a_volume_replaced_while_the_set_is_opened_is_refused_untouched() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5", tmp.path());
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let args = ["extract", a, "-o", o, "--keep-free", "0", "--yes"];
    let run = hatchzip(&args, &[("HATCHZIP_RAR_SWAP", "set.part2.rar")]);
    let said = text(&run);
    assert!(!run.status.success(), "{said}");
    assert!(
        said.contains("was replaced while it was being read")
            && said.contains("Nothing was modified"),
        "{said}"
    );
    refused_untouched(tmp.path(), &run);
    assert_eq!(snapshot_dir(tmp.path()), before);
}

/// On a filesystem that does not keep file numbers (FAT, exFAT, network, or
/// the debug knob), the same volume copied over the name has another file
/// ID but the same bytes, so it is still the set's volume.
#[test]
fn a_same_byte_replacement_is_not_refused_without_stable_file_numbers() {
    for lost in ["lost", "unknown"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set("rar5", tmp.path());
        let before = snapshot_dir(tmp.path());
        let out = tmp.path().join("out");
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        let args = ["extract", a, "-o", o, "--keep-free", "0", "--yes"];
        let run = hatchzip(
            &args,
            &[
                ("HATCHZIP_RAR_SWAP", "set.part2.rar"),
                ("HATCHZIP_HELD_FILE_NUMBERS", lost),
            ],
        );
        assert_ok(&run);
        assert_ne!(snapshot_dir(tmp.path()), before, "{lost}");
        assert_tree(&out, &sample());
        assert_consumed(&archive);
        assert!(volumes(tmp.path()).is_empty(), "{lost}");
    }
}

/// A damaged file is saved and listed with `--skip-damaged` when file
/// numbers are not kept, as on FAT and exFAT.
#[test]
fn a_damaged_file_is_saved_without_stable_file_numbers() {
    for lost in ["lost", "unknown"] {
        let build = damaged_set("rar5", "set.part3.rar", "game/c.pak", 500);
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path());
        let out = tmp.path().join("out");
        let run = skip_with(&archive, &out, &[], &[("HATCHZIP_HELD_FILE_NUMBERS", lost)]);
        assert_skipped(&run, &archive, &out, &sample(), "game/c.pak", None);
    }
}

/// A changed end header of a damaged file's volume is still never damage
/// when file numbers are not kept: the header bytes are compared.
#[test]
fn a_changed_end_header_is_never_damage_without_stable_file_numbers() {
    let tmp = TempDir::new().unwrap();
    let mut files = Files::new();
    files.insert("a.bin".into(), noise(3_000, 1));
    files.insert("b.bin".into(), noise(20_000, 2));
    let entries: Vec<Entry> = files.iter().map(|(n, d)| entry(n, d.clone())).collect();
    let archive = write_rar(tmp.path(), Version::Five, &entries, None, Naming::Old);
    damage_stored(tmp.path(), &files["b.bin"], 10_000);
    let vol = fs::read(&archive).unwrap();
    let end = vol.len() - 8;
    let out = tmp.path().join("out");
    let knob = format!("set.rar:{}:{end}", vol.len() - 1);
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", knob.as_str()),
        ("HATCHZIP_HELD_FILE_NUMBERS", "lost"),
    ];
    let run = skip_with(&archive, &out, &[], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert_ne!(fs::read(&archive).unwrap(), vol, "the knob changed nothing");
    assert_eq!(
        fs::read(&archive).unwrap().len(),
        vol.len(),
        "the archive was cut"
    );
}

/// Commands that only read the archive take it through a link: the name
/// leads to the file the run holds open, so it is not taken for a volume
/// that was replaced.
#[cfg(unix)]
#[test]
fn a_rar_read_through_a_link_is_not_taken_for_a_replaced_volume() {
    let tmp = TempDir::new().unwrap();
    let files = sample();
    let archive = write_rar(
        tmp.path(),
        Version::Five,
        &entries_of(&files),
        None,
        Naming::Old,
    );
    let link = tmp.path().join("link.rar");
    std::os::unix::fs::symlink(&archive, &link).unwrap();
    let before = snapshot_dir(tmp.path());
    for command in ["check", "list", "test"] {
        let run = hatchzip(&[command, link.to_str().unwrap()], &[]);
        assert_ok(&run);
        assert!(!text(&run).contains("was replaced"), "{}", text(&run));
    }
    assert_eq!(snapshot_dir(tmp.path()), before);
}

/// The test knob that changes a volume after it was checked never touches
/// an archive the extraction keeps.
#[test]
fn the_flip_knob_never_touches_a_kept_archive() {
    let tmp = TempDir::new().unwrap();
    let (files, archive) = spanning_set(tmp.path());
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let knob = [("HATCHZIP_RAR_FLIP", "set.part2.rar:23")];
    let run = skip_with(&archive, &out, &["--keep-archive"], &knob);
    assert_ok(&run);
    assert_eq!(snapshot_dir(tmp.path()), before);
    for (name, data) in &files {
        assert!(fs::read(out.join(name)).unwrap() == *data, "{name}");
    }
}

/// The RAR 5 header holding the byte at `pos` of `vol`: where it begins,
/// where its extra area begins, and where it ends. Found by its checksum.
fn header_around5(vol: &[u8], pos: usize) -> (usize, usize, usize) {
    for h in (8..pos).rev() {
        let mut p = h + 4;
        if p >= vol.len() {
            continue;
        }
        let size = read_vint(vol, &mut p) as usize;
        let end = p + size;
        if end <= pos || end > vol.len() || size == 0 {
            continue;
        }
        if crc32fast::hash(&vol[h + 4..end]).to_le_bytes() != vol[h..h + 4] {
            continue;
        }
        read_vint(vol, &mut p); // type
        let flags = read_vint(vol, &mut p);
        let extra = if flags & 1 != 0 {
            read_vint(vol, &mut p) as usize
        } else {
            0
        };
        return (h, end - extra, end);
    }
    panic!("no header holds byte {pos}");
}

/// Where the record of `kind` begins its content in the extra area from
/// `from` to `end` of `vol`.
fn record5(vol: &[u8], from: usize, end: usize, kind: u64) -> usize {
    let mut e = from;
    while e < end {
        let size = read_vint(vol, &mut e) as usize;
        let next = e + size;
        if read_vint(vol, &mut e) == kind {
            return e;
        }
        e = next;
    }
    panic!("no record of kind {kind}");
}

/// An encrypted file's header that still reads once the run is under way
/// but holds another AES IV: UnRAR decrypts the data that is fine to
/// something else and fails it. The header no longer says what it said when
/// the archive was checked, so that is never taken for damage. (UnRAR takes
/// a split file's IV from its first header; the one in a continuation does
/// not change what it decrypts.)
#[test]
fn a_changed_iv_in_a_file_header_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-pw", tmp.path());
    // `game/d.pak` begins in the first volume and runs into the third.
    let vol = fs::read(&archive).unwrap();
    let name = vol.windows(10).position(|w| w == b"game/d.pak").unwrap();
    let (header, extra, end) = header_around5(&vol, name);
    let crypt = record5(&vol, extra, end, 1);
    // Version, flags, the iteration count and the salt come before the IV.
    let mut at = crypt;
    read_vint(&vol, &mut at);
    read_vint(&vol, &mut at);
    let iv = at + 1 + 16;
    let out = tmp.path().join("out");
    let knob = format!("set.part1.rar:{iv}:{header}");
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", knob.as_str()),
    ];
    let run = skip_with(&archive, &out, &["--password", PW], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert!(text(&run).contains("game/d.pak"), "{}", text(&run));
}

/// A continuation header that still reads once the run is under way but
/// now holds a BLAKE2 hash record: UnRAR checks the file against a hash it
/// did not have when the archive was checked, and fails data that is fine.
/// That is never taken for damage. The record was there all along as one
/// of a kind nobody reads (0x57), and one changed byte makes it a hash
/// record (kind 2), so nothing else in the volume moves.
#[test]
fn a_hash_record_that_appears_in_a_continuation_header_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let (_, archive) = spanning_set(tmp.path());
    let second = tmp.path().join("set.part2.rar");
    let vol = fs::read(&second).unwrap();
    let (_, end) = crc_field5(&vol, CONTINUATION);
    let mut p = CONTINUATION + 4;
    read_vint(&vol, &mut p);
    let mut fields = Vec::new();
    for _ in 0..2 {
        fields.push(read_vint(&vol, &mut p));
    }
    let rest = vol[p..end].to_vec();
    // The record: its size, its kind, then BLAKE2 (0) and 32 bytes.
    let mut record = Vec::new();
    let mut content = vec![0x57, 0];
    content.extend(noise(32, 9));
    vint(content.len() as u64, &mut record);
    record.extend(content);
    let mut body = Vec::new();
    vint(fields[0], &mut body); // type
    vint(fields[1] | 0x01, &mut body); // flags, with an extra area
    vint(record.len() as u64, &mut body);
    body.extend(&rest);
    let kind_in_body = body.len() + 1;
    body.extend(&record);
    let mut rewritten = vol[..CONTINUATION].to_vec();
    let header = block5(&body);
    let kind_at = CONTINUATION + header.len() - body.len() + kind_in_body;
    rewritten.extend(header);
    rewritten.extend(&vol[end..]);
    assert_eq!(rewritten[kind_at], 0x57);
    fs::write(&second, &rewritten).unwrap();
    let out = tmp.path().join("out");
    let knob = format!("set.part2.rar:{kind_at}:{CONTINUATION}");
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", knob.as_str()),
    ];
    let run = skip_with(&archive, &out, &[], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert_eq!(
        fs::read(&second).unwrap()[kind_at],
        2,
        "the knob did not make it a hash record"
    );
}

/// A continuation header that still reads once the run is under way but
/// records another CRC-32, its own checksum written anew: UnRAR fails data
/// that is fine against it. The headers no longer say what they said when
/// the archive was checked, so that is never taken for damage.
#[test]
fn a_changed_continuation_header_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let (_, archive) = spanning_set(tmp.path());
    let second = tmp.path().join("set.part2.rar");
    let vol = fs::read(&second).unwrap();
    let (Some(crc), _) = crc_field5(&vol, CONTINUATION) else {
        panic!("the continuation records no CRC-32");
    };
    let out = tmp.path().join("out");
    let knob = format!("set.part2.rar:{crc}:{CONTINUATION}");
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", knob.as_str()),
    ];
    let run = skip_with(&archive, &out, &[], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert_ne!(fs::read(&second).unwrap(), vol, "the knob changed nothing");
}

/// A damaged file whose volume's end of archive header still reads once the
/// run is under way but says something else, its checksum written anew:
/// the volume no longer holds the headers it held when the archive was
/// checked, so the failure is never taken for damage, and nothing is cut.
#[test]
fn a_changed_end_header_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let mut files = Files::new();
    files.insert("a.bin".into(), noise(3_000, 1));
    files.insert("b.bin".into(), noise(20_000, 2));
    let entries: Vec<Entry> = files.iter().map(|(n, d)| entry(n, d.clone())).collect();
    let archive = write_rar(tmp.path(), Version::Five, &entries, None, Naming::Old);
    // `b.bin` is the last file, so it is decoded first, with the end header
    // still behind it.
    damage_stored(tmp.path(), &files["b.bin"], 10_000);
    let vol = fs::read(&archive).unwrap();
    let end = vol.len() - 8;
    assert_eq!(vol[end..], block5(&[5, 0, 0])[..], "the end header");
    let out = tmp.path().join("out");
    // Its end flags.
    let knob = format!("set.rar:{}:{end}", vol.len() - 1);
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", knob.as_str()),
    ];
    let run = skip_with(&archive, &out, &[], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert!(text(&run).contains("b.bin"), "{}", text(&run));
    let now = fs::read(&archive).unwrap();
    assert_ne!(now, vol, "the knob changed nothing");
    assert_eq!(now.len(), vol.len(), "the archive was cut");
}

/// A continuation header that no longer reads once the run is under way:
/// UnRAR goes on without it, and the file that spans into that volume fails
/// its checksum with every byte of its data still readable. That is never
/// taken for damage.
#[test]
fn an_unreadable_continuation_header_is_never_damage() {
    let tmp = TempDir::new().unwrap();
    let mut files = Files::new();
    files.insert("a.bin".into(), noise(3_000, 1));
    files.insert("b.bin".into(), noise(20_000, 2));
    let entries: Vec<Entry> = files.iter().map(|(n, d)| entry(n, d.clone())).collect();
    let archive = write_rar(
        tmp.path(),
        Version::Five,
        &entries,
        Some(16_384),
        Naming::Part,
    );
    // Only `b.bin`'s end is in the second volume, its header right after
    // the signature and the main header.
    assert_eq!(volumes(tmp.path()).len(), 2);
    let second = fs::read(tmp.path().join("set.part2.rar")).unwrap();
    let out = tmp.path().join("out");
    let flip = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_RAR_FLIP", "set.part2.rar:23"),
    ];
    let run = skip_with(&archive, &out, &[], &flip);
    assert_stopped_not_damaged(&run, &archive, &out);
    assert_ne!(
        fs::read(tmp.path().join("set.part2.rar")).unwrap(),
        second,
        "the knob changed nothing"
    );
}

/// An undamaged set extracts with the flag as it does without it, exit 0
/// and no list.
#[test]
fn an_undamaged_set_extracts_as_usual_with_the_flag() {
    for set in ["rar5", "rar4"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        assert_ok(&skip_with(&archive, &out, &[], &[]));
        assert_tree(&out, &sample());
        assert_consumed(&archive);
    }
    // Encrypted RAR 5, file names too, takes it with the password.
    for set in ["rar5-pw", "rar5-hp", "rar5-hp-set"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        assert_ok(&skip_with(&archive, &out, &["--password", PW], &[]));
        assert_tree(&out, &small());
        assert_consumed(&archive);
    }
}

#[test]
fn quick_open_data_recovery_record_and_comment() {
    extracts(|d| copy_set("rar5-extras", d), &small());
}

#[test]
fn rar4_written_here_with_both_namings() {
    for naming in [Naming::Old, Naming::Part] {
        extracts(
            |d| {
                write_rar(
                    d,
                    Version::Four,
                    &entries_of(&sample()),
                    Some(20_000),
                    naming,
                )
            },
            &sample(),
        );
    }
}

#[test]
fn one_rar5_file_written_here() {
    extracts(
        |d| write_rar(d, Version::Five, &entries_of(&sample()), None, Naming::Old),
        &sample(),
    );
}

#[test]
fn any_volume_name_finds_the_set() {
    let tmp = TempDir::new().unwrap();
    copy_set("rar5", tmp.path());
    let out = hatchzip(
        &["list", tmp.path().join("set.part2.rar").to_str().unwrap()],
        &[],
    );
    assert_ok(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("a.pak"));
}

/// UnRAR opens the volumes by name, which on Linux goes through its own
/// conversion of the path.
#[test]
fn a_set_in_a_folder_with_a_non_ascii_name() {
    extracts(
        |d| {
            let folder = d.join("Téléchargements 下载");
            fs::create_dir(&folder).unwrap();
            copy_set("rar5", &folder)
        },
        &sample(),
    );
}

#[test]
fn rar5_list_json_from_later_volume_reports_first_volume() {
    let tmp = TempDir::new().unwrap();
    let first = copy_set("rar5", tmp.path());
    let later = tmp.path().join("set.part2.rar");
    let before = snapshot_dir(tmp.path());

    assert_json_listing(&later, &first);
    assert_unchanged(&before);
}

#[test]
fn rar5_list_json_reports_archive_metadata_and_entries() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5", tmp.path());
    let before = snapshot_dir(tmp.path());

    assert_json_listing(&archive, &archive);
    assert_unchanged(&before);
}

#[test]
fn rar4_list_json_reports_archive_metadata_and_entries() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar4", tmp.path());
    let before = snapshot_dir(tmp.path());

    assert_json_listing(&archive, &archive);
    assert_unchanged(&before);
}

#[test]
fn test_reads_every_file() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar4", tmp.path());
    let before = snapshot_dir(tmp.path());
    let out = hatchzip(&["test", archive.to_str().unwrap()], &[]);
    assert_ok(&out);
    assert_unchanged(&before);
}

// -- Space is freed file by file ----------------------------------------------

/// Stops a run after each number of commits in turn and checks that every
/// commit gave space back: what is on disk is exactly what the journal says
/// is left, and it shrinks with every commit, inside a volume as well as a
/// volume at a time.
fn frees_after_every_batch(build: impl Fn(&Path) -> PathBuf) {
    frees_after_every_batch_with(build, &[]);
}

/// [`frees_after_every_batch`], with `env` for every run, such as the
/// password.
fn frees_after_every_batch_with(build: impl Fn(&Path) -> PathBuf, env: &[(&str, &str)]) {
    let mut last = u64::MAX;
    let mut commits = 0;
    for after in 1u32.. {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path());
        let original = on_disk(tmp.path());
        let n = after.to_string();
        let mut crash = env.to_vec();
        crash.extend([
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", &n),
        ]);
        let crashed = extract(&archive, &tmp.path().join("out"), &crash);
        if crashed.status.success() {
            break;
        }
        // `after` batches are committed and truncated; the next is not.
        let left = on_disk(tmp.path());
        assert_eq!(left, committed_len(&archive), "after {after} commits");
        assert!(
            left < last,
            "commit {after} freed nothing: {left} of {original}"
        );
        last = left;
        commits = after;
    }
    assert!(commits > 3, "only {commits} commits");
}

#[test]
fn space_is_freed_after_every_file_in_a_set() {
    frees_after_every_batch(|d| copy_set("rar5", d));
    frees_after_every_batch(|d| copy_set("rar4", d));
}

#[test]
fn space_is_freed_after_every_file_in_a_single_volume() {
    frees_after_every_batch(|d| {
        write_rar(d, Version::Five, &entries_of(&sample()), None, Naming::Old)
    });
    frees_after_every_batch(|d| {
        write_rar(d, Version::Four, &entries_of(&sample()), None, Naming::Old)
    });
}

/// A file that runs over four volumes keeps them all until it is out, even
/// after the files behind it are, and they then go together.
#[test]
fn a_split_file_keeps_its_volumes_until_it_is_out() {
    let big = noise(70_000, 7);
    let entries = vec![
        entry("game/first.txt", b"first\n".to_vec()),
        entry("game/big.bin", big.clone()),
        entry("game/after.bin", noise(15_000, 8)),
        entry("game/last.txt", b"last\n".to_vec()),
    ];
    let build = |d: &Path| write_rar(d, Version::Five, &entries, Some(20_000), Naming::Part);
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path());
    let all = volumes(tmp.path());
    assert!(all.len() >= 5, "{all:?}");
    // Two commits: last.txt, then after.bin. big.bin is next.
    let crashed = extract(
        &archive,
        &tmp.path().join("out"),
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert!(!crashed.status.success());
    let left = volumes(tmp.path());
    // big.bin starts in volume 1 and ends in volume 4, where after.bin
    // begins; that volume is cut, not deleted. The run stopped after
    // writing big.bin, before committing it.
    let out = tmp.path().join("out");
    assert!(out.join("game/after.bin").exists());
    assert!(left.len() >= 4, "a volume big.bin needs is gone: {left:?}");
    let cut = on_disk(tmp.path());
    assert_eq!(cut, committed_len(&archive));
    assert_eq!(left[..], all[..left.len()], "what is left is a prefix");

    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("game/big.bin")).unwrap(), big);
    assert_consumed(&archive);
}

// -- Crashes ---------------------------------------------------------------------

/// Kills the run at both crash points after every number of commits the run
/// makes, the last one included, and checks that a resume finishes it.
fn crash_everywhere(build: impl Fn(&Path) -> PathBuf, files: &Files) {
    crash_everywhere_with(build, files, &[]);
}

/// [`crash_everywhere`], with `env` for every run, such as the password.
fn crash_everywhere_with(build: impl Fn(&Path) -> PathBuf, files: &Files, env: &[(&str, &str)]) {
    for point in ["after-extract", "after-journal"] {
        for after in 0u32.. {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let out = tmp.path().join("out");
            let n = after.to_string();
            let mut crash = env.to_vec();
            crash.extend([
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", &n),
            ]);
            let crashed = extract(&archive, &out, &crash);
            if crashed.status.success() {
                assert!(after > 0, "{point} never crashed");
                break;
            }
            let resumed = extract(&archive, &out, env);
            assert!(
                resumed.status.success(),
                "{point}#{after}: the resume failed\n{}",
                stderr(&resumed)
            );
            assert_tree(&out, files);
            assert_consumed(&archive);
        }
    }
}

#[test]
fn crash_at_every_commit_rar5_set() {
    crash_everywhere(|d| copy_set("rar5", d), &sample());
}

#[test]
fn crash_at_every_commit_rar4_set() {
    crash_everywhere(|d| copy_set("rar4", d), &sample());
}

#[test]
fn crash_at_every_commit_rar5_single_volume() {
    crash_everywhere(
        |d| write_rar(d, Version::Five, &entries_of(&sample()), None, Naming::Old),
        &sample(),
    );
}

#[test]
fn crash_at_every_commit_rar4_single_volume() {
    crash_everywhere(
        |d| write_rar(d, Version::Four, &entries_of(&sample()), None, Naming::Old),
        &sample(),
    );
}

#[test]
fn crash_at_every_commit_with_quick_open_data() {
    crash_everywhere(|d| copy_set("rar5-extras", d), &small());
}

/// Every run commits one file and dies right after its journal write, until
/// one finishes.
#[test]
fn crash_after_every_journal_write_in_a_row() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5", tmp.path());
    let out = tmp.path().join("out");
    let crash = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    let mut last = String::new();
    for _ in 0..40 {
        let r = extract(&archive, &out, &crash);
        if r.status.success() {
            assert_tree(&out, &sample());
            assert_consumed(&archive);
            return;
        }
        last = stderr(&r);
    }
    panic!("never finished; the last run said:\n{last}");
}

// -- One big stored file -------------------------------------------------------

/// A stored file in one volume is plain bytes, so it is streamed like a tar
/// entry: its space is freed while it is written, at resume points that
/// survive a crash at each of their steps.
#[test]
fn a_big_stored_file_frees_space_as_it_goes() {
    const STEP: &str = "1048576";
    let mut files = small();
    files.insert("game/huge.bin".into(), noise(8_000_000, 11));
    let build = |d: &Path| write_rar(d, Version::Five, &entries_of(&files), None, Naming::Old);
    for point in [
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        for after in [0u32, 3] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let out = tmp.path().join("out");
            let n = after.to_string();
            let env = [
                ("HATCHZIP_STREAM_STEP", STEP),
                ("HATCHZIP_BATCH_ENTRIES", "1"),
            ];
            let mut crash = env.to_vec();
            crash.extend([("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", &n)]);
            let crashed = extract(&archive, &out, &crash);
            assert!(
                !crashed.status.success(),
                "{point}#{after} should have crashed"
            );
            let journal: serde_json::Value =
                serde_json::from_slice(&fs::read(&side_files(&archive)[0]).unwrap()).unwrap();
            if point != "stream-after-sync" || after > 0 {
                assert!(
                    !journal["resume"].is_null(),
                    "{point}#{after}: no resume point was saved"
                );
            }
            #[cfg(unix)]
            if point == "stream-after-punch" {
                use std::os::unix::fs::MetadataExt;
                let m = fs::metadata(&archive).unwrap();
                let freed = (after as u64 + 1) * 1_048_576 - 2 * 65_536;
                assert!(
                    m.blocks() * 512 + freed <= m.len().next_multiple_of(4096),
                    "{point}#{after}: {} of {} bytes still allocated",
                    m.blocks() * 512,
                    m.len()
                );
            }
            assert_ok(&extract(&archive, &out, &env));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A big stored file in one volume is streamed by the engine, not decoded
/// by UnRAR, and its CRC-32 checked as it goes. Damaged past its first
/// resume points, it is saved whole as `.damaged` with the flag, as a
/// streamed ZIP entry is, and a crash inside it resumes to the same result.
#[test]
fn a_damaged_big_stored_file_is_saved_while_it_is_streamed() {
    const NAME: &str = "game/huge.bin";
    let mut files = small();
    files.insert(NAME.into(), noise(8_000_000, 11));
    let env = [
        ("HATCHZIP_STREAM_STEP", "1048576"),
        ("HATCHZIP_BATCH_ENTRIES", "1"),
    ];
    for crash in [None, Some(("stream-after-punch", "2"))] {
        let tmp = TempDir::new().unwrap();
        let archive = write_rar(
            tmp.path(),
            Version::Five,
            &entries_of(&files),
            None,
            Naming::Old,
        );
        let saved = damage_stored(tmp.path(), &files[NAME], 6_000_000);
        let out = tmp.path().join("out");
        if let Some((point, after)) = crash {
            let mut knobs = env.to_vec();
            knobs.extend([
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", after),
            ]);
            let crashed = skip_with(&archive, &out, &[], &knobs);
            assert!(!crashed.status.success(), "{}", text(&crashed));
            assert_ne!(crashed.status.code(), Some(SKIPPED), "{}", text(&crashed));
        }
        let run = skip_with(&archive, &out, &[], &env);
        assert_skipped(&run, &archive, &out, &files, NAME, Some(&saved));
    }
}

// -- Passwords -------------------------------------------------------------------

const PW: &str = "secret";

/// Archives made with "Encrypt file names" (`-hp`): their headers are
/// encrypted too.
const HP_SETS: [&str; 3] = ["rar5-hp", "rar5-hp-set", "rar4-hp-set"];

/// `cleanup` compares a RAR in one pass from its front, a solid one too, and
/// finds one changed byte.
#[test]
fn cleanup_compares_sets_made_by_rar() {
    for (set, files, password) in [
        ("rar5", sample(), None),
        ("rar4", sample(), None),
        ("rar5-solid", small(), None),
        ("rar4-solid", small(), None),
        ("rar5-hp-set", small(), Some(PW)),
        ("rar4-pw", small(), Some(PW)),
    ] {
        let tmp = TempDir::new().unwrap();
        copy_set(set, tmp.path());
        for e in fs::read_dir(tmp.path()).unwrap() {
            set_mtime(&e.unwrap().path(), 1_700_000_000);
        }
        let out = tmp.path().join("set");
        fs::create_dir_all(out.join(EMPTY_DIR)).unwrap();
        for (name, data) in &files {
            let p = out.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }
        let look = || {
            let mut args = vec!["cleanup", tmp.path().to_str().unwrap(), "--json"];
            args.extend(password.iter().flat_map(|p| ["--password", *p]));
            let run = hatchzip(&args, &[]);
            assert_ok(&run);
            let v: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
            assert_eq!(v["archives"].as_array().unwrap().len(), 1, "{set}: {v}");
            v["archives"][0].clone()
        };
        let v = look();
        assert_eq!(v["status"], "identical", "{set}: {v}");
        let mut changed = files["game/d.pak"].clone();
        changed[3_000] ^= 1;
        fs::write(out.join("game/d.pak"), changed).unwrap();
        let v = look();
        assert_eq!(v["status"], "different", "{set}: {v}");
        assert_eq!(v["entries_different"], 1, "{set}: {v}");
    }
}

#[test]
fn password_protected_sets_extract_with_the_password() {
    for set in ["rar5-pw", "rar4-pw"].into_iter().chain(HP_SETS) {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        assert_ok(&extract_with(&archive, &out, Some(PW)));
        assert_tree(&out, &small());
        assert_consumed(&archive);
    }
}

/// A wrong password is "incorrect password", exit 5, for RAR 5 (by its check
/// value) and RAR 4 (by decoding a file, or the first encrypted header), and
/// nothing changes.
#[test]
fn a_wrong_or_missing_password_changes_nothing() {
    for set in ["rar5-pw", "rar4-pw"].into_iter().chain(HP_SETS) {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let before = snapshot_dir(tmp.path());
        for password in [None, Some("wrong"), Some("Secret")] {
            let out = extract_with(&archive, &tmp.path().join("out"), password);
            assert_eq!(
                out.status.code(),
                Some(5),
                "{set} {password:?}: {}",
                stderr(&out)
            );
            if password.is_some() {
                assert!(
                    stderr(&out).contains("incorrect password"),
                    "{set}: {}",
                    stderr(&out)
                );
            }
            assert_unchanged(&before);
            refused_untouched(tmp.path(), &out);
        }
    }
}

/// A saved password opens every encrypted set, RAR 4 and 5, with and
/// without encrypted file names, after a wrong one; with only wrong ones
/// saved the run ends with the password status and nothing changes.
#[test]
fn saved_passwords_open_encrypted_sets() {
    for set in ["rar5-pw", "rar4-pw"].into_iter().chain(HP_SETS) {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let keychain = tmp.path().join("keychain");
        let env = [("HATCHZIP_FAKE_KEYCHAIN", keychain.to_str().unwrap())];
        let before = snapshot_dir(tmp.path());
        let a = archive.to_str().unwrap();
        let out = tmp.path().join("out");
        let o = out.to_str().unwrap();
        let args = [
            "extract",
            a,
            "-o",
            o,
            "--keep-free",
            "0",
            "--yes",
            "--saved-passwords",
        ];

        assert_ok(&hatchzip_input(&["passwords", "add"], &env, "Secret\n"));
        let wrong = hatchzip(&args, &env);
        assert_eq!(wrong.status.code(), Some(5), "{set}: {}", stderr(&wrong));
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &wrong);

        assert_ok(&hatchzip_input(
            &["passwords", "add"],
            &env,
            &format!("{PW}\n"),
        ));
        assert_ok(&hatchzip_input(&["passwords", "add"], &env, "wrong\n"));
        let run = hatchzip(&args, &env);
        assert_ok(&run);
        assert_tree(&out, &small());
        assert_consumed(&archive);
    }
}

// -- Encrypted file names ------------------------------------------------------------

const WITH_PW: [(&str, &str); 1] = [("HATCHZIP_PASSWORD", PW)];

/// Nothing of an archive with encrypted file names can be read without the
/// password, not even its list, and a wrong one is caught before any file
/// is decoded. `test` checks it with the password.
#[test]
fn encrypted_file_names_need_the_password_to_list_and_test() {
    for set in HP_SETS {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let a = archive.to_str().unwrap();
        let before = snapshot_dir(tmp.path());
        for args in [vec!["list", a], vec!["test", a]] {
            assert_eq!(hatchzip(&args, &[]).status.code(), Some(5), "{set}");
            let wrong = hatchzip(&args, &[("HATCHZIP_PASSWORD", "Secret")]);
            assert_eq!(wrong.status.code(), Some(5), "{set}");
            assert!(stderr(&wrong).contains("incorrect password"), "{set}");
            assert_ok(&hatchzip(&args, &WITH_PW));
        }
        let listed = hatchzip(&["list", a, "--password", PW], &[]);
        assert!(String::from_utf8_lossy(&listed.stdout).contains("日本語.txt"));
        assert_unchanged(&before);
        assert_no_side_files(&archive);
    }
}

#[test]
fn space_is_freed_after_every_file_with_encrypted_names() {
    for set in HP_SETS {
        frees_after_every_batch_with(|d| copy_set(set, d), &WITH_PW);
    }
}

#[test]
fn crash_at_every_commit_rar5_encrypted_names() {
    crash_everywhere_with(|d| copy_set("rar5-hp", d), &small(), &WITH_PW);
}

#[test]
fn crash_at_every_commit_rar5_encrypted_names_set() {
    crash_everywhere_with(|d| copy_set("rar5-hp-set", d), &small(), &WITH_PW);
}

#[test]
fn crash_at_every_commit_rar4_encrypted_names_set() {
    crash_everywhere_with(|d| copy_set("rar4-hp-set", d), &small(), &WITH_PW);
}

/// The password is never written down, so a resume asks for it again, and
/// a wrong one changes nothing of what is left.
#[test]
fn a_resumed_run_with_encrypted_names_needs_the_password_again() {
    for set in HP_SETS {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        let crashed = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_PASSWORD", PW),
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                // Not after the journal write: a resume finishes that
                // truncation before it opens the archive.
                ("HATCHZIP_CRASH_AT", "after-extract"),
                ("HATCHZIP_CRASH_AFTER", "3"),
            ],
        );
        assert!(!crashed.status.success());
        let journal = fs::read_to_string(&side_files(&archive)[0]).unwrap();
        assert!(!journal.contains(PW));
        let before = snapshot_dir(tmp.path());
        for password in [None, Some("wrong")] {
            let r = extract_with(&archive, &out, password);
            assert_eq!(r.status.code(), Some(5), "{set}: {}", stderr(&r));
            assert_unchanged(&before);
        }
        assert_ok(&extract_with(&archive, &out, Some(PW)));
        assert_tree(&out, &small());
        assert_consumed(&archive);
    }
}

/// Kept, the archive never changes, through a crash and its resume too.
#[test]
fn encrypted_file_names_extract_while_kept() {
    for set in HP_SETS {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let before = snapshot_dir(tmp.path());
        let out = tmp.path().join("out");
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        let args = ["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"];
        let crashed = hatchzip(
            &args,
            &[
                ("HATCHZIP_PASSWORD", PW),
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "2"),
            ],
        );
        assert!(!crashed.status.success());
        assert_unchanged(&before);
        assert_ok(&hatchzip(&args, &WITH_PW));
        assert_tree(&out, &small());
        assert_unchanged(&before);
        assert_no_side_files(&archive);
    }
}

/// A password long enough that RAR 4's key derivation hashes whole blocks
/// of it, where RAR keeps a quirk of RAR 2.9's SHA-1, and with characters
/// outside ASCII, which RAR 4 hashes as UTF-16 and RAR 5 as UTF-8.
#[test]
fn a_long_password_with_non_ascii_characters() {
    const LONG_PW: &str = "correct horse battery staple, ünïcödé 日本語";
    for set in ["rar4-hp-long", "rar5-hp-long"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        let before = snapshot_dir(tmp.path());
        let wrong = extract_with(&archive, &out, Some(&LONG_PW[..LONG_PW.len() - 3]));
        assert_eq!(wrong.status.code(), Some(5), "{set}: {}", stderr(&wrong));
        assert_unchanged(&before);
        assert_ok(&extract_with(&archive, &out, Some(LONG_PW)));
        assert_eq!(fs::read(out.join("hello.txt")).unwrap(), b"hello\n");
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
        assert_consumed(&archive);
    }
}

/// Once the password is proven, a header that fails its checksum is damage
/// (exit 4), not a wrong password: in RAR 5 by the check value of the
/// archive encryption header, in RAR 4 by the headers of the first volume.
#[test]
fn a_damaged_encrypted_header_is_refused_untouched_as_damage() {
    // The second volume's main header, after the signature and the archive
    // encryption header (38 bytes) and the main header's IV; in RAR 4 after
    // the signature, the plain main header and the salt of the next one.
    for (set, volume, at) in [
        ("rar5-hp-set", "set.part2.rar", 8 + 38 + 16 + 2),
        ("rar5-hp-set", "set.part1.rar", 8 + 38 + 16 + 2),
        ("rar4-hp-set", "set.part2.rar", 7 + 13 + 8 + 2),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let path = tmp.path().join(volume);
        let mut bytes = fs::read(&path).unwrap();
        bytes[at] ^= 0xFF;
        fs::write(&path, bytes).unwrap();
        let before = snapshot_dir(tmp.path());
        let out = extract_with(&archive, &tmp.path().join("out"), Some(PW));
        assert_eq!(
            out.status.code(),
            Some(4),
            "{set} {volume}: {}",
            stderr(&out)
        );
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &out);
    }
}

/// UnRAR refuses a set whose volumes disagree on encrypted file names, so
/// that no volume can be swapped for one with other files; so does HatchZip.
#[test]
fn volumes_that_disagree_on_encrypted_names_are_refused_untouched() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-hp-set", tmp.path());
    let other =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5-pw/set.part2.rar");
    fs::copy(other, tmp.path().join("set.part2.rar")).unwrap();
    let before = snapshot_dir(tmp.path());
    let out = extract_with(&archive, &tmp.path().join("out"), Some(PW));
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    let want = format!(
        "{} belongs to another set (volume 2 does not have encrypted file names, and the \
         first volume does); put the right volume in its place. Nothing was modified",
        tmp.path().join("set.part2.rar").display()
    );
    assert!(stderr(&out).contains(&want), "{}", stderr(&out));
    assert_unchanged(&before);
    refused_untouched(tmp.path(), &out);
}

type MakeSet = fn(&Path) -> PathBuf;
type Keep = fn(u64) -> u64;

/// A volume that ends early, as a download that stopped does, is damage
/// (exit 4) that names the volume and says to download it again, before
/// anything is touched: cut inside a header, inside a file's data, and
/// right after a file with no end of archive header.
#[test]
fn a_cut_off_volume_says_to_download_it_again_untouched() {
    let cases: [(&str, MakeSet, &str, Keep); 6] = [
        (
            "rar5 single, in the data",
            |d| write_rar(d, Version::Five, &two_files().1, None, Naming::Old),
            "set.rar",
            |len| len / 2,
        ),
        (
            "rar4 single, in the data",
            |d| write_rar(d, Version::Four, &two_files().1, None, Naming::Old),
            "set.rar",
            |len| len / 2,
        ),
        (
            "rar5 single, in the end header",
            |d| write_rar(d, Version::Five, &two_files().1, None, Naming::Old),
            "set.rar",
            |len| len - 3,
        ),
        (
            "rar4 single, before the end header",
            |d| write_rar(d, Version::Four, &two_files().1, None, Naming::Old),
            "set.rar",
            |len| len - 7,
        ),
        (
            "rar5 part7",
            |d| copy_set("rar5", d),
            "set.part7.rar",
            |len| len / 2,
        ),
        (
            "rar4 set.r03",
            |d| copy_set("rar4", d),
            "set.r03",
            |len| len / 2,
        ),
    ];
    for (what, build, volume, keep) in cases {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path());
        let path = tmp.path().join(volume);
        let len = fs::metadata(&path).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(keep(len))
            .unwrap();
        let before = snapshot_dir(tmp.path());
        let out = extract(&archive, &tmp.path().join("out"), &[]);
        assert_eq!(out.status.code(), Some(4), "{what}: {}", stderr(&out));
        let want = format!(
            "{} is cut short, like a download that stopped early. Download it again. Nothing \
             was modified",
            path.display()
        );
        assert!(stderr(&out).contains(&want), "{what}: {}", stderr(&out));
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &out);
    }
}

/// A volume of another set in this set's place names the volume and says
/// to put the right one there, before anything is touched (exit 4): one
/// numbered for another position, and one whose files don't carry on from
/// the volume before it.
#[test]
fn a_volume_of_another_set_is_named_untouched() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar");
    for (from, to, why) in [
        (
            "rar5-solid/set.part2.rar",
            "set.part3.rar",
            "this is volume 2 of its set, found in position 3",
        ),
        ("rar5-pw/set.part2.rar", "set.part2.rar", "do not line up"),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set("rar5", tmp.path());
        let path = tmp.path().join(to);
        fs::copy(fixtures.join(from), &path).unwrap();
        let before = snapshot_dir(tmp.path());
        let out = extract(&archive, &tmp.path().join("out"), &[]);
        assert_eq!(out.status.code(), Some(4), "{from}: {}", stderr(&out));
        let err = stderr(&out);
        let start = format!("{} belongs to another set (", path.display());
        assert!(err.contains(&start), "{from}: {err}");
        assert!(err.contains(why), "{from}: {err}");
        assert!(
            err.contains("); put the right volume in its place. Nothing was modified"),
            "{from}: {err}"
        );
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &out);
    }
}

/// An archive with encrypted file names can only be listed, and closed
/// again, with the password. Without one restore is refused with a hint,
/// a wrong one changes nothing, and with the right one the set is closed
/// by an encrypted end header: what is left reads back, with UnRAR's
/// `unrar t` where it is installed and with HatchZip itself, and the
/// password is written nowhere. A restore stopped after its append is
/// undone and run again.
#[test]
fn restore_with_the_password_closes_encrypted_file_names() {
    for set in HP_SETS {
        for stop in [None, Some("restore-appended")] {
            let tmp = TempDir::new().unwrap();
            let archive = copy_set(set, tmp.path());
            let out = tmp.path().join("out");
            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_PASSWORD", PW),
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "after-extract"),
                    ("HATCHZIP_CRASH_AFTER", "3"),
                ],
            );
            assert!(aborted(&crashed), "{set}: {}", stderr(&crashed));
            let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
            let args = ["restore", a, "-o", o];

            let before = snapshot_dir(tmp.path());
            let none = hatchzip(&args, &[]);
            assert_eq!(none.status.code(), Some(5), "{set}: {}", stderr(&none));
            assert!(
                stderr(&none).contains("encrypted file names"),
                "{}",
                stderr(&none)
            );
            assert!(stderr(&none).contains("--password"), "{}", stderr(&none));
            for wrong in ["wrong", "Secret"] {
                let r = hatchzip(&[&args[..], &["--password", wrong]].concat(), &[]);
                assert_eq!(r.status.code(), Some(5), "{set}: {}", stderr(&r));
                assert!(stderr(&r).contains("incorrect password"), "{}", stderr(&r));
            }
            assert_unchanged(&before);
            assert!(side_files(&archive)[0].exists(), "the progress was lost");

            if let Some(point) = stop {
                let r = hatchzip_input(
                    &[&args[..], &["--password-stdin"]].concat(),
                    &[("HATCHZIP_CRASH_AT", point)],
                    &format!("{PW}\n"),
                );
                assert!(aborted(&r), "{set}: {}", stderr(&r));
                // The journal, the tail, the appended volume and the files
                // extracted so far: none of them may hold the password.
                let left = files_under(tmp.path(), tmp.path());
                let journal = side_files(&archive)[0].clone();
                let journal = journal.file_name().unwrap().to_string_lossy();
                assert!(left.iter().any(|p| *p == journal), "{left:?}");
                for rel in left {
                    assert_no_password(&tmp.path().join(rel));
                }
            }
            let pw_file = tmp.path().join("pw.txt");
            fs::write(&pw_file, format!("{PW}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&pw_file, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let restored = hatchzip(
                &[&args[..], &["--password-file", pw_file.to_str().unwrap()]].concat(),
                &[],
            );
            assert_ok(&restored);
            assert!(
                !stderr(&restored).contains("not used"),
                "{}",
                stderr(&restored)
            );
            assert_no_side_files(&archive);
            for (path, _) in snapshot_dir(tmp.path()) {
                assert_no_password(&path);
            }
            // The last volume left ends with an end header encrypted like
            // the others, so nothing can be read without the password.
            let listed = hatchzip(&["list", a], &[]);
            assert_eq!(listed.status.code(), Some(5), "{set}: {}", stderr(&listed));
            assert_others_read(&archive, set, PW);
            assert_ok(&extract_with(&archive, &out, Some(PW)));
            assert_tree(&out, &small());
            assert_consumed(&archive);
        }
    }
}

/// `unrar t` and `7z t` on a restored archive find nothing to report. Only
/// UnRAR follows the main header's offset to the quick open record.
fn assert_others_read(archive: &Path, set: &str, pw: &str) {
    for program in ["unrar", "7z"] {
        match std::process::Command::new(program)
            .args(["t", &format!("-p{pw}")])
            .arg(archive)
            .output()
        {
            Ok(t) => assert!(
                t.status.success(),
                "{program} t {set}: {}{}",
                String::from_utf8_lossy(&t.stdout),
                stderr(&t)
            ),
            // CI installs both and sets this, so neither is skipped there.
            Err(e) => {
                let expected = std::env::var("HATCHZIP_EXPECT_RAR_READERS");
                assert!(
                    expected.map_or(true, |v| v.is_empty()),
                    "{program} t {set}: not run ({e})"
                );
                eprintln!("SKIPPED: {program} t {set}: not run ({e})");
            }
        }
    }
}

/// What a RAR 5 archive's main header says of the records behind the
/// files, and where its checksum and the bytes that covers are.
struct Main5 {
    crc: std::ops::Range<usize>,
    body: std::ops::Range<usize>,
    flags: u64,
    /// Where the locator's offsets are, each with its value.
    offsets: Vec<(std::ops::Range<usize>, u64)>,
}

/// A RAR 5 variable length number at `at`, which it moves past it.
fn number(b: &[u8], at: &mut usize) -> u64 {
    let mut v = 0;
    for shift in (0..).step_by(7) {
        let byte = b[*at];
        *at += 1;
        v |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            break;
        }
    }
    v
}

fn main5(b: &[u8]) -> Main5 {
    // The header follows the 8 bytes of the signature.
    let mut at = 12;
    let size = number(b, &mut at) as usize;
    let end = at + size;
    assert_eq!(number(b, &mut at), 1, "not a main header");
    assert_eq!(number(b, &mut at) & 3, 1, "no extra area");
    let extra = number(b, &mut at) as usize;
    let flags = number(b, &mut at);
    let mut offsets = Vec::new();
    at = end - extra;
    while at < end {
        let record = number(b, &mut at) as usize;
        let next = at + record;
        if number(b, &mut at) == 1 {
            let present = number(b, &mut at);
            for _ in 0..(present & 3).count_ones() {
                let from = at;
                let offset = number(b, &mut at);
                offsets.push((from..at, offset));
            }
        }
        at = next;
    }
    Main5 {
        crc: 8..12,
        body: 12..end,
        flags,
        offsets,
    }
}

/// The main header of a RAR 5 archive with encrypted headers, decrypted
/// with `pw` and put behind 8 bytes in place of the signature, so that
/// [`main5`] reads it.
fn main5_hp(b: &[u8], pw: &str) -> Vec<u8> {
    use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::NoPadding};
    // The archive encryption header follows the signature and its CRC.
    let mut at = 12;
    let size = number(b, &mut at) as usize;
    let end = at + size;
    assert_eq!(number(b, &mut at), 4, "headers not encrypted");
    for _ in 0..3 {
        number(b, &mut at);
    }
    let count = b[at];
    let salt = &b[at + 1..at + 17];
    let mut key = [0; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(pw.as_bytes(), salt, 1 << count, &mut key);
    let (iv, data) = (&b[end..end + 16], &b[end + 16..]);
    let decrypt = |len: usize| {
        let mut out = data[..len].to_vec();
        cbc::Decryptor::<aes::Aes256>::new_from_slices(&key, iv)
            .unwrap()
            .decrypt_padded::<NoPadding>(&mut out)
            .unwrap();
        out
    };
    let mut at = 4;
    let size = number(&decrypt(16), &mut at) as usize;
    let mut header = vec![0; 8];
    header.extend(decrypt((at + size).div_ceil(16) * 16));
    header
}

/// Restore only needs the password of a RAR whose file names are encrypted.
/// One given for any other archive, here a plain one and one with only its
/// file data encrypted, is not used: restore completes, as extract does
/// with a password it does not need, and says the password went unused.
#[test]
fn restore_warns_when_the_password_is_not_used() {
    for (set, env) in [("rar5", &[][..]), ("rar5-pw", &WITH_PW[..])] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        let crashed = extract(
            &archive,
            &out,
            &[
                env,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "after-extract"),
                    ("HATCHZIP_CRASH_AFTER", "3"),
                ],
            ]
            .concat(),
        );
        assert!(aborted(&crashed), "{set}: {}", stderr(&crashed));
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        let r = hatchzip(&["restore", a, "-o", o, "--password", PW], &[]);
        assert_ok(&r);
        assert!(
            stderr(&r).contains("warning: the password was not used"),
            "{set}: {}",
            stderr(&r)
        );
        assert_eq!(stderr(&r).matches("not used").count(), 1, "{}", stderr(&r));
        assert_no_side_files(&archive);
        assert_ok(&extract_with(&archive, &out, Some(PW)));
        assert_consumed(&archive);
    }
}

fn assert_no_password(path: &Path) {
    let bytes = fs::read(path).unwrap();
    assert!(
        !bytes.windows(PW.len()).any(|w| w == PW.as_bytes()),
        "{} holds the password",
        path.display()
    );
}

// -- Refused before anything is touched -------------------------------------------

#[test]
fn solid_archives_extract_when_kept_and_rar4_only_then() {
    for (set, files) in [
        ("rar5-solid", small()),
        ("rar4-solid", small()),
        ("rar5-solid-one", solid()),
        ("rar5-solid-set", solid()),
        ("rar5-solid-repeats", repeats()),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let before = snapshot_dir(tmp.path());
        if set == "rar4-solid" {
            let out = extract(&archive, &tmp.path().join("out"), &[]);
            assert!(!out.status.success());
            let err = stderr(&out);
            assert!(
                err.contains("solid") && err.contains("--keep-archive"),
                "{err}"
            );
            assert_unchanged(&before);
            refused_untouched(tmp.path(), &out);
        }

        let kept = hatchzip(
            &[
                "extract",
                archive.to_str().unwrap(),
                "-o",
                tmp.path().join("out").to_str().unwrap(),
                "--keep-free",
                "0",
                "--keep-archive",
            ],
            &[],
        );
        assert_ok(&kept);
        assert_tree(&tmp.path().join("out"), &files);
        assert_unchanged(&before);
        assert_no_side_files(&archive);
    }
}

/// A solid RAR 5 that fits next to its archive is one unit as well: it goes
/// once every file is out, and a crash before that starts over from it.
#[test]
fn solid_rar5_archives_extract_in_place() {
    for (set, files, password) in [
        ("rar5-solid", small(), None),
        ("rar5-solid-one", solid(), None),
        ("rar5-solid-set", solid(), None),
        ("rar5-solid-repeats", repeats(), None),
        ("rar5-solid-pw", solid(), Some("secret")),
        ("rar5-solid-hp", solid(), Some("secret")),
    ] {
        let env: Vec<_> = password
            .map(|p| ("HATCHZIP_PASSWORD", p))
            .into_iter()
            .collect();
        extracts_with(|d| copy_set(set, d), &files, &env);
        crash_everywhere_with(|d| copy_set(set, d), &files, &env);
    }
}

/// Kept, a solid set is one unit; a crash in it resumes from the start of
/// the set and the archive stays as it was.
#[test]
fn a_kept_solid_archive_resumes_after_a_crash() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-solid", tmp.path());
    let before = snapshot_dir(tmp.path());
    let out = tmp.path().join("out");
    let args = |a: &Path, o: &Path| {
        vec![
            "extract".to_string(),
            a.to_string_lossy().into_owned(),
            "-o".into(),
            o.to_string_lossy().into_owned(),
            "--keep-free".into(),
            "0".into(),
            "--keep-archive".into(),
        ]
    };
    let a = args(&archive, &out);
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    let crashed = hatchzip(&a, &[("HATCHZIP_CRASH_AT", "after-extract")]);
    assert!(!crashed.status.success());
    assert_unchanged(&before);
    assert_ok(&hatchzip(&a, &[]));
    assert_tree(&out, &small());
    assert_unchanged(&before);
}

#[test]
fn rar5_solid_check_json_says_it_fits_in_place() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-solid", tmp.path());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert_ok(&run);

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];
    let plan = &result["space_plan"];

    assert!(result["error"].is_null());
    assert_eq!(plan["fits_in_place"], true);
    assert!(plan["fits_with_archive_kept"].is_boolean());

    assert!(plan["in_place_refusal_reason"].is_null());
}

#[test]
fn rar4_solid_check_json_reports_in_place_refusal() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar4-solid", tmp.path());

    let run = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "--json",
            "--keep-free",
            "0",
        ],
        &[],
    );

    assert_eq!(run.status.code(), Some(1));
    assert!(!run.stderr.is_empty());

    let document: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();

    assert_eq!(document["version"], 1);

    let archives = document["archives"].as_array().unwrap();
    assert_eq!(archives.len(), 1);

    let result = &archives[0];
    let plan = &result["space_plan"];

    assert!(result["error"].is_null());
    assert!(plan["fits_in_place"].is_null());
    assert!(plan["fits_with_archive_kept"].is_boolean());

    let refusal = plan["in_place_refusal_reason"].as_str().unwrap();
    assert!(refusal.contains("solid"), "{refusal}");
}
#[test]
fn a_missing_volume_is_refused_untouched() {
    use hatchzip_core::{archive::MissingVolume, engine::Job};

    for (set, name) in [
        ("rar4", "set.r00"),
        ("rar4", "set.r05"),
        ("rar5", "set.part4.rar"),
        ("rar5", "set.part7.rar"),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let missing = tmp.path().join(name);
        fs::remove_file(&missing).unwrap();
        let before = snapshot_dir(tmp.path());
        let Err(error) = Job::open(&archive, false, None, Default::default()) else {
            panic!("opened {set} without {name}");
        };
        let volume = error.downcast_ref::<MissingVolume>().unwrap();
        assert_eq!(volume.expected, missing);

        let out = extract(&archive, &tmp.path().join("out"), &[]);
        assert!(!out.status.success());
        assert!(stderr(&out).contains(&format!("{name} is missing")));
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &out);
    }
}

#[test]
fn selected_rar_volumes_can_be_listed_and_verified() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use hatchzip_core::{archive::MissingVolume, session};

    for (set, second, third) in [
        ("rar4", "set.r00", "set.r01"),
        ("rar5", "set.part2.rar", "set.part3.rar"),
    ] {
        let source = TempDir::new().unwrap();
        let alternate = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let primary = copy_set(set, source.path());
        let reads = Default::default();
        let normal = session::inspect_volumes(&primary, &[], None, None, &reads).unwrap();
        let inventory = |report: &session::VolumeInspection| {
            report
                .entries()
                .map(|item| (item.path.clone(), item.size))
                .collect::<Vec<_>>()
        };
        let expected = inventory(&normal);
        drop(normal);

        let other_folder = other.path().join("naïve résumé 日本語");
        fs::create_dir(&other_folder).unwrap();
        let selected = alternate.path().join(second);
        let selected_after = other_folder.join(third);
        fs::rename(source.path().join(second), &selected).unwrap();
        fs::rename(source.path().join(third), &selected_after).unwrap();
        let Err(error) = session::inspect_volumes(&primary, &[], None, None, &reads) else {
            panic!("opened {set} without {second}");
        };
        assert_eq!(
            error.downcast_ref::<MissingVolume>().unwrap().expected,
            source.path().join(second)
        );

        let before_source = snapshot_dir(source.path());
        let before_alternate = snapshot_dir(alternate.path());
        let before_other = snapshot_dir(&other_folder);
        let choices = [selected, selected_after];
        let opened = session::inspect_volumes(&primary, &choices, None, None, &reads).unwrap();
        assert_eq!(inventory(&opened), expected);
        let verified = AtomicU64::new(0);
        opened
            .verify(&|bytes| {
                verified.fetch_add(bytes, Ordering::Relaxed);
            })
            .unwrap();
        assert_eq!(
            verified.load(Ordering::Relaxed),
            expected.iter().map(|(_, size)| size).sum::<u64>()
        );
        assert_unchanged(&before_source);
        assert_unchanged(&before_alternate);
        assert_unchanged(&before_other);

        // After switching directories UnRAR may try a sibling there first.
        // Even an identical copy must not replace the path the parser used.
        fs::copy(&choices[1], alternate.path().join(third)).unwrap();
        let grouped =
            session::inspect_volumes(&primary, &choices[..1], None, None, &reads).unwrap();
        assert_eq!(inventory(&grouped), expected);
        grouped.verify(&|_| {}).unwrap();
        assert!(session::inspect_volumes(&primary, &choices, None, None, &reads).is_err());
    }
}

#[test]
fn a_first_rar5_volume_cannot_stand_in_for_a_continuation() {
    use hatchzip_core::session;

    let source = TempDir::new().unwrap();
    let alternate = TempDir::new().unwrap();
    let primary = copy_set("rar5", source.path());
    let original = source.path().join("set.part2.rar");
    let selected = alternate.path().join("set.part2.rar");
    fs::rename(&original, &selected).unwrap();
    let genuine = fs::read(&selected).unwrap();
    fs::copy(&primary, &selected).unwrap();
    let before = snapshot_dir(alternate.path());

    let Err(error) = session::inspect_volumes(
        &primary,
        std::slice::from_ref(&selected),
        None,
        None,
        &Default::default(),
    ) else {
        panic!("the first volume was accepted in position two");
    };
    assert!(format!("{error:#}").contains("volume 1 of its set, found in position 2"));
    assert_unchanged(&before);

    fs::write(&selected, genuine).unwrap();
    session::inspect_volumes(&primary, &[selected], None, None, &Default::default())
        .unwrap()
        .verify(&|_| {})
        .unwrap();
}

#[test]
fn a_damaged_header_is_refused_untouched_as_damage() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5", tmp.path());
    let third = tmp.path().join("set.part3.rar");
    let mut bytes = fs::read(&third).unwrap();
    // Inside the first file header after the signature and main header.
    bytes[40] ^= 0xFF;
    fs::write(&third, bytes).unwrap();
    let before = snapshot_dir(tmp.path());
    let out = extract(&archive, &tmp.path().join("out"), &[]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    assert_unchanged(&before);
    refused_untouched(tmp.path(), &out);
}

/// Names that would land outside the output folder are refused before
/// anything is touched, in RAR 4 (`\` separators) and RAR 5 (`/`).
#[test]
fn hostile_names_are_refused_untouched() {
    for (v, name) in [
        (Version::Four, "..\\evil.txt"),
        (Version::Four, "game\\..\\..\\evil.txt"),
        (Version::Four, "C:\\evil.txt"),
        (Version::Five, "../evil.txt"),
        (Version::Five, "game/../../evil.txt"),
        (Version::Five, "game/a\0b.txt"),
    ] {
        let tmp = TempDir::new().unwrap();
        let mut entries = entries_of(&small());
        entries.insert(0, entry(name, b"evil\n".to_vec()));
        let archive = write_rar(tmp.path(), v, &entries, None, Naming::Old);
        let before = snapshot_dir(tmp.path());
        let out = extract(&archive, &tmp.path().join("out"), &[]);
        assert!(!out.status.success(), "{name:?} was extracted");
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &out);
        assert!(!tmp.path().join("evil.txt").exists());
    }
}

/// A leading slash is dropped, as tar does, and a `\` inside a RAR 5 name
/// is part of the name, which WinRAR writes as `_` on Windows; so does
/// HatchZip, everywhere.
#[test]
fn absolute_names_and_backslashes_land_inside() {
    let tmp = TempDir::new().unwrap();
    let mut entries = entries_of(&small());
    entries.push(entry("/game/rooted.txt", b"rooted\n".to_vec()));
    entries.push(entry("game/back\\slash.txt", b"slash\n".to_vec()));
    let archive = write_rar(tmp.path(), Version::Five, &entries, None, Naming::Old);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    let mut files = small();
    files.insert("game/rooted.txt".into(), b"rooted\n".to_vec());
    files.insert("game/back_slash.txt".into(), b"slash\n".to_vec());
    assert_tree(&out, &files);
}

/// Two names that differ only in case would race on a case-insensitive
/// disk, and are refused there as for every format.
#[test]
fn names_differing_only_in_case_depend_on_the_destination() {
    let tmp = TempDir::new().unwrap();
    let mut entries = entries_of(&small());
    entries.push(entry("game/D.PAK", b"other\n".to_vec()));
    let archive = write_rar(tmp.path(), Version::Five, &entries, None, Naming::Old);
    let out = tmp.path().join("out");
    if hatchzip_core::session::case_sensitive(tmp.path()) {
        assert_ok(&extract(&archive, &out, &[]));
        let mut files = small();
        files.insert("game/D.PAK".into(), b"other\n".to_vec());
        assert_tree(&out, &files);
        return;
    }
    let before = snapshot_dir(tmp.path());
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success());
    assert_unchanged(&before);
    refused_untouched(tmp.path(), &run);
}

/// Extracts a set whose volume 1 holds `first`, followed by two files big
/// enough to make later units that commit, and delete volumes, first. The
/// run must either finish or fail with every volume still there.
fn finishes_or_changes_nothing(first: Entry) -> bool {
    let tmp = TempDir::new().unwrap();
    let entries = vec![
        first,
        entry("game/a.pak", noise(30_000, 1)),
        entry("game/b.pak", noise(30_000, 2)),
    ];
    let archive = write_rar(
        tmp.path(),
        Version::Four,
        &entries,
        Some(20_000),
        Naming::Part,
    );
    let before = snapshot_dir(tmp.path());
    let out = extract(
        &archive,
        &tmp.path().join("out"),
        &[("HATCHZIP_BATCH_ENTRIES", "1")],
    );
    if out.status.success() {
        return true;
    }
    assert_unchanged(&before);
    false
}

/// RAR 2 and 3 stored a name that fits the OEM code page without its
/// Unicode form. Here, Latin-1 "café.txt".
#[test]
fn a_name_without_its_unicode_form() {
    finishes_or_changes_nothing(Entry {
        name: b"game\\caf\xe9.txt".to_vec(),
        data: b"oem\n".to_vec(),
        dir: false,
        info: 0,
        link: None,
        unix: None,
    });
}

/// Refused as not supported (exit 1), not as damage, and untouched.
fn refused_as_unsupported(archive: &Path, dir: &Path, says: &str) {
    let before = snapshot_dir(dir);
    let out = extract(archive, &dir.join("out"), &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains(says), "{}", stderr(&out));
    assert_unchanged(&before);
    refused_untouched(dir, &out);
}

/// RAR 7 can compress with dictionaries up to 64 GB, which UnRAR refuses
/// past 4 GB unless asked, and which need that much memory. Refused when
/// the archive is opened, not when the file comes up.
#[test]
fn a_dictionary_over_4_gb_is_refused_untouched() {
    let tmp = TempDir::new().unwrap();
    let mut entries = entries_of(&small());
    // Algorithm version 1 (RAR 7), dictionary 128 KB << 16: 8 GB.
    entries.push(Entry {
        info: 1 | 16 << 10,
        ..entry("game/huge-dictionary.bin", b"data\n".to_vec())
    });
    let archive = write_rar(tmp.path(), Version::Five, &entries, None, Naming::Old);
    refused_as_unsupported(&archive, tmp.path(), "8 GB dictionary");
    let out = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(
        stderr(&out).contains(
            "The archive was not modified; WinRAR 7 or unrar 7, on a computer with that much \
             memory, can extract it"
        ),
        "{}",
        stderr(&out)
    );
}

/// Longer than the 1023 characters of UnRAR's `FileNameW`; read in full
/// through `FileNameEx`.
#[test]
fn a_name_longer_than_1024_characters_extracts() {
    let dir = "d".repeat(240);
    let name = format!("game/{dir}/{dir}/{dir}/{dir}/{dir}/deep.txt");
    assert!(name.len() > 1024);
    let finished = finishes_or_changes_nothing(entry(&name, b"deep\n".to_vec()));
    // macOS can't create a path this long (1024 bytes at most), so there it
    // must be refused with the archive untouched instead.
    assert!(finished || cfg!(target_os = "macos"));
}

/// Volumes of an older, longer set with the same name sit after the last
/// volume of this one. The last volume says no more follow, so they are not
/// part of it and must be left alone.
#[test]
fn volumes_after_the_last_one_are_not_part_of_the_set() {
    let tmp = TempDir::new().unwrap();
    let set = |dir: &str, n: u64| -> Vec<Entry> {
        (1..=n)
            .map(|i| entry(&format!("{dir}/f{i}.bin"), noise(15_000, i)))
            .collect()
    };
    write_rar(
        tmp.path(),
        Version::Four,
        &set("old", 5),
        Some(20_000),
        Naming::Part,
    );
    let old = volumes(tmp.path()).len();
    let archive = write_rar(
        tmp.path(),
        Version::Four,
        &set("new", 2),
        Some(20_000),
        Naming::Part,
    );
    let new = (1..)
        .take_while(|i| {
            fs::read(tmp.path().join(format!("set.part{i}.rar")))
                .is_ok_and(|b| b.windows(3).any(|w| w == b"new"))
        })
        .count();
    assert!(old > new, "the old set must be longer");
    let stray = tmp.path().join(format!("set.part{}.rar", new + 1));
    let before = fs::read(&stray).unwrap();

    let r = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(
        !r.status.success(),
        "a set with a stray volume was extracted"
    );
    assert!(
        stderr(&r).contains("belongs to another one"),
        "{}",
        stderr(&r)
    );
    assert_eq!(fs::read(&stray).unwrap(), before);
}

/// `.z01` is a split ZIP, not a RAR volume, unless a `.rar` of the same
/// name is next to it.
#[test]
fn a_z01_file_is_not_taken_for_a_rar_volume() {
    let tmp = TempDir::new().unwrap();
    let z01 = tmp.path().join("game.z01");
    fs::write(&z01, b"PK\x07\x08 not a rar").unwrap();
    let out = hatchzip(&["list", z01.to_str().unwrap()], &[]);
    assert!(!out.status.success());
    assert!(!stderr(&out).contains("game.rar"), "{}", stderr(&out));
}

// -- Restore -----------------------------------------------------------------------

/// A half-extracted set is turned back into one any tool opens, holding the
/// files not yet extracted; extracting it again gives the rest.
#[test]
fn restore_gives_back_a_set_holding_the_rest() {
    for (set, files) in [
        ("rar5", sample()),
        ("rar4", sample()),
        ("rar5-extras", small()),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        let crashed = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-extract"),
                ("HATCHZIP_CRASH_AFTER", "3"),
            ],
        );
        assert!(!crashed.status.success());
        assert_ok(&hatchzip(
            &[
                "restore",
                archive.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
            ],
            &[],
        ));
        assert_no_side_files(&archive);
        assert_ok(&hatchzip(&["test", archive.to_str().unwrap()], &[]));
        assert_others_read(&archive, set, PW);

        let more = tmp.path().join("more");
        assert_ok(&extract(&archive, &more, &[]));
        // The two folders together hold every file, once.
        for (name, data) in &files {
            let a = fs::read(out.join(name)).ok();
            let b = fs::read(more.join(name)).ok();
            assert!(
                a.is_some() != b.is_some(),
                "{set}: {name} in both or neither"
            );
            assert_eq!(a.or(b).as_ref(), Some(data), "{set}: {name}");
        }
    }
}

/// The quick open and recovery records lie behind the files, so they are cut
/// off with the last of them. Restore clears the main header's offsets to
/// them, which UnRAR would follow past the end, and its recovery record
/// flag, and changes nothing else in front of the cut. A restore killed
/// after that is undone, the header included.
#[test]
fn restore_clears_what_the_main_header_says_of_records_that_are_gone() {
    let written = |dir: &Path| rar5_with_quick_open(dir, &two_files().1, |_, h| h);
    let made_by_rar = |dir: &Path| copy_set("rar5-extras", dir);
    type Build<'a> = &'a dyn Fn(&Path) -> PathBuf;
    let cases: [(Build, Files, usize, u64); 2] = [
        (&written, two_files().0, 1, 0),
        (&made_by_rar, small(), 2, 8),
    ];
    for (build, files, records, flags) in cases {
        for killed in [false, true] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let original = fs::read(&archive).unwrap();
            let header = main5(&original);
            assert_eq!((header.offsets.len(), header.flags), (records, flags));
            assert!(header.offsets.iter().all(|(_, offset)| *offset != 0));
            let out = tmp.path().join("out");
            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "after-extract"),
                    ("HATCHZIP_CRASH_AFTER", "1"),
                ],
            );
            assert!(aborted(&crashed), "{}", stderr(&crashed));
            let args = [
                "restore",
                archive.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
            ];
            if killed {
                let r = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "restore-appended")]);
                assert!(aborted(&r), "{}", stderr(&r));
                assert_ne!(
                    fs::read(&archive).unwrap()[header.body.clone()],
                    original[header.body]
                );
                assert_ok(&extract(&archive, &out, &[]));
                for (name, data) in &files {
                    assert_eq!(&fs::read(out.join(name)).unwrap(), data, "{name}");
                }
                assert_consumed(&archive);
                continue;
            }
            assert_ok(&hatchzip(&args, &[]));
            let restored = fs::read(&archive).unwrap();
            let now = main5(&restored);
            assert_eq!(now.body, header.body);
            assert_eq!(now.flags, 0);
            let places = |h: &Main5| {
                h.offsets
                    .iter()
                    .map(|(at, _)| at.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(places(&now), places(&header));
            assert!(now.offsets.iter().all(|(_, offset)| *offset == 0));
            let sum = crc32fast::hash(&restored[now.body.clone()]);
            assert_eq!(restored[now.crc], sum.to_le_bytes());
            let end = restored.len() - 8;
            assert_eq!(restored[now.body.end..end], original[header.body.end..end]);
            assert_others_read(&archive, "records that are gone", PW);
        }
    }
}

/// With encrypted headers the main header is written back encrypted:
/// after a restore it still decrypts with the password and its CRC holds,
/// with the locator's offsets and the recovery record flag cleared.
#[test]
fn restore_clears_an_encrypted_main_header() {
    const HP_PW: &str = "hi123";
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-hp-extras", tmp.path());
    let before = main5_hp(&fs::read(&archive).unwrap(), HP_PW);
    let header = main5(&before);
    assert_eq!((header.offsets.len(), header.flags), (2, 8));
    assert!(header.offsets.iter().all(|(_, offset)| *offset != 0));
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_PASSWORD", HP_PW),
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(aborted(&crashed), "{}", stderr(&crashed));
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    assert_ok(&hatchzip(
        &["restore", a, "-o", o, "--password", HP_PW],
        &[],
    ));
    let after = main5_hp(&fs::read(&archive).unwrap(), HP_PW);
    let now = main5(&after);
    assert_eq!(now.body, header.body);
    assert_eq!(now.flags, 0);
    let places = |h: &Main5| {
        h.offsets
            .iter()
            .map(|(at, _)| at.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(places(&now), places(&header));
    assert!(now.offsets.iter().all(|(_, offset)| *offset == 0));
    let sum = crc32fast::hash(&after[now.body.clone()]);
    assert_eq!(after[now.crc], sum.to_le_bytes());
    assert_others_read(&archive, "rar5-hp-extras", HP_PW);
}

/// Killed after it appends the end header, restore is undone by the next
/// run, which either restores again or continues the extraction.
#[test]
fn an_interrupted_restore_can_be_run_again() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5", tmp.path());
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "4"),
        ],
    );
    assert!(!crashed.status.success());
    let a = archive.to_str().unwrap();
    let r = hatchzip(
        &["restore", a, "-o", out.to_str().unwrap()],
        &[("HATCHZIP_CRASH_AT", "restore-appended")],
    );
    assert!(!r.status.success());
    // Continuing the extraction instead.
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &sample());
    assert_consumed(&archive);
}

/// Stored files of 1.1 to 2.3 MB and small ones between them.
fn writers_files() -> Files {
    let mut files = Files::new();
    for i in 0..5u64 {
        let len = 1_100_000 + i as usize * 300_000;
        files.insert(format!("game/big{i}.bin"), noise(len, 70 + i));
        files.insert(format!("game/small{i}.txt"), format!("small {i}\n").into());
    }
    files
}

/// One RAR 5 file and RAR 4 volumes of 1 MB, of [`writers_files`].
fn writers_builds(files: &Files) -> [(&'static str, Box<Build<'_>>); 2] {
    [
        (
            "one rar 5 file",
            Box::new(move |d: &Path| {
                write_rar(d, Version::Five, &entries_of(files), None, Naming::Old)
            }),
        ),
        (
            "rar 4 volumes of 1 MB",
            Box::new(move |d: &Path| {
                write_rar(
                    d,
                    Version::Four,
                    &entries_of(files),
                    Some(1_000_000),
                    Naming::Part,
                )
            }),
        ),
    ]
}

/// A RAR is decoded on one thread, so with `--writers` its files of 1 MiB
/// or more are written by writer threads (`crates/core/src/writers.rs`).
/// Extracted whole, and killed as one of them is finished with others in
/// flight, a resumed run gives the same files, in one file and across
/// volumes. `rar` writes solid archives of compressed files only, which are
/// not extracted in place; these are of stored files, written here, which
/// take the same path through the writers.
#[test]
fn writers_killed_in_flight_resume_to_the_same_result() {
    let files = writers_files();
    for (what, build) in writers_builds(&files) {
        for after in [None, Some(0), Some(1), Some(2), Some(4)] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let out = tmp.path().join("out");
            let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
            let args = [
                "extract",
                a,
                "-o",
                o,
                "--keep-free",
                "0",
                "--yes",
                "--writers",
                "4",
            ];
            if let Some(after) = after {
                let n = after.to_string();
                let crash = [
                    ("HATCHZIP_CRASH_AT", "writers-in-flight"),
                    ("HATCHZIP_CRASH_AFTER", n.as_str()),
                ];
                let crashed = hatchzip(&args, &crash);
                assert!(aborted(&crashed), "{what} #{after}: {}", text(&crashed));
            }
            assert_ok(&hatchzip(&args, &[]));
            assert_tree(&out, &files);
            assert_consumed(&archive);
        }
    }
}

/// A stored file that fails its checksum, among files written by writers:
/// saved whole with the one flipped byte as `.damaged`, every other file
/// byte for byte, also when killed with files in flight and resumed.
#[test]
fn writers_go_past_a_damaged_file() {
    let files = writers_files();
    let name = "game/big2.bin";
    for (what, build) in writers_builds(&files) {
        for after in [None, Some(0), Some(1), Some(3)] {
            let tmp = TempDir::new().unwrap();
            let archive = build(tmp.path());
            let saved = damage_stored(tmp.path(), &files[name], 700_000);
            let out = tmp.path().join("out");
            let more = ["--writers", "4"];
            if let Some(after) = after {
                let n = after.to_string();
                let crash = [
                    ("HATCHZIP_CRASH_AT", "writers-in-flight"),
                    ("HATCHZIP_CRASH_AFTER", n.as_str()),
                ];
                let crashed = skip_with(&archive, &out, &more, &crash);
                assert!(aborted(&crashed), "{what} #{after}: {}", text(&crashed));
            }
            let run = skip_with(&archive, &out, &more, &[]);
            assert_skipped(&run, &archive, &out, &files, name, Some(&saved));
        }
    }
}

// -- Symbolic links ------------------------------------------------------------

/// The files of the `links` fixtures.
fn link_files() -> Files {
    let mut files = Files::new();
    files.insert("game/a.txt".into(), b"hello\n".to_vec());
    files.insert("game/sub/b.txt".into(), b"inside sub\n".to_vec());
    files
}

/// The links of the `links` fixtures and their targets: to a file, to a
/// folder, up a level, and out of the output folder, to `outside.txt` next
/// to it.
const LINKS: [(&str, &str); 4] = [
    ("game/to-file", "a.txt"),
    ("game/to-dir", "sub"),
    ("game/sub/up", "../a.txt"),
    ("game/outside", "../../outside.txt"),
];

/// What `game/outside` points at, put there before the run.
const OUTSIDE: &[u8] = b"not the archive's\n";

fn put_outside(tmp: &Path) {
    fs::write(tmp.join("outside.txt"), OUTSIDE).unwrap();
}

/// The files byte for byte, every link with its target, and nothing else.
/// A link is a symbolic link, or on Windows the text file holding its
/// target that HatchZip writes there. The link out of the output folder is
/// made as it is, as tar's are, and the file it points at is left as it
/// was: read through the link, it is that file.
fn assert_links(out: &Path) {
    let files = link_files();
    for (name, data) in &files {
        let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(got == *data, "{name} differs from the archive");
    }
    let mut real = 0;
    for (link, target) in LINKS {
        let path = out.join(link);
        let meta = fs::symlink_metadata(&path).unwrap_or_else(|e| panic!("{link}: {e}"));
        if meta.file_type().is_symlink() {
            assert_eq!(fs::read_link(&path).unwrap(), Path::new(target), "{link}");
            real += 1;
        } else {
            assert!(meta.is_file(), "{link} is neither a link nor a text link");
            assert_eq!(fs::read(&path).unwrap(), target.as_bytes(), "{link}");
        }
    }
    let outside = out.parent().unwrap().join("outside.txt");
    assert_eq!(fs::read(&outside).unwrap(), OUTSIDE, "outside.txt changed");
    if real == LINKS.len() {
        assert_eq!(fs::read(out.join("game/to-file")).unwrap(), b"hello\n");
        assert_eq!(fs::read(out.join("game/sub/up")).unwrap(), b"hello\n");
        assert!(out.join("game/to-dir/b.txt").is_file());
        assert_eq!(fs::read(out.join("game/outside")).unwrap(), OUTSIDE);
    } else {
        assert_eq!(real, 0, "some links are links and some are text");
    }
    let mut all = Vec::new();
    let mut dirs = vec![out.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if fs::symlink_metadata(&p).unwrap().is_dir() {
                dirs.push(p);
            } else {
                let rel = p.strip_prefix(out).unwrap().to_string_lossy();
                all.push(rel.replace('\\', "/"));
            }
        }
    }
    all.sort();
    let mut want: Vec<String> = files
        .keys()
        .cloned()
        .chain(LINKS.iter().map(|(l, _)| l.to_string()))
        .collect();
    want.sort();
    assert_eq!(all, want);
}

#[test]
fn symbolic_links_in_rar5_and_rar4_come_out_as_links() {
    for set in ["rar5-links", "rar4-links"] {
        let tmp = TempDir::new().unwrap();
        put_outside(tmp.path());
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        assert_links(&out);
        assert_consumed(&archive);
        assert!(volumes(tmp.path()).is_empty(), "{set}: a volume was left");
    }
}

/// Killed around the commit of every file, the last one before the links
/// are made included, then run again: the same files and links each time.
#[test]
fn a_crash_around_every_commit_resumes_past_the_links() {
    for set in ["rar5-links", "rar4-links"] {
        for point in ["after-extract", "after-journal"] {
            for after in 0u32.. {
                let tmp = TempDir::new().unwrap();
                put_outside(tmp.path());
                let archive = copy_set(set, tmp.path());
                let out = tmp.path().join("out");
                let n = after.to_string();
                let crash = [
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", n.as_str()),
                ];
                let crashed = extract(&archive, &out, &crash);
                if crashed.status.success() {
                    assert!(after > 1, "{set} {point} never crashed");
                    assert_links(&out);
                    break;
                }
                assert!(
                    aborted(&crashed),
                    "{set} {point}#{after}: {}",
                    text(&crashed)
                );
                assert_ok(&extract(&archive, &out, &[]));
                assert_links(&out);
                assert_consumed(&archive);
            }
        }
    }
}

/// A link with an entry inside it is refused as tar's is, before anything
/// is touched: made in order, `a/b` would be written through `a`.
#[test]
fn a_rar_entry_inside_a_link_is_refused_untouched() {
    for set in ["rar5-through", "rar4-through"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let before = snapshot_dir(tmp.path());
        let out = extract(&archive, &tmp.path().join("out"), &[]);
        assert!(!out.status.success(), "{set}");
        assert!(
            text(&out).contains("'a' is a symbolic link, but 'a/b' requires a folder"),
            "{set}: {}",
            text(&out)
        );
        assert_unchanged(&before);
        refused_untouched(tmp.path(), &out);
    }
}

#[test]
fn rar5_hard_links_share_writes_unless_the_drive_needs_a_copy() {
    for fallback in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set("rar5-hardlink", tmp.path());
        let out = tmp.path().join("out");
        let force = [("HATCHZIP_NO_HARD_LINKS", "1")];
        let run = extract(&archive, &out, if fallback { &force } else { &[] });
        assert_ok(&run);
        assert_eq!(stderr(&run).contains("independent copies"), fallback);
        let link = out.join("game/a.txt");
        assert_eq!(fs::read(&link).unwrap(), b"hello\n");
        fs::write(out.join("game/hard.txt"), b"edited").unwrap();
        assert_eq!(
            fs::read(link).unwrap(),
            if fallback { b"hello\n" } else { b"edited" }
        );
        assert_consumed(&archive);
    }
}

#[test]
fn rar5_hard_link_fallback_leaves_an_unowned_matching_part() {
    let tmp = TempDir::new().unwrap();
    let archive = copy_set("rar5-hardlink", tmp.path());
    let out = tmp.path().join("out");
    let force = ("HATCHZIP_NO_HARD_LINKS", "1");
    let crash = extract(
        &archive,
        &out,
        &[force, ("HATCHZIP_CRASH_AT", "after-journal")],
    );
    assert!(aborted(&crash), "{}", text(&crash));
    let part = out.join("game/a.txt.hatchzip-part");
    fs::write(&part, b"hel").unwrap();
    let run = extract(&archive, &out, &[force]);
    assert!(!run.status.success(), "{}", text(&run));
    assert_eq!(fs::read(&part).unwrap(), b"hel");
    assert!(!out.join("game/a.txt").exists());
    fs::rename(part, tmp.path().join("saved")).unwrap();
    for point in [
        "merge-link-part",
        "merge-link-first-write",
        "merge-link-copy",
    ] {
        let crash = extract(&archive, &out, &[force, ("HATCHZIP_CRASH_AT", point)]);
        assert!(aborted(&crash), "{point}: {}", text(&crash));
    }
    assert_ok(&extract(&archive, &out, &[force]));
    assert_eq!(fs::read(out.join("game/a.txt")).unwrap(), b"hello\n");
}

#[cfg(unix)]
#[test]
fn rar5_empty_copy_refuses_a_replaced_staging_file() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for point in ["merge-link-created", "merge-link-unrecorded"] {
        let tmp = TempDir::new().unwrap();
        let mut copy = link_entry(Version::Five, "copy", 5, b"source");
        copy.unix = Some((0, 1_600_000_000));
        let archive = write_rar(
            tmp.path(),
            Version::Five,
            &[entry("source", vec![]), copy],
            None,
            Naming::Old,
        );
        let out = tmp.path().join("out");
        let crash = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", point)]);
        assert!(aborted(&crash), "{}", text(&crash));
        let stage = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".hatchzip-")
            })
            .unwrap();
        let saved = tmp.path().join("saved");
        fs::rename(&stage, &saved).unwrap();
        fs::write(&stage, []).unwrap();
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o644)).unwrap();
        let before = fs::metadata(&stage).unwrap();
        let run = extract(&archive, &out, &[]);
        assert!(!run.status.success(), "{}", text(&run));
        assert!(!out.join("copy").exists());
        let after = fs::metadata(&stage).unwrap();
        assert_eq!(after.ino(), before.ino());
        assert_eq!(after.mode(), before.mode());
        fs::rename(&stage, tmp.path().join("replacement")).unwrap();
        if point == "merge-link-created" {
            fs::rename(saved, stage).unwrap();
        }
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(fs::metadata(out.join("copy")).unwrap().mode() & 0o777, 0);
    }
}

#[test]
fn rar5_picked_reference_volumes_stay_bound_on_resume() {
    let v = Version::Five;
    let entries = [
        entry("source", noise(6000, 3)),
        link_entry(v, "hard", 4, b"source"),
        link_entry(v, "copy", 5, b"source"),
    ];
    let clean = TempDir::new().unwrap();
    let expected = clean.path().join("out");
    let first = write_rar(clean.path(), v, &entries, Some(2048), Naming::Part);
    assert_ok(&extract(&first, &expected, &[]));
    for keep in [false, true] {
        let tmp = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let first = write_rar(tmp.path(), v, &entries, Some(2048), Naming::Part);
        let second = other.path().join("set.part2.rar");
        fs::rename(tmp.path().join("set.part2.rar"), &second).unwrap();
        let out = tmp.path().join("out");
        let mut args = vec![
            "extract",
            "--parts",
            "--keep-free",
            "0",
            "--yes",
            "-o",
            out.to_str().unwrap(),
        ];
        if keep {
            args.push("--keep-archive");
        }
        args.extend([first.to_str().unwrap(), second.to_str().unwrap()]);
        let crash = hatchzip(
            &args,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
            ],
        );
        assert!(aborted(&crash), "{}", text(&crash));
        let journal = fs::read(&side_files(&first)[0]).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&journal).unwrap()["version"],
            23
        );
        let saved = other.path().join("original");
        fs::rename(&second, &saved).unwrap();
        let mut swapped = fs::read(&saved).unwrap();
        swapped[100] ^= 1;
        fs::write(&second, &swapped).unwrap();
        let refused = extract(&first, &out, &[]);
        assert!(!refused.status.success(), "{}", text(&refused));
        assert_eq!(fs::read(&second).unwrap(), swapped);
        assert_eq!(fs::read(&side_files(&first)[0]).unwrap(), journal);
        fs::remove_file(&second).unwrap();
        fs::rename(&saved, &second).unwrap();
        assert_ok(&extract(&first, &out, &[]));
        assert_eq!(first.exists(), keep);
        assert_eq!(second.exists(), keep);
        for name in ["source", "hard", "copy"] {
            assert_eq!(
                fs::read(out.join(name)).unwrap(),
                fs::read(expected.join(name)).unwrap()
            );
        }
    }
}

#[test]
fn rar5_keep_both_resumes_after_settling_a_reference_target() {
    let v = Version::Five;
    let data = noise(6000, 3);
    let entries = [
        entry("source", data.clone()),
        link_entry(v, "hard", 4, b"source"),
        link_entry(v, "copy", 5, b"source"),
    ];
    for (keep, base) in [(false, 13), (true, 12)] {
        let tmp = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let first = write_rar(tmp.path(), v, &entries, Some(2048), Naming::Part);
        let second = other.path().join("set.part2.rar");
        fs::rename(tmp.path().join("set.part2.rar"), &second).unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("source"), b"mine").unwrap();
        let mut args = vec![
            "extract",
            "--parts",
            "--keep-both",
            "--keep-free",
            "0",
            "--yes",
            "-o",
            out.to_str().unwrap(),
        ];
        if keep {
            args.push("--keep-archive");
        }
        args.extend([first.to_str().unwrap(), second.to_str().unwrap()]);
        let crash = hatchzip(
            &args,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "100"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
            ],
        );
        assert!(aborted(&crash), "{}", text(&crash));
        let journal = || {
            serde_json::from_slice::<serde_json::Value>(&fs::read(&side_files(&first)[0]).unwrap())
                .unwrap()
        };
        let pending = journal();
        assert_eq!(pending["version"], 23);
        assert_eq!(pending["base_version"], 22);
        assert_eq!(pending["pending_base_version"], base);
        let crash = extract(&first, &out, &[("HATCHZIP_CRASH_AT", "settle")]);
        assert!(aborted(&crash), "{}", text(&crash));
        assert_eq!(journal()["version"], base);
        assert_eq!(fs::read(out.join("source")).unwrap(), b"mine");
        assert_ok(&extract(&first, &out, &[]));
        assert_eq!(fs::read(out.join("source")).unwrap(), b"mine");
        for name in ["source (2)", "hard", "copy"] {
            assert_eq!(fs::read(out.join(name)).unwrap(), data);
        }
        fs::write(out.join("hard"), b"edited").unwrap();
        assert_eq!(fs::read(out.join("source (2)")).unwrap(), b"edited");
        assert_eq!(fs::read(out.join("copy")).unwrap(), data);
        assert_eq!(first.exists(), keep);
        assert_eq!(second.exists(), keep);
        assert!(!out.join(".hatchzip-replaced").exists());
        assert!(!side_files(&first)[0].exists());
    }
}

#[test]
fn rar5_references_resume_across_volumes_and_after_the_last_commit() {
    let v = Version::Five;
    let data = noise(6000, 3);
    let entries = [
        entry("dir/source", data.clone()),
        link_entry(v, "hard", 4, b"dir/source"),
        link_entry(v, "copy", 5, b"dir/source"),
    ];
    for point in ["after-extract", "after-journal"] {
        for after in 0u32.. {
            let tmp = TempDir::new().unwrap();
            let archive = write_rar(tmp.path(), v, &entries, Some(2048), Naming::Part);
            let out = tmp.path().join("out");
            let run = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after.to_string()),
                ],
            );
            if run.status.success() {
                assert!(after > 0, "{point} never crashed");
                break;
            }
            assert!(aborted(&run), "{point}#{after}: {}", text(&run));
            assert!(!out.join("copy").exists());
            assert!(!out.join("hard").exists());
            assert_ok(&extract(&archive, &out, &[]));
            assert_consumed(&archive);
            assert!(volumes(tmp.path()).is_empty());
            for path in ["dir/source", "hard", "copy"] {
                assert_eq!(fs::read(out.join(path)).unwrap(), data);
            }
            fs::write(out.join("hard"), b"edited").unwrap();
            assert_eq!(fs::read(out.join("dir/source")).unwrap(), b"edited");
            assert_eq!(fs::read(out.join("copy")).unwrap(), data);
        }
    }
}

#[test]
fn rar5_references_require_an_earlier_regular_file() {
    let v = Version::Five;
    for kind in [4, 5] {
        for target in [
            "absent",
            "later",
            "folder",
            "sym",
            "sym/child",
            "hard",
            "copy",
            "../file",
            "/file",
            "C:/file",
        ] {
            let tmp = TempDir::new().unwrap();
            let entries = [
                entry("file", b"hello".to_vec()),
                Entry {
                    dir: true,
                    ..entry("folder", Vec::new())
                },
                link_entry(v, "sym", 1, b"file"),
                link_entry(v, "hard", 4, b"file"),
                link_entry(v, "copy", 5, b"file"),
                link_entry(v, "bad", kind, target.as_bytes()),
                entry("later", b"later".to_vec()),
            ];
            let archive = write_rar(tmp.path(), v, &entries, None, Naming::Old);
            refused_as_unsupported(&archive, tmp.path(), "'bad' refers");
        }
    }
    let tmp = TempDir::new().unwrap();
    let archive = with_link(tmp.path(), v, 3, b"game/a.txt");
    refused_as_unsupported(&archive, tmp.path(), "junction");
}

#[test]
fn rar5_references_to_encrypted_files_with_and_without_encrypted_names() {
    for set in ["rar5-refs-p", "rar5-refs-hp"] {
        let tmp = TempDir::new().unwrap();
        let archive = copy_set(set, tmp.path());
        let out = tmp.path().join("out");
        let crashed = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_PASSWORD", PW),
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
            ],
        );
        assert!(aborted(&crashed), "{set}: {}", text(&crashed));
        assert_ok(&extract_with(&archive, &out, Some(PW)));
        for name in ["a", "b"] {
            assert_eq!(
                fs::read(out.join(name)).unwrap(),
                b"hello from HatchZip\n".repeat(1000)
            );
        }
        for name in ["c", "d"] {
            assert_eq!(fs::read(out.join(name)).unwrap(), noise(4600, 3));
        }
        fs::write(out.join("b"), b"edited").unwrap();
        fs::write(out.join("d"), b"edited").unwrap();
        assert_eq!(fs::read(out.join("a")).unwrap(), b"edited");
        assert_eq!(fs::read(out.join("c")).unwrap(), noise(4600, 3));
        assert!(volumes(tmp.path()).is_empty());
        assert_consumed(&archive);
    }
}

#[test]
fn rar5_references_resume_after_a_failed_link_flush() {
    for kind in [4, 5] {
        let tmp = TempDir::new().unwrap();
        let archive = with_link(tmp.path(), Version::Five, kind, b"game/a.txt");
        let out = tmp.path().join("out");
        let run = extract(&archive, &out, &[("HATCHZIP_FAIL_LINK_FLUSH", "1")]);
        assert!(!run.status.success());
        assert!(
            stderr(&run).contains("simulated link flush failure"),
            "{}",
            text(&run)
        );
        assert_eq!(fs::read(out.join("game/link")).unwrap(), b"hello\n");
        assert_ok(&extract(&archive, &out, &[]));
        fs::write(out.join("game/a.txt"), b"edited").unwrap();
        assert_eq!(
            fs::read(out.join("game/link")).unwrap(),
            if kind == 4 { b"edited" } else { b"hello\n" }
        );
        assert_consumed(&archive);
    }
}

#[test]
fn rar5_references_never_use_a_damaged_target() {
    let tmp = TempDir::new().unwrap();
    let data = noise(4096, 3);
    let v = Version::Five;
    let entries = [
        entry("source", data.clone()),
        link_entry(v, "hard", 4, b"source"),
        link_entry(v, "copy", 5, b"source"),
    ];
    let archive = write_rar(tmp.path(), v, &entries, None, Naming::Old);
    let damaged = damage_stored(tmp.path(), &data, 100);
    let out = tmp.path().join("out");
    let run = skip_with(&archive, &out, &[], &[]);
    assert_eq!(run.status.code(), Some(SKIPPED), "{}", text(&run));
    assert!(
        text(&run).contains("copies of damaged files"),
        "{}",
        text(&run)
    );
    assert_eq!(fs::read(out.join("source.damaged")).unwrap(), damaged);
    for name in ["source", "hard", "copy"] {
        assert!(!out.join(name).exists());
    }
    assert_consumed(&archive);
}

/// RAR restore can close a volume, but cannot recreate a reference
/// header the run has already cut. The journal must survive for resume.
#[test]
fn rar5_restore_preserves_a_pending_reference_to_an_unextracted_file() {
    let tmp = TempDir::new().unwrap();
    let archive = with_link(tmp.path(), Version::Five, 5, b"game/a.txt");
    let out = tmp.path().join("out");
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "1"),
        ],
    );
    assert!(aborted(&crashed), "{}", text(&crashed));
    let before = snapshot_dir(tmp.path());
    let restore = hatchzip(
        &[
            "restore",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!restore.status.success());
    assert!(
        stderr(&restore).contains("RAR file reference"),
        "{}",
        text(&restore)
    );
    assert_unchanged(&before);
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("game/link")).unwrap(), b"hello\n");
    assert_consumed(&archive);
}

fn reference_set(dir: &Path, kind: u64, source_mode: u32) -> PathBuf {
    let mut source = entry("source", noise(4096, 3));
    source.unix = Some((source_mode, 1_500_000_000));
    let mut reference = link_entry(Version::Five, "reference", kind, b"source");
    reference.unix = Some((0o700, 1_600_000_000));
    write_rar(
        dir,
        Version::Five,
        &[entry("left", vec![1]), source, reference],
        None,
        Naming::Old,
    )
}

fn stop_after_source(archive: &Path, out: &Path, damaged: bool) {
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];
    let run = if damaged {
        skip_with(archive, out, &[], &env)
    } else {
        extract(archive, out, &env)
    };
    assert!(aborted(&run), "{}", text(&run));
    assert!(!out.join("reference").exists());
}

fn restore_reference(archive: &Path, out: &Path, env: &[(&str, &str)]) -> Output {
    hatchzip(
        &[
            "restore",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ],
        env,
    )
}

fn skipped_existing(option: &str, occupied: bool) {
    for kind in [4, 5] {
        let tmp = TempDir::new().unwrap();
        let archive = reference_set(tmp.path(), kind, 0o644);
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let name = out.join("reference");
        fs::write(&name, b"original").unwrap();
        let crash = hatchzip(
            &[
                "extract",
                archive.to_str().unwrap(),
                "-o",
                out.to_str().unwrap(),
                "-y",
                "--keep-free",
                "0",
                option,
            ],
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ],
        );
        assert!(aborted(&crash), "{}", text(&crash));
        assert!(!name.exists());
        fs::write(out.join("source"), b"edit").unwrap();
        if occupied {
            fs::write(&name, b"mine").unwrap();
        }
        let run = extract(&archive, &out, &[]);
        assert_ok(&run);
        if occupied {
            assert_eq!(fs::read(name).unwrap(), b"mine");
            assert_eq!(
                fs::read(out.join(".hatchzip-replaced/reference")).unwrap(),
                b"original"
            );
            assert!(
                stderr(&run).contains(".hatchzip-replaced"),
                "{}",
                text(&run)
            );
        } else {
            assert_eq!(fs::read(name).unwrap(), b"original");
        }
    }
}

#[test]
fn rar5_skipped_replace_returns_original() {
    for option in ["--replace", "--skip-existing", "--keep-both"] {
        skipped_existing(option, false);
    }
}

#[test]
fn rar5_skipped_existing_preserves_new_file_and_backup() {
    for option in ["--skip-existing", "--replace", "--keep-both"] {
        skipped_existing(option, true);
    }
}

#[test]
fn rar5_skipped_unpublished_copy_requires_verified_bytes() {
    let tmp = TempDir::new().unwrap();
    let archive = reference_set(tmp.path(), 5, 0o644);
    let out = tmp.path().join("out");
    let crash = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "merge-link-copy")]);
    assert!(aborted(&crash), "{}", text(&crash));
    let path = out.join("reference");
    fs::rename(out.join("reference.hatchzip-part"), &path).unwrap();
    fs::write(&path, vec![8; 4096]).unwrap();
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success(), "{}", text(&run));
    assert!(archive.exists());
    assert_eq!(fs::read(path).unwrap(), vec![8; 4096]);
}

#[test]
fn rar5_published_copy_keeps_edits() {
    let tmp = TempDir::new().unwrap();
    let archive = reference_set(tmp.path(), 5, 0o644);
    let out = tmp.path().join("out");
    let crash = extract(
        &archive,
        &out,
        &[("HATCHZIP_CRASH_AT", "after-final-links")],
    );
    assert!(aborted(&crash), "{}", text(&crash));
    let path = out.join("reference");
    fs::write(&path, vec![8; 4096]).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(path).unwrap(), vec![8; 4096]);
}

#[test]
fn rar5_skipped_copy_never_removes_a_replaced_part() {
    let tmp = TempDir::new().unwrap();
    let archive = reference_set(tmp.path(), 5, 0o644);
    let out = tmp.path().join("out");
    let crash = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "merge-link-copy")]);
    assert!(aborted(&crash), "{}", text(&crash));
    let part = out.join("reference.hatchzip-part");
    fs::rename(&part, tmp.path().join("saved")).unwrap();
    fs::write(&part, vec![8; 4096]).unwrap();
    fs::write(out.join("source"), b"edit").unwrap();
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success(), "{}", text(&run));
    assert_eq!(fs::read(&part).unwrap(), vec![8; 4096]);
    fs::remove_file(part).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
}

#[test]
fn rar5_skipped_warning_survives_folder_retry() {
    let tmp = TempDir::new().unwrap();
    let mut folder = entry("folder", vec![]);
    folder.dir = true;
    folder.unix = Some((0o755, 1_500_000_000));
    let archive = write_rar(
        tmp.path(),
        Version::Five,
        &[
            folder,
            entry("left", vec![1]),
            entry("source", noise(4096, 3)),
            link_entry(Version::Five, "reference", 5, b"source"),
        ],
        None,
        Naming::Old,
    );
    let out = tmp.path().join("out");
    stop_after_source(&archive, &out, false);
    fs::write(out.join("source"), b"edit").unwrap();
    let crash = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", "before-folders")]);
    assert!(aborted(&crash), "{}", text(&crash));
    let run = extract(&archive, &out, &[]);
    assert_ok(&run);
    assert!(
        stderr(&run).contains("reference") && stderr(&run).contains("changed"),
        "{}",
        text(&run)
    );
}

#[test]
fn rar5_skipped_restricted_copy_removes_owned_temporary_files() {
    for point in ["merge-link-copy", "merge-link-created"] {
        let tmp = TempDir::new().unwrap();
        let mut reference = link_entry(Version::Five, "reference", 5, b"source");
        reference.unix = Some((0o200, 1_500_000_000));
        let archive = write_rar(
            tmp.path(),
            Version::Five,
            &[entry("source", noise(4096, 3)), reference],
            None,
            Naming::Old,
        );
        let out = tmp.path().join("out");
        let crash = extract(&archive, &out, &[("HATCHZIP_CRASH_AT", point)]);
        assert!(aborted(&crash), "{}", text(&crash));
        fs::write(out.join("source"), b"edit").unwrap();
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1, "{point}");
        assert_eq!(fs::read(out.join("source")).unwrap(), b"edit");
    }
}

fn changed_reference_set(dir: &Path) -> PathBuf {
    write_rar(
        dir,
        Version::Five,
        &[
            entry("left", noise(25_000, 4)),
            entry("source", noise(4096, 3)),
            entry("empty", vec![]),
            link_entry(Version::Five, "hard_empty", 4, b"empty"),
            link_entry(Version::Five, "copies/copy_empty", 5, b"empty"),
            link_entry(Version::Five, "hard_source", 4, b"source"),
            link_entry(Version::Five, "copy_source", 5, b"source"),
        ],
        None,
        Naming::Old,
    )
}

#[test]
fn rar5_changed_target_skips_only_pending_references() {
    for restore in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = changed_reference_set(tmp.path());
        let out = tmp.path().join("out");
        let crash = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "5"),
            ],
        );
        assert!(aborted(&crash), "{}", text(&crash));
        assert!(!out.join("left").exists());
        assert!(out.join("source").exists());
        fs::write(out.join("empty"), b"my settings").unwrap();
        let run = if restore {
            restore_reference(&archive, &out, &[])
        } else {
            extract(&archive, &out, &[])
        };
        assert_ok(&run);
        for word in ["changed", "hard_empty", "copy_empty"] {
            assert!(stderr(&run).contains(word), "{}", text(&run));
        }
        assert!(!out.join("hard_empty").exists());
        assert!(!out.join("copies/copy_empty").exists());
        assert_eq!(fs::read(out.join("empty")).unwrap(), b"my settings");
        for name in ["hard_source", "copy_source"] {
            assert_eq!(fs::read(out.join(name)).unwrap(), noise(4096, 3));
        }
        if restore {
            assert_ok(&extract(&archive, &out, &[]));
        }
        assert_eq!(fs::read(out.join("left")).unwrap(), noise(25_000, 4));
        assert_consumed(&archive);
    }
}

#[test]
fn rar5_final_links_survive_an_edited_target() {
    for fallback in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = changed_reference_set(tmp.path());
        let out = tmp.path().join("out");
        let mut env = vec![("HATCHZIP_CRASH_AT", "after-final-links")];
        if fallback {
            env.push(("HATCHZIP_NO_HARD_LINKS", "1"));
        }
        let crash = extract(&archive, &out, &env);
        assert!(aborted(&crash), "{}", text(&crash));
        fs::write(out.join("source"), b"edited").unwrap();
        let hard = fs::read(out.join("hard_source")).unwrap();
        let run = extract(&archive, &out, &env[1..]);
        assert_ok(&run);
        assert!(!stderr(&run).contains("changed"), "{}", text(&run));
        assert_eq!(fs::read(out.join("source")).unwrap(), b"edited");
        assert_eq!(fs::read(out.join("hard_source")).unwrap(), hard);
        assert_eq!(fs::read(out.join("copy_source")).unwrap(), noise(4096, 3));
        assert_consumed(&archive);
    }
}

#[test]
fn rar5_same_length_edit_skips_a_pending_copy() {
    let tmp = TempDir::new().unwrap();
    let archive = reference_set(tmp.path(), 5, 0o644);
    let out = tmp.path().join("out");
    stop_after_source(&archive, &out, false);
    fs::write(out.join("source"), vec![7; 4096]).unwrap();
    let run = extract(&archive, &out, &[]);
    assert_ok(&run);
    assert!(stderr(&run).contains("reference"), "{}", text(&run));
    assert!(!out.join("reference").exists());
    assert_eq!(fs::read(out.join("left")).unwrap(), [1]);
    assert_consumed(&archive);
}

#[test]
fn rar5_restore_skips_references_to_damaged_sources() {
    for planted in [false, true] {
        let tmp = TempDir::new().unwrap();
        let archive = reference_set(tmp.path(), 5, 0o644);
        damage_stored(tmp.path(), &noise(4096, 3), 100);
        let out = tmp.path().join("out");
        stop_after_source(&archive, &out, true);
        if planted {
            fs::write(out.join("source"), b"unrelated").unwrap();
        }
        let run = restore_reference(&archive, &out, &[]);
        assert_ok(&run);
        assert!(
            text(&run).contains("copies of damaged files"),
            "{}",
            text(&run)
        );
        assert!(!out.join("reference").exists());
        if planted {
            assert_eq!(fs::read(out.join("source")).unwrap(), b"unrelated");
        }
    }
}

#[cfg(unix)]
#[test]
fn rar5_copy_keeps_its_own_mode_and_time() {
    use std::os::unix::fs::MetadataExt;
    for action in ["live", "resume", "restore"] {
        let tmp = TempDir::new().unwrap();
        let archive = reference_set(tmp.path(), 5, 0o644);
        let out = tmp.path().join("out");
        if action != "live" {
            stop_after_source(&archive, &out, false);
        }
        if action == "restore" {
            assert_ok(&restore_reference(&archive, &out, &[]));
        } else {
            assert_ok(&extract(&archive, &out, &[]));
        }
        let meta = fs::metadata(out.join("reference")).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o700, "{action}");
        assert_eq!(meta.mtime(), 1_600_000_000, "{action}");
        assert_eq!(
            fs::metadata(out.join("source")).unwrap().mode() & 0o777,
            0o644
        );
    }
}

#[cfg(unix)]
#[test]
fn rar5_unreadable_reference_source_is_refused_untouched() {
    for kind in [4, 5] {
        let tmp = TempDir::new().unwrap();
        let archive = reference_set(tmp.path(), kind, 0o200);
        refused_as_unsupported(&archive, tmp.path(), "owner read permission");
    }
}

#[cfg(unix)]
fn restricted_copies(dir: &Path) -> PathBuf {
    let mut source = entry("source", noise(4096, 3));
    source.unix = Some((0o644, 1_500_000_000));
    let mut other = entry("other", noise(512, 4));
    other.unix = Some((0o640, 1_500_000_000));
    let mut copy = link_entry(Version::Five, "reference", 5, b"source");
    copy.unix = Some((0o200, 1_600_000_000));
    let mut second = link_entry(Version::Five, "ref-other", 5, b"other");
    second.unix = Some((0, 1_600_000_000));
    write_rar(
        dir,
        Version::Five,
        &[entry("left", vec![1]), other, source, copy, second],
        None,
        Naming::Old,
    )
}

#[cfg(unix)]
fn check_restricted_copies(out: &Path) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for (name, mode, bytes) in [
        ("reference", 0o200, noise(4096, 3)),
        ("ref-other", 0, noise(512, 4)),
    ] {
        let path = out.join(name);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, mode);
        assert_eq!(meta.mtime(), 1_600_000_000);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[cfg(unix)]
#[test]
fn rar5_write_only_copies_resume_after_link_flush_failure() {
    let tmp = TempDir::new().unwrap();
    let archive = restricted_copies(tmp.path());
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_FAIL_LINK_FLUSH", "1")]);
    assert!(
        stderr(&run).contains("simulated link flush failure"),
        "{}",
        text(&run)
    );
    assert_ok(&extract(&archive, &out, &[]));
    check_restricted_copies(&out);
}

#[cfg(unix)]
#[test]
fn rar5_write_only_copies_resume_after_merge_link_copy() {
    let tmp = TempDir::new().unwrap();
    let archive = restricted_copies(tmp.path());
    let next = zip_of(tmp.path(), "next.zip", &sample_files());
    let out = tmp.path().join("out");
    let run = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            next.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "-y",
            "--keep-free",
            "0",
        ],
        &[("HATCHZIP_CRASH_AT", "merge-link-copy")],
    );
    assert!(aborted(&run), "{}", text(&run));
    let run = extract(
        &archive,
        &out,
        &[("HATCHZIP_CRASH_AT", "after-final-links")],
    );
    assert!(aborted(&run), "{}", text(&run));
    assert_ok(&extract(&archive, &out, &[]));
    check_restricted_copies(&out);
}

#[cfg(unix)]
#[test]
fn rar5_write_only_copies_resume_after_final_links() {
    let tmp = TempDir::new().unwrap();
    let archive = restricted_copies(tmp.path());
    let out = tmp.path().join("out");
    for _ in 0..2 {
        let run = extract(
            &archive,
            &out,
            &[("HATCHZIP_CRASH_AT", "after-final-links")],
        );
        assert!(aborted(&run), "{}", text(&run));
    }
    assert_ok(&extract(&archive, &out, &[]));
    check_restricted_copies(&out);
}

#[cfg(unix)]
#[test]
fn rar5_resume_refuses_an_identical_replacement_copy() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let tmp = TempDir::new().unwrap();
    let archive = restricted_copies(tmp.path());
    let out = tmp.path().join("out");
    let crash = extract(
        &archive,
        &out,
        &[("HATCHZIP_CRASH_AT", "after-final-links")],
    );
    assert!(aborted(&crash), "{}", text(&crash));

    let copy = out.join("ref-other");
    let saved = tmp.path().join("saved");
    fs::rename(&copy, &saved).unwrap();
    let bytes = noise(512, 4);
    fs::write(&copy, &bytes).unwrap();
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o644)).unwrap();
    set_mtime(&copy, 1_700_000_000);
    let before = fs::metadata(&copy).unwrap();
    assert_ne!(before.ino(), fs::metadata(&saved).unwrap().ino());
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success(), "{}", text(&run));
    assert!(
        text(&run).contains("a file of yours is already there"),
        "{}",
        text(&run)
    );
    let after = fs::metadata(&copy).unwrap();
    assert_eq!(after.ino(), before.ino());
    assert_eq!(after.mode(), before.mode());
    assert_eq!(after.mtime(), before.mtime());
    assert_eq!(fs::read(&copy).unwrap(), bytes);

    fs::rename(saved, copy).unwrap();
    assert_ok(&extract(&archive, &out, &[]));
    check_restricted_copies(&out);
}

#[test]
fn rar5_missing_copy_source_explains_how_to_resume() {
    let tmp = TempDir::new().unwrap();
    let archive = reference_set(tmp.path(), 5, 0o644);
    let out = tmp.path().join("out");
    stop_after_source(&archive, &out, false);
    fs::remove_file(out.join("source")).unwrap();
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success());
    assert!(
        text(&run).contains("Put back the original file"),
        "{}",
        text(&run)
    );
}

#[test]
fn rar5_restore_reports_hard_link_fallback() {
    let tmp = TempDir::new().unwrap();
    let archive = reference_set(tmp.path(), 4, 0o644);
    let out = tmp.path().join("out");
    stop_after_source(&archive, &out, false);
    let run = restore_reference(&archive, &out, &[("HATCHZIP_NO_HARD_LINKS", "1")]);
    assert_ok(&run);
    assert!(text(&run).contains("independent copies"), "{}", text(&run));
}

/// A link written here: in RAR 4 a Unix file holding its target, in RAR 5
/// a redirection record of `kind`.
fn link_entry(v: Version, name: &str, kind: u64, target: &[u8]) -> Entry {
    let data = match v {
        Version::Four => target.to_vec(),
        Version::Five => Vec::new(),
    };
    Entry {
        link: Some((kind, target.to_vec())),
        ..entry(name, data)
    }
}

fn with_link(dir: &Path, v: Version, kind: u64, target: &[u8]) -> PathBuf {
    let entries = [
        entry("game/a.txt", b"hello\n".to_vec()),
        link_entry(v, "game/link", kind, target),
    ];
    write_rar(dir, v, &entries, None, Naming::Old)
}

/// A target the link could not be made with at the end is refused when
/// the archive is opened, as tar's are, not once the archive bytes it came
/// from are gone. So is a Windows link to an absolute path.
#[test]
fn a_rar_link_that_cannot_be_made_is_refused_untouched() {
    let long = vec![b'a'; 70_000];
    let cases: [(Version, u64, &[u8], &str); 6] = [
        (Version::Four, 1, b"abc\0def", "NUL byte"),
        (Version::Four, 1, b"ab\xffc", "not valid UTF-8"),
        (Version::Five, 1, b"abc\0def", "NUL byte"),
        (Version::Five, 1, b"ab\xffc", "not valid UTF-8"),
        (Version::Five, 1, &long, "70000 bytes long"),
        (
            Version::Five,
            2,
            b"\\??\\C:\\x",
            "a Windows link to an absolute path",
        ),
    ];
    for (v, kind, target, says) in cases {
        let tmp = TempDir::new().unwrap();
        let archive = with_link(tmp.path(), v, kind, target);
        refused_as_unsupported(&archive, tmp.path(), says);
        if !says.starts_with("a Windows") {
            let out = extract(&archive, &tmp.path().join("out"), &[]);
            assert!(
                stderr(&out).contains("link' is a symbolic link that cannot be made"),
                "{}",
                stderr(&out)
            );
        }
    }
}

/// A Windows link (type 2) comes out with `/` for its `\`, and a RAR 4
/// link written here the same as one RAR made.
#[test]
fn a_windows_rar5_link_and_a_written_rar4_link_come_out() {
    for (v, kind, target) in [
        (Version::Five, 2, &b"..\\game\\a.txt"[..]),
        (Version::Four, 1, &b"../game/a.txt"[..]),
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = with_link(tmp.path(), v, kind, target);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        let link = out.join("game/link");
        let meta = fs::symlink_metadata(&link).unwrap();
        if meta.file_type().is_symlink() {
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("../game/a.txt"));
            assert_eq!(fs::read(&link).unwrap(), b"hello\n");
        } else {
            assert_eq!(fs::read(&link).unwrap(), b"../game/a.txt");
        }
        assert_consumed(&archive);
    }
}

/// A RAR 4 link whose target fails its CRC-32 is damage: the run stops on
/// it, and with --skip-damaged goes past it, leaving no link, as a damaged
/// tar link leaves none.
#[test]
fn a_rar4_link_that_fails_its_checksum_is_damage() {
    let build = |dir: &Path| {
        let archive = with_link(dir, Version::Four, 1, b"a.txt");
        let mut bytes = fs::read(&archive).unwrap();
        let at = bytes.windows(5).rposition(|w| w == b"a.txt").unwrap();
        bytes[at] = b'b';
        fs::write(&archive, bytes).unwrap();
        archive
    };
    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path());
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[]);
    assert!(!run.status.success(), "{}", text(&run));
    assert!(text(&run).contains("game/link"), "{}", text(&run));

    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path());
    let out = tmp.path().join("out");
    let run = skip_with(&archive, &out, &[], &[]);
    let said = text(&run);
    assert_eq!(run.status.code(), Some(SKIPPED), "{said}");
    assert!(said.contains("game/link"), "{said}");
    assert!(fs::symlink_metadata(out.join("game/link")).is_err());
    assert_eq!(fs::read(out.join("game/a.txt")).unwrap(), b"hello\n");
    assert_consumed(&archive);
}

/// One file running across every volume frees none of them until all of it
/// is out, so a disk with room for less than that file is refused, and the
/// refusal says why instead of only how much (#649).
#[test]
fn one_file_across_every_volume_says_why_it_needs_room_for_all_of_it() {
    let tmp = TempDir::new().unwrap();
    let archive = write_rar(
        tmp.path(),
        Version::Five,
        &[entry("disc.iso", noise(400_000, 7))],
        Some(64 * 1024),
        Naming::Part,
    );
    let parts = volumes(tmp.path()).len();
    assert!(parts > 2, "{parts}");
    let before = snapshot_dir(tmp.path());
    let a = archive.to_str().unwrap();
    let out = tmp.path().join("out");
    let o = out.to_str().unwrap();
    let tight = [("HATCHZIP_FREE", "200000")];
    let why = format!(
        "file split across {parts} parts. Parts can only be removed once that whole file is \
         out, so it needs room for all of it. Free "
    );

    let check = hatchzip(&["check", a, "-o", o, "--keep-free", "0"], &tight);
    let said = text(&check);
    assert!(!check.status.success(), "{said}");
    assert!(said.contains("This archive is one "), "{said}");
    assert!(said.contains(&why), "{said}");
    assert!(
        said.contains(" more, or extract it to another drive."),
        "{said}"
    );

    let run = extract(&archive, &out, &tight);
    let said = text(&run);
    assert!(!run.status.success(), "{said}");
    assert!(said.contains(&why), "{said}");
    assert_eq!(snapshot_dir(tmp.path()), before, "the archive was touched");

    // With room for the file, nothing is said of it.
    let roomy = text(&hatchzip(&["check", a, "-o", o, "--keep-free", "0"], &[]));
    assert!(!roomy.contains("Parts can only be removed"), "{roomy}");
}

/// The same file next to others is one file in the archive, not all of it.
#[test]
fn one_file_across_volumes_among_others_is_one_file_in_the_archive() {
    let tmp = TempDir::new().unwrap();
    let archive = write_rar(
        tmp.path(),
        Version::Four,
        &[
            entry("readme.txt", b"hello\n".to_vec()),
            entry("disc.iso", noise(400_000, 8)),
        ],
        Some(64 * 1024),
        Naming::Part,
    );
    let o = tmp.path().join("out");
    let check = hatchzip(
        &[
            "check",
            archive.to_str().unwrap(),
            "-o",
            o.to_str().unwrap(),
            "--keep-free",
            "0",
        ],
        &[("HATCHZIP_FREE", "200000")],
    );
    let said = text(&check);
    assert!(!check.status.success(), "{said}");
    assert!(
        said.contains("file in this archive is split across"),
        "{said}"
    );
    assert!(!said.contains("This archive is one"), "{said}");
}

/// A RAR 5 service header, which RAR keeps comments, recovery data and NTFS
/// streams in, with its data.
fn service5(name: &str, data: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    for v in [3, 2, data.len() as u64, 0, data.len() as u64, 0, 0, 1] {
        vint(v, &mut b);
    }
    vint(name.len() as u64, &mut b);
    b.extend(name.as_bytes());
    [block5(&b), data.to_vec()].concat()
}

/// The target of a RAR 5 link is in its header, so data under it is no
/// file's, whatever size the header gives.
#[cfg(unix)]
#[test]
fn cleanup_does_not_vouch_for_data_under_a_rar_link() {
    let hidden = noise(3_000, 4);
    let look = |kind: u64, size: u64, data: &[u8]| {
        let tmp = TempDir::new().unwrap();
        let text = entry("a.txt", b"text".to_vec());
        let archive = write_rar(tmp.path(), Version::Five, &[text], None, Naming::Old);
        let mut record = Vec::new();
        for v in [5, kind, 0, 5] {
            vint(v, &mut record);
        }
        record.extend(b"a.txt");
        let mut b = Vec::new();
        // A file header with an extra area and data, then no flags.
        for v in [2, 3, record.len() as u64 + 1, data.len() as u64, 0, size] {
            vint(v, &mut b);
        }
        let (attributes, host) = if kind == 1 { (0o120_777, 1) } else { (0x20, 0) };
        for v in [attributes, 0, host, 1] {
            vint(v, &mut b);
        }
        b.push(b'l');
        vint(record.len() as u64, &mut b);
        b.extend(record);
        let link = [block5(&b), data.to_vec()].concat();
        let mut bytes = fs::read(&archive).unwrap();
        let end = bytes.len() - 8;
        bytes.splice(end..end, link);
        fs::write(&archive, bytes).unwrap();
        set_mtime(&archive, 1_700_000_000);
        fs::write(tmp.path().join("a.txt"), b"text").unwrap();
        if matches!(kind, 4 | 5) {
            fs::write(tmp.path().join("l"), b"text").unwrap();
        } else {
            std::os::unix::fs::symlink("a.txt", tmp.path().join("l")).unwrap();
        }
        cleanup_verdict(tmp.path())
    };
    let mut cases = Vec::new();
    for (kind, name) in [(1, "Unix link"), (2, "Windows link")] {
        cases.push((format!("{name}, no data"), look(kind, 0, b""), "identical"));
        for size in [0, 3_000] {
            let what = format!("{name}, 3,000 bytes, size field {size}");
            cases.push((what, look(kind, size, &hidden), "unlisted"));
        }
    }
    for (kind, name) in [(4, "hard link"), (5, "file copy")] {
        cases.push((format!("{name}, no data"), look(kind, 4, b""), "identical"));
    }
    // Junctions and references carrying packed data are refused at open.
    for (kind, name) in [(3, "junction"), (4, "hard link"), (5, "file copy")] {
        for size in [0, 3_000] {
            let what = format!("{name}, 3,000 bytes, size field {size}");
            cases.push((what, look(kind, size, &hidden), "unreadable"));
        }
    }
    assert_verdicts(&cases);
}

/// What a RAR holds besides its files is told apart by what it is: a
/// recovery record adds nothing, an NTFS stream or data after the end does.
#[test]
fn cleanup_does_not_vouch_for_what_a_rar_holds_besides_its_files() {
    let data = noise(5_000, 3);
    let look = |v: Version, change: &dyn Fn(&mut Vec<u8>)| {
        let tmp = TempDir::new().unwrap();
        let archive = write_rar(
            tmp.path(),
            v,
            &[entry("a.pak", data.clone())],
            None,
            Naming::Old,
        );
        let mut bytes = fs::read(&archive).unwrap();
        change(&mut bytes);
        fs::write(&archive, bytes).unwrap();
        set_mtime(&archive, 1_700_000_000);
        fs::write(tmp.path().join("a.pak"), &data).unwrap();
        let out = hatchzip(&["cleanup", tmp.path().to_str().unwrap(), "--json"], &[]);
        assert_ok(&out);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["archives"][0].clone()
    };
    let before_end = |bytes: &mut Vec<u8>, more: &[u8]| {
        let end = bytes.len() - 8;
        assert_eq!(bytes[end + 4..end + 6], [3, 5], "the end header");
        bytes.splice(end..end, more.iter().copied());
    };
    let hidden = noise(2_000, 4);
    for v in [Version::Five, Version::Four] {
        assert_eq!(look(v, &|_| {})["status"], "identical");
        let after = look(v, &|b| b.extend(&hidden));
        assert_eq!(after["reason"], "unlisted", "{after}");
    }
    let five = |more: &[u8]| look(Version::Five, &|b| before_end(b, more));
    assert_eq!(five(&service5("RR", &hidden))["status"], "identical");
    let stream = five(&service5("STM", &hidden));
    assert_eq!(stream["reason"], "unlisted", "{stream}");
    let unknown = [block5(&[9, 2, 0xD0, 0x0F]), hidden.clone()].concat();
    let unknown = five(&unknown);
    assert_eq!(unknown["reason"], "unlisted", "{unknown}");
}

#[test]
fn rar5_settlement_preserves_edits_to_references() {
    for choice in ["--skip-existing", "--keep-both"] {
        let tmp = TempDir::new().unwrap();
        let v = Version::Five;
        let entries = [
            entry("source", b"archive".to_vec()),
            link_entry(v, "hard", 4, b"source"),
            link_entry(v, "copy", 5, b"source"),
        ];
        let archive = write_rar(tmp.path(), v, &entries, None, Naming::Old);
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        for name in ["source", "copy"] {
            fs::write(out.join(name), b"mine").unwrap();
        }
        let args = [
            "extract",
            choice,
            "--yes",
            "--keep-free",
            "0",
            "-o",
            out.to_str().unwrap(),
            archive.to_str().unwrap(),
        ];
        let stopped = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "before-settle")]);
        assert!(aborted(&stopped));
        let copy = out.join("copy");
        fs::write(&copy, b"changed").unwrap();
        if choice == "--skip-existing" {
            let refused = hatchzip(&args, &[]);
            assert_eq!(fs::read(&copy).unwrap(), b"changed");
            assert!(!refused.status.success());
            fs::rename(&copy, tmp.path().join("rescued")).unwrap();
        }
        for _ in 0..2 {
            if !out.join(".hatchzip-replaced/source").exists()
                && !out.join(".hatchzip-replaced/copy").exists()
            {
                break;
            }
            let crash = hatchzip(&args, &[("HATCHZIP_CRASH_AT", "settle")]);
            assert!(aborted(&crash), "{}", text(&crash));
        }
        assert_ok(&hatchzip(&args, &[]));
        assert_eq!(fs::read(out.join("source")).unwrap(), b"mine");
        assert_eq!(fs::read(out.join("copy")).unwrap(), b"mine");
        assert_eq!(fs::read(out.join("hard")).unwrap(), b"archive");
        if choice == "--keep-both" {
            assert_eq!(fs::read(out.join("source (2)")).unwrap(), b"archive");
            assert_eq!(fs::read(out.join("copy (2)")).unwrap(), b"changed");
        }
        assert_consumed(&archive);
    }
}

#[test]
fn mixed_case_rar5_in_place_crash_and_resume() {
    let renames = [
        ("set.part1.rar", "set.part1.rar"),
        ("set.part2.rar", "set.PART2.RAR"),
        ("set.part3.rar", "set.part3.rar"),
        ("set.part4.rar", "set.Part4.Rar"),
        ("set.part5.rar", "set.part5.rar"),
        ("set.part6.rar", "set.PART6.RAR"),
        ("set.part7.rar", "set.part7.rar"),
    ];
    for resume_pick in ["set.PART2.RAR", "set.part1.rar"] {
        let tmp = TempDir::new().unwrap();
        let d = tmp.path();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5");
        for (orig, renamed) in renames {
            fs::copy(src.join(orig), d.join(renamed)).unwrap();
        }
        let first = d.join("set.part1.rar");
        let picked = d.join(resume_pick);
        let out = d.join("out");
        let crashed = extract(
            &picked,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", "0"),
            ],
        );
        assert!(
            aborted(&crashed),
            "{resume_pick}: {}",
            String::from_utf8_lossy(&crashed.stderr)
        );
        let [journal, _] = side_files(&first);
        assert!(
            journal.exists(),
            "{resume_pick}: missing journal on first volume"
        );
        assert_ok(&extract(&picked, &out, &[]));
        assert_tree(&out, &sample());
        assert_consumed(&first);
        assert!(volumes(d).is_empty(), "{resume_pick}: volumes left behind");
    }

    // Also exercise solid RAR 5 crash-and-resume with mixed-case volume names (uses rar/solid.rs).
    let solid_renames = [
        ("set.part1.rar", "set.part1.rar"),
        ("set.part2.rar", "set.PART2.RAR"),
        ("set.part3.rar", "set.part3.rar"),
        ("set.part4.rar", "set.Part4.Rar"),
    ];
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar/rar5-solid-set");
    for (orig, renamed) in solid_renames {
        fs::copy(src.join(orig), d.join(renamed)).unwrap();
    }
    let first = d.join("set.part1.rar");
    let picked = d.join("set.PART2.RAR");
    let out = d.join("out");
    let crashed = extract(
        &picked,
        &out,
        &[
            ("HATCHZIP_STREAM_STEP", "40000"),
            ("HATCHZIP_CRASH_AT", "stream-after-journal"),
            ("HATCHZIP_CRASH_AFTER", "0"),
        ],
    );
    assert!(
        aborted(&crashed),
        "solid mixed-case crash: {}",
        String::from_utf8_lossy(&crashed.stderr)
    );
    assert_ok(&extract(
        &picked,
        &out,
        &[("HATCHZIP_STREAM_STEP", "40000")],
    ));
    assert_tree(&out, &solid());
    assert_consumed(&first);
    assert!(
        volumes(d).is_empty(),
        "solid mixed-case volumes left behind"
    );
}
