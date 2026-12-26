//! `extract --salvage`: ZIPs cut short or damaged here at chosen offsets,
//! read entry by entry from the front. Every entry that is all there and
//! matches its CRC-32 comes out byte for byte, the rest are listed, and the
//! archive is never changed.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, UNIX_EPOCH};

use common::*;
use tempfile::TempDir;
use zip::unstable::write::FileOptionsExt;
use zip::write::{FullFileOptions, SimpleFileOptions, ZipWriter};
use zip::{AesMode, CompressionMethod, ZipArchive};

/// The status of a salvage that lost entries or ended before the index.
const INCOMPLETE: i32 = 6;

/// The list such a run leaves in the output folder.
const LIST: &str = "hatchzip-damaged-entries.txt";

const STORED: CompressionMethod = CompressionMethod::Stored;
const DEFLATED: CompressionMethod = CompressionMethod::Deflated;
const BZIP2: CompressionMethod = CompressionMethod::Bzip2;
const ZSTD: CompressionMethod = CompressionMethod::Zstd;

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .replace('\\', "/")
}

fn salvage(archive: &Path, out: &Path) -> Output {
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--salvage"],
        &[],
    )
}

/// A file's length and a hash of its bytes, so a mismatch prints short.
#[derive(Debug, PartialEq, Eq)]
struct Digest(usize, u64);

fn digest(bytes: &[u8]) -> Digest {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    Digest(bytes.len(), hash)
}

/// Every file under `dir`, relative with `/`, and its digest.
fn files_in(dir: &Path) -> BTreeMap<String, Digest> {
    fn walk(root: &Path, dir: &Path, all: &mut BTreeMap<String, Digest>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, all);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy();
                all.insert(rel.replace('\\', "/"), digest(&fs::read(&p).unwrap()));
            }
        }
    }
    let mut all = BTreeMap::new();
    if dir.exists() {
        walk(dir, dir, &mut all);
    }
    all
}

/// One entry to write: name, data, method, and whether it is ZIP64.
struct Entry {
    name: &'static str,
    data: Vec<u8>,
    method: CompressionMethod,
    zip64: bool,
}

fn entry(name: &'static str, data: Vec<u8>, method: CompressionMethod) -> Entry {
    Entry {
        name,
        data,
        method,
        zip64: false,
    }
}

fn sample() -> Vec<Entry> {
    vec![
        entry("a/one.bin", noise(200_000, 1), STORED),
        entry("a/two.txt", b"two ".repeat(40_000), DEFLATED),
        entry("dir/", Vec::new(), STORED),
        entry("three.bin", noise(100_000, 3), DEFLATED),
        entry("four.txt", b"four".to_vec(), STORED),
    ]
}

/// The archive's bytes. `stream` writes it with data descriptors, as a
/// writer that cannot seek back does.
fn zip_bytes(entries: &[Entry], stream: bool) -> Vec<u8> {
    fn add<W: Write + std::io::Seek>(w: &mut ZipWriter<W>, entries: &[Entry]) {
        for e in entries {
            let opts = SimpleFileOptions::default()
                .compression_method(e.method)
                .large_file(e.zip64);
            if e.name.ends_with('/') {
                w.add_directory(e.name, opts).unwrap();
            } else {
                w.start_file(e.name, opts).unwrap();
                w.write_all(&e.data).unwrap();
            }
        }
    }
    if stream {
        let mut w = ZipWriter::new_stream(Vec::new());
        add(&mut w, entries);
        w.finish().unwrap().into_inner()
    } else {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        add(&mut w, entries);
        w.finish().unwrap().into_inner()
    }
}

/// Where each entry starts and where the next one does, by name, and where
/// the central directory starts.
fn layout(bytes: &[u8]) -> (Vec<(String, u64, u64)>, u64) {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let cd = zip.central_directory_start();
    let mut starts: Vec<(String, u64)> = (0..zip.len())
        .map(|i| {
            let f = zip.by_index_raw(i).unwrap();
            (f.name().unwrap().to_string(), f.header_start())
        })
        .collect();
    starts.sort_by_key(|s| s.1);
    let ends: Vec<u64> = starts.iter().skip(1).map(|s| s.1).chain([cd]).collect();
    let spans = starts
        .into_iter()
        .zip(ends)
        .map(|((n, s), e)| (n, s, e))
        .collect();
    (spans, cd)
}

fn data_start(bytes: &[u8], name: &str) -> u64 {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
    zip.by_name(name).unwrap().data_start().unwrap()
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

/// Salvages `bytes` and checks what every salvage must: the archive is
/// byte for byte as it was, nothing half-written is left, and the status
/// and the list agree with what was lost.
fn run(tmp: &Path, name: &str, bytes: &[u8]) -> (Output, PathBuf) {
    let archive = write(tmp, name, bytes);
    let out = tmp.join(format!("{name}-out"));
    let o = salvage(&archive, &out);
    assert_eq!(fs::read(&archive).unwrap(), bytes, "the archive changed");
    let left = files_in(&out);
    assert!(
        left.keys().all(|k| !k.ends_with(".hatchzip-part")),
        "{:?}",
        left.keys()
    );
    match o.status.code() {
        Some(0) => assert!(!out.join(LIST).exists(), "{}", text(&o)),
        Some(INCOMPLETE) => assert!(out.join(LIST).exists(), "{}", text(&o)),
        _ => panic!("salvage failed\n{}", text(&o)),
    }
    assert!(
        text(&o).contains("The archive was not modified."),
        "{}",
        text(&o)
    );
    (o, out)
}

/// The files of `entries` whose names are in `names`.
fn expected(entries: &[Entry], names: &[&str]) -> BTreeMap<String, Digest> {
    entries
        .iter()
        .filter(|e| !e.name.ends_with('/') && names.contains(&e.name))
        .map(|e| (e.name.to_string(), digest(&e.data)))
        .collect()
}

fn without_list(mut files: BTreeMap<String, Digest>) -> BTreeMap<String, Digest> {
    files.remove(LIST);
    files
}

#[test]
fn bzip2_is_recovered_alongside_stored_and_deflated_entries() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        entry("first", b"stored".to_vec(), STORED),
        entry("large", b"bzip2 ".repeat(400_000), BZIP2),
        entry("empty", Vec::new(), BZIP2),
        entry("last", b"deflated".to_vec(), DEFLATED),
    ];
    let full = zip_bytes(&entries, false);
    let (o, out) = run(tmp.path(), "mixed.zip", &full);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    for e in entries {
        assert_eq!(fs::read(out.join(e.name)).unwrap(), e.data, "{}", e.name);
    }
}

#[test]
fn bzip2_stops_at_the_descriptor_with_or_without_its_signature() {
    let tmp = TempDir::new().unwrap();
    for zip64 in [false, true] {
        let entries = [
            Entry {
                zip64,
                ..entry("first", b"descriptor ".repeat(5000), BZIP2)
            },
            entry("next", b"still here".to_vec(), STORED),
        ];
        let full = zip_bytes(&entries, true);
        let (spans, cd) = layout(&full);
        assert_ne!(full[6] & 8, 0);
        if !zip64 {
            assert_eq!(&full[18..26], &[0; 8]);
        }
        let descriptor = spans[1].1 as usize - if zip64 { 24 } else { 16 };
        assert_eq!(&full[descriptor..descriptor + 4], b"PK\x07\x08");
        let mut bytes = full[..cd as usize].to_vec();
        for signed in [true, false] {
            if !signed {
                bytes.drain(descriptor..descriptor + 4);
            }
            let name = format!("descriptor-{zip64}-{signed}.zip");
            let (o, out) = run(tmp.path(), &name, &bytes);
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
            assert_eq!(
                without_list(files_in(&out)),
                expected(&entries, &["first", "next"]),
                "{}",
                text(&o)
            );
        }
    }
}

#[test]
fn damaged_bzip2_entries_leave_no_output_and_the_scan_continues() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        entry("bad", b"damaged ".repeat(2000), BZIP2),
        entry("next", b"intact".to_vec(), BZIP2),
    ];
    for stream in [false, true] {
        let full = zip_bytes(&entries, stream);
        let (spans, cd) = layout(&full);
        let start = data_start(&full, "bad") as usize;
        let end = spans[1].1 as usize;
        let crc = if stream { end - 12 } else { 14 };
        // In both layouts, the uncompressed size follows the CRC and compressed size.
        for (at, reason) in [
            (start, "does not decode"),
            (crc, "does not match its CRC-32"),
            (crc + 8, "does not match its CRC-32"),
        ] {
            let mut bytes = full[..cd as usize].to_vec();
            bytes[at] ^= 1;
            let (o, out) = run(tmp.path(), &format!("bad-{stream}-{at}.zip"), &bytes);
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
            assert_eq!(without_list(files_in(&out)), expected(&entries, &["next"]));
            assert!(text(&o).contains(reason), "{}", text(&o));
        }

        // Cut the stream after it has produced output, just before its end.
        let cut = end - if stream { 17 } else { 1 };
        let (o, out) = run(tmp.path(), &format!("cut-{stream}.zip"), &full[..cut]);
        assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
        assert!(without_list(files_in(&out)).is_empty());
        assert!(
            text(&o).contains("the archive ends inside it"),
            "{}",
            text(&o)
        );
    }
}

#[test]
fn a_zero_length_bzip2_payload_is_missing_its_stream() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        entry("missing", Vec::new(), STORED),
        entry("next", b"intact".to_vec(), STORED),
    ];
    let mut bytes = zip_bytes(&entries, false);
    let (_, cd) = layout(&bytes);
    // An empty Bzip2 stream still has a header and an end marker.
    bytes[8..10].copy_from_slice(&12u16.to_le_bytes());
    let (o, out) = run(tmp.path(), "missing.zip", &bytes[..cd as usize]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(without_list(files_in(&out)), expected(&entries, &["next"]));
    assert!(text(&o).contains("does not decode"), "{}", text(&o));
}

#[test]
fn zstandard_is_recovered_alongside_other_methods() {
    let tmp = TempDir::new().unwrap();
    let entries = [
        entry("stored", b"stored".to_vec(), STORED),
        entry("empty", Vec::new(), ZSTD),
        entry("deflate", b"deflate".to_vec(), DEFLATED),
        entry("small", b"small".to_vec(), ZSTD),
        entry("large", noise(2_200_000, 93), ZSTD),
        entry("last", b"last".to_vec(), BZIP2),
    ];
    let full = zip_bytes(&entries, false);
    let (o, out) = run(tmp.path(), "mixed.zip", &full);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    for e in entries {
        assert_eq!(fs::read(out.join(e.name)).unwrap(), e.data, "{}", e.name);
    }
}

#[test]
fn zstandard_frames_end_at_the_descriptor_or_declared_size() {
    let tmp = TempDir::new().unwrap();
    let first = zstd::encode_all(&b"one"[..], 1).unwrap();
    let second = zstd::encode_all(&b"two"[..], 1).unwrap();
    let low = skippable(0x184D_2A50, b"metadata");
    let high = skippable(0x184D_2A5F, b"");
    let cases = [
        ("single", first.clone(), &b"one"[..]),
        (
            "multi",
            [first.as_slice(), &second].concat(),
            &b"onetwo"[..],
        ),
        (
            "skips",
            [&low, &first, &high, &second, &low]
                .map(Vec::as_slice)
                .concat(),
            &b"onetwo"[..],
        ),
        ("only-skip", low, &b""[..]),
    ];
    for (name, frames, data) in cases {
        for (stream, zip64, signed) in [
            (false, false, false),
            (true, false, true),
            (true, false, false),
            (true, true, true),
            (true, true, false),
        ] {
            let mut bytes = zstd_entry(&frames, data, stream, zip64);
            if stream && !signed {
                let at = bytes.len() - if zip64 { 24 } else { 16 };
                assert_eq!(&bytes[at..at + 4], b"PK\x07\x08");
                bytes.drain(at..at + 4);
            }
            append_next(&mut bytes);
            let file = format!("{name}-{stream}-{zip64}-{signed}.zip");
            let (o, out) = run(tmp.path(), &file, &bytes);
            // Only the index is missing.
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
            assert!(!text(&o).contains("could not be salvaged"), "{}", text(&o));
            assert_eq!(fs::read(out.join("first")).unwrap(), data);
            assert_eq!(fs::read(out.join("next")).unwrap(), b"intact");
        }
    }
}

fn skippable(magic: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = magic.to_le_bytes().to_vec();
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

/// Keep the ZIP writer's local header and optional descriptor, replacing
/// the single frame with the exact sequence under test.
fn zstd_entry(frames: &[u8], data: &[u8], stream: bool, zip64: bool) -> Vec<u8> {
    let entry = Entry {
        zip64,
        ..entry("first", data.to_vec(), ZSTD)
    };
    let full = zip_bytes(&[entry], stream);
    let (_, cd) = layout(&full);
    let mut bytes = full[..data_start(&full, "first") as usize].to_vec();
    bytes.extend_from_slice(frames);
    if stream {
        assert_ne!(bytes[6] & 8, 0);
        if !zip64 {
            assert_eq!(&bytes[18..26], &[0; 8]);
        }
        let len = if zip64 { 24 } else { 16 };
        let mut descriptor = full[cd as usize - len..cd as usize].to_vec();
        assert_eq!(&descriptor[..4], b"PK\x07\x08");
        descriptor[8..12].copy_from_slice(&(frames.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&descriptor);
    } else {
        bytes[18..22].copy_from_slice(&(frames.len() as u32).to_le_bytes());
    }
    bytes
}

fn append_next(bytes: &mut Vec<u8>) {
    let next = zip_bytes(&[entry("next", b"intact".to_vec(), STORED)], false);
    let (_, cd) = layout(&next);
    bytes.extend_from_slice(&next[..cd as usize]);
}

#[test]
fn damaged_zstandard_entries_do_not_hide_the_next_file() {
    let tmp = TempDir::new().unwrap();
    let frame = zstd::encode_all(&b"data"[..], 1).unwrap();
    let mut bad_crc = zstd_entry(&frame, b"data", true, false);
    let crc = bad_crc.len() - 12;
    bad_crc[crc] ^= 1;
    let mut trailing = frame.clone();
    trailing.push(0);
    let mut short_skip = skippable(0x184D_2A50, b"short");
    short_skip[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut large_window = frame.clone();
    // A second frame requesting a 1 GiB window.
    large_window.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD, 0, 0xA0, 1, 0, 0]);
    for (name, mut bytes) in [
        ("crc", bad_crc),
        ("window", zstd_entry(&large_window, b"data", false, false)),
        ("junk", zstd_entry(&trailing, b"data", false, false)),
        ("missing", zstd_entry(&[], b"", false, false)),
        ("short-skip", zstd_entry(&short_skip, b"", false, false)),
        ("corrupt", zstd_entry(b"not a frame", b"data", true, false)),
        (
            "short",
            zstd_entry(&frame[..frame.len() - 1], b"data", false, false),
        ),
    ] {
        append_next(&mut bytes);
        let (o, out) = run(tmp.path(), &format!("{name}.zip"), &bytes);
        assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
        assert_eq!(
            without_list(files_in(&out)),
            BTreeMap::from([("next".into(), digest(b"intact"))])
        );
        let reason = if name == "crc" {
            "does not match its CRC-32"
        } else {
            "does not decode"
        };
        assert!(text(&o).contains(reason), "{name}\n{}", text(&o));
    }
}

#[test]
fn truncated_zstandard_and_skippable_frames_leave_no_partial_file() {
    let tmp = TempDir::new().unwrap();
    let frame = zstd::encode_all(&b"data"[..], 1).unwrap();
    let mut frames = frame.clone();
    frames.extend_from_slice(&0x184D_2A5Fu32.to_le_bytes());
    frames.extend_from_slice(&u32::MAX.to_le_bytes());
    frames.extend_from_slice(b"payload");
    for stream in [false, true] {
        let full = zstd_entry(&frames, b"data", stream, false);
        let start = full.len() - frames.len() - if stream { 16 } else { 0 };
        // Every cut precedes the declared end, even with sizes in the header.
        for len in [frame.len() - 1, frame.len() + 6, frames.len() - 1] {
            let name = format!("cut-{stream}-{len}.zip");
            let (o, out) = run(tmp.path(), &name, &full[..start + len]);
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
            assert!(without_list(files_in(&out)).is_empty());
            assert!(
                text(&o).contains("the archive ends inside it"),
                "{}",
                text(&o)
            );
        }
    }
}

#[test]
fn a_cut_archive_gives_every_entry_before_the_cut() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    let full = zip_bytes(&entries, false);
    let (spans, cd) = layout(&full);
    let span = |n: &str| spans.iter().find(|s| s.0 == n).unwrap().clone();
    let len = full.len() as u64;
    let cuts = [
        ("inside a header", span("a/one.bin").1 + 10),
        ("inside stored data", span("a/one.bin").1 + 1_000),
        ("inside deflated data", span("three.bin").1 + 500),
        ("at the end of an entry", span("three.bin").2),
        ("right after the last entry", cd),
        ("inside the central directory", cd + 30),
        ("inside the end record", len - 5),
        ("nowhere", len),
    ];
    for (i, (what, cut)) in cuts.into_iter().enumerate() {
        let bytes = &full[..cut as usize];
        let (o, out) = run(tmp.path(), &format!("cut{i}.zip"), bytes);
        let whole: Vec<&str> = spans
            .iter()
            .filter(|s| s.2 <= cut)
            .map(|s| s.0.as_str())
            .collect();
        assert_eq!(
            without_list(files_in(&out)),
            expected(&entries, &whole),
            "{what}\n{}",
            text(&o)
        );
        if whole.contains(&"dir/") {
            assert!(out.join("dir").is_dir(), "{what}");
        }
        let crossing = spans.iter().find(|s| s.1 < cut && cut < s.2);
        if let Some((_, start, _)) = crossing {
            let list = fs::read_to_string(out.join(LIST)).unwrap();
            assert!(
                list.contains(&format!("(at byte {start})")),
                "{what}: {list}"
            );
            assert!(
                list.contains("the archive ends inside it"),
                "{what}: {list}"
            );
        }
        let index_there = cut >= cd + 4;
        assert_eq!(
            o.status.code(),
            Some(if index_there { 0 } else { INCOMPLETE }),
            "{what}\n{}",
            text(&o)
        );
        if !index_there {
            assert!(
                text(&o).contains("without its index"),
                "{what}\n{}",
                text(&o)
            );
        }
    }
}

/// A stored entry whose data holds a data descriptor's signature, which
/// salvage must not take for the end of the entry.
fn with_false_signature() -> Vec<u8> {
    let mut data = noise(50_000, 7);
    data[20_000..20_016].copy_from_slice(b"PK\x07\x08\0\0\0\0\x20\x4e\0\0\x20\x4e\0\0");
    data
}

#[test]
fn data_descriptors_are_found_and_checked() {
    let tmp = TempDir::new().unwrap();
    let mut entries = vec![
        entry("stored.bin", with_false_signature(), STORED),
        entry("deflated.txt", b"descriptor ".repeat(20_000), DEFLATED),
        entry("noise.bin", noise(80_000, 9), DEFLATED),
        entry("empty.txt", Vec::new(), STORED),
        entry("last.txt", b"last".to_vec(), STORED),
    ];
    entries.push(Entry {
        zip64: true,
        ..entry("wide.bin", noise(30_000, 11), STORED)
    });
    entries.push(Entry {
        zip64: true,
        ..entry("wide.txt", b"wide ".repeat(10_000), DEFLATED)
    });
    let full = zip_bytes(&entries, true);
    let (spans, cd) = layout(&full);
    // Every local header says its sizes come after the data, so this tests
    // what it claims to.
    for (name, start, _) in &spans {
        let flags = u16::from_le_bytes([full[*start as usize + 6], full[*start as usize + 7]]);
        assert_ne!(flags & 8, 0, "{name} has no data descriptor");
        let at = *start as usize;
        let le = |o: usize| usize::from(u16::from_le_bytes([full[at + o], full[at + o + 1]]));
        let mut extra = &full[at + 30 + le(26)..at + 30 + le(26) + le(28)];
        let mut zip64 = false;
        while extra.len() >= 4 {
            zip64 |= extra[..2] == [1, 0];
            extra = &extra[4 + usize::from(u16::from_le_bytes([extra[2], extra[3]]))..];
        }
        assert_eq!(zip64, name.starts_with("wide"), "{name}");
    }
    let names: Vec<&str> = entries.iter().map(|e| e.name).collect();

    let (o, out) = run(tmp.path(), "streamed.zip", &full[..cd as usize]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(
        without_list(files_in(&out)),
        expected(&entries, &names),
        "{}",
        text(&o)
    );

    let (o, out) = run(tmp.path(), "whole.zip", &full);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert_eq!(files_in(&out), expected(&entries, &names));

    // Cut inside each entry's data and inside its descriptor.
    for (i, (name, start, end)) in spans.iter().enumerate() {
        for cut in [data_start(&full, name) + 3, end - 2] {
            if cut <= *start || cut >= *end {
                continue;
            }
            let (o, out) = run(
                tmp.path(),
                &format!("s{i}-{cut}.zip"),
                &full[..cut as usize],
            );
            let before: Vec<&str> = spans[..i].iter().map(|s| s.0.as_str()).collect();
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
            assert_eq!(
                without_list(files_in(&out)),
                expected(&entries, &before),
                "cut at {cut} in {name}\n{}",
                text(&o)
            );
            let list = fs::read_to_string(out.join(LIST)).unwrap();
            assert!(list.contains(name.as_str()), "{list}");
            if name != "stored.bin" {
                assert!(
                    list.contains("the archive ends inside it"),
                    "cut at {cut} in {name}\n{list}"
                );
                assert!(!list.contains("CRC-32"), "cut at {cut} in {name}\n{list}");
                assert!(
                    !list.contains("(damaged bytes)"),
                    "cut at {cut} in {name}\n{list}"
                );
            }
        }
    }
}

/// Flips one byte of `name`'s data.
fn damage_data(bytes: &mut [u8], name: &str) {
    let at = data_start(bytes, name) as usize + 100;
    bytes[at] ^= 0x55;
}

#[test]
fn a_damaged_entry_in_the_middle_does_not_stop_the_ones_after_it() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    let names: Vec<&str> = entries.iter().map(|e| e.name).collect();
    let others =
        |lost: &str| -> Vec<&str> { names.iter().copied().filter(|n| *n != lost).collect() };
    for stream in [false, true] {
        let full = zip_bytes(&entries, stream);
        let (spans, cd) = layout(&full);
        for lost in ["a/one.bin", "three.bin"] {
            let mut bytes = full.clone();
            damage_data(&mut bytes, lost);
            // Without the index, too, so nothing can come from it.
            for len in [bytes.len(), cd as usize] {
                let name = format!("damaged-{stream}-{}-{len}.zip", lost.replace('/', "_"));
                let (o, out) = run(tmp.path(), &name, &bytes[..len]);
                assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
                assert_eq!(
                    without_list(files_in(&out)),
                    expected(&entries, &others(lost)),
                    "{name}\n{}",
                    text(&o)
                );
                let list = fs::read_to_string(out.join(LIST)).unwrap();
                assert!(list.contains(lost), "{list}");
            }
        }

        // A header whose signature is gone: the entry has no name to list,
        // its bytes are, and the scan finds the next header.
        let mut bytes = full.clone();
        let two = spans.iter().find(|s| s.0 == "a/two.txt").unwrap().1 as usize;
        bytes[two..two + 2].copy_from_slice(b"XX");
        let (o, out) = run(tmp.path(), &format!("header-{stream}.zip"), &bytes);
        assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
        assert_eq!(
            without_list(files_in(&out)),
            expected(&entries, &others("a/two.txt")),
            "{}",
            text(&o)
        );
        assert!(text(&o).contains("(damaged bytes)"), "{}", text(&o));
    }
}

/// Flips `bit` of the byte at `field` in the local header of `name`.
fn damage_header(bytes: &mut [u8], name: &str, field: usize, bit: u8) {
    let (spans, _) = layout(bytes);
    let at = spans.iter().find(|s| s.0 == name).unwrap().1 as usize;
    bytes[at + field] ^= 1 << bit;
}

#[test]
fn a_damaged_size_does_not_hide_the_entries_after_it() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    // The high byte of the compressed size puts the end past the end of the
    // file, the second byte inside a later entry. The last is the high byte
    // of the extra field's length, which moves where the data starts.
    for (field, bit) in [(21, 6), (19, 7), (29, 7)] {
        for stream in [false, true] {
            let full = zip_bytes(&entries, stream);
            let (_, cd) = layout(&full);
            for lost in ["a/one.bin", "three.bin", "four.txt"] {
                let mut bytes = full.clone();
                damage_header(&mut bytes, lost, field, bit);
                let others: Vec<&str> = entries
                    .iter()
                    .map(|e| e.name)
                    .filter(|n| *n != lost)
                    .collect();
                for indexed in [true, false] {
                    // Without the index, a stored entry whose end is past the
                    // end of the file, or whose descriptor is not found, is
                    // the same as a file cut there.
                    let no_end = field == 21 || (stream && field == 29);
                    if !indexed && lost == "a/one.bin" && no_end {
                        continue;
                    }
                    let len = if indexed { full.len() } else { cd as usize };
                    let name = format!(
                        "size-{field}-{stream}-{}-{indexed}.zip",
                        lost.replace('/', "_")
                    );
                    let (o, out) = run(tmp.path(), &name, &bytes[..len]);
                    assert_eq!(o.status.code(), Some(INCOMPLETE), "{name}\n{}", text(&o));
                    assert_eq!(
                        without_list(files_in(&out)),
                        expected(&entries, &others),
                        "{name}\n{}",
                        text(&o)
                    );
                    let list = fs::read_to_string(out.join(LIST)).unwrap();
                    assert!(list.contains(lost), "{name}\n{list}");
                    if indexed {
                        assert!(!list.contains("the archive ends"), "{name}\n{list}");
                        assert!(!list.contains("without its index"), "{name}\n{list}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_zip_stored_in_a_damaged_entry_is_not_taken_for_the_archive() {
    let tmp = TempDir::new().unwrap();
    let inner = zip_bytes(
        &[
            entry("inner/a.bin", noise(20_000, 5), STORED),
            entry("inner/b.bin", noise(20_000, 6), STORED),
        ],
        false,
    );
    let entries = [
        entry("before.txt", b"before".to_vec(), STORED),
        entry("nested.zip", inner, STORED),
        entry("after.txt", b"after".to_vec(), STORED),
    ];
    let full = zip_bytes(&entries, false);

    let mut bytes = full.clone();
    damage_header(&mut bytes, "nested.zip", 21, 6);
    let (o, out) = run(tmp.path(), "size.zip", &bytes);
    assert_eq!(
        without_list(files_in(&out)),
        expected(&entries, &["before.txt", "after.txt"]),
        "{}",
        text(&o)
    );

    // csize zeroed so h.data_start points straight at the inner ZIP's PK header.
    let mut zeroed = full.clone();
    let (spans, _) = layout(&zeroed);
    let at = spans.iter().find(|s| s.0 == "nested.zip").unwrap().1 as usize;
    zeroed[at + 18..at + 22].copy_from_slice(&0u32.to_le_bytes());
    let (o, out) = run(tmp.path(), "zero-csize.zip", &zeroed);
    assert_eq!(
        without_list(files_in(&out)),
        expected(&entries, &["before.txt", "after.txt"]),
        "{}",
        text(&o)
    );

    // Cut in the inner archive's second entry.
    let cut = data_start(&full, "nested.zip") as usize + 30_000;
    let (o, out) = run(tmp.path(), "cut.zip", &full[..cut]);
    assert_eq!(
        without_list(files_in(&out)),
        expected(&entries, &["before.txt"]),
        "{}",
        text(&o)
    );
}

#[test]
fn names_outside_the_output_folder_are_refused() {
    let tmp = TempDir::new().unwrap();
    let entries = vec![
        entry("../evil.txt", b"evil".to_vec(), STORED),
        entry("ok/../../evil2.txt", b"evil".to_vec(), DEFLATED),
        entry("/rooted.txt", b"rooted".to_vec(), STORED),
        entry("fine.txt", b"fine".to_vec(), STORED),
    ];
    let full = zip_bytes(&entries, false);
    let (_, cd) = layout(&full);
    let (o, out) = run(tmp.path(), "names.zip", &full[..cd as usize]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    let mut want = expected(&entries, &["fine.txt"]);
    // A leading slash is dropped, as every extraction does.
    want.insert("rooted.txt".into(), digest(b"rooted"));
    assert_eq!(without_list(files_in(&out)), want);
    assert!(!tmp.path().join("evil.txt").exists());
    assert!(!tmp.path().join("evil2.txt").exists());
    let list = fs::read_to_string(out.join(LIST)).unwrap();
    for name in ["../evil.txt", "ok/../../evil2.txt"] {
        assert!(list.contains(&format!("{name} (at byte")), "{list}");
    }
    assert!(list.contains("outside the output folder"), "{list}");
}

/// Clears the UTF-8 flag (general purpose bit 11) in every local and
/// central header, as writers that leave UTF-8 names unmarked do.
fn unflag_names(bytes: &mut [u8]) {
    let u16_at = |b: &[u8], o: usize| usize::from(u16::from_le_bytes([b[o], b[o + 1]]));
    let (spans, cd) = layout(bytes);
    let mut flags: Vec<usize> = spans.iter().map(|s| s.1 as usize + 6).collect();
    let mut at = cd as usize;
    while bytes[at..].starts_with(b"PK\x01\x02") {
        flags.push(at + 8);
        at += 46 + u16_at(bytes, at + 28) + u16_at(bytes, at + 30) + u16_at(bytes, at + 32);
    }
    for f in flags {
        bytes[f + 1] &= !0x08;
    }
}

/// A name that is valid UTF-8 but not flagged as such is read as UTF-8, as
/// an extraction through the index reads it, not as CP437.
#[test]
fn utf8_names_without_the_flag_match_a_normal_extraction() {
    let tmp = TempDir::new().unwrap();
    let entries = vec![
        entry("日本語/説明.txt", b"stored".to_vec(), STORED),
        entry("резюме.txt", b"deflated ".repeat(1000), DEFLATED),
    ];
    let mut full = zip_bytes(&entries, false);
    unflag_names(&mut full);
    let (o, out) = run(tmp.path(), "unflagged.zip", &full);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let want = expected(&entries, &["日本語/説明.txt", "резюме.txt"]);
    assert_eq!(files_in(&out), want, "{}", text(&o));

    let archive = write(tmp.path(), "whole.zip", &full);
    let whole = tmp.path().join("whole");
    assert_ok(&extract(&archive, &whole, &[]));
    assert_eq!(files_in(&whole), want);
}

#[test]
fn encrypted_entries_are_skipped_and_the_rest_salvaged() {
    let tmp = TempDir::new().unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    let plain = SimpleFileOptions::default().compression_method(DEFLATED);
    w.start_file("before.txt", plain).unwrap();
    w.write_all(b"before").unwrap();
    w.start_file(
        "secret.txt",
        plain.with_aes_encryption(AesMode::Aes256, "pw"),
    )
    .unwrap();
    w.write_all(&b"secret ".repeat(1000)).unwrap();
    w.start_file("after.txt", plain).unwrap();
    w.write_all(b"after").unwrap();
    let full = w.finish().unwrap().into_inner();
    let (_, cd) = layout(&full);
    let (o, out) = run(tmp.path(), "aes.zip", &full[..cd as usize]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    let got = without_list(files_in(&out));
    assert_eq!(got.keys().collect::<Vec<_>>(), ["after.txt", "before.txt"]);
    assert!(text(&o).contains("secret.txt (at byte"), "{}", text(&o));
    assert!(text(&o).contains("encrypted"), "{}", text(&o));
}

#[test]
fn encrypted_bzip2_and_zstandard_are_still_skipped() {
    let tmp = TempDir::new().unwrap();
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    let plain = SimpleFileOptions::default().compression_method(BZIP2);
    w.start_file("secret", plain.with_deprecated_encryption(b"pw").unwrap())
        .unwrap();
    w.write_all(b"secret").unwrap();
    w.start_file(
        "zstd",
        plain
            .compression_method(ZSTD)
            .with_deprecated_encryption(b"pw")
            .unwrap(),
    )
    .unwrap();
    w.write_all(b"zstd").unwrap();
    w.start_file("next", plain).unwrap();
    w.write_all(b"intact").unwrap();
    let full = w.finish().unwrap().into_inner();
    assert_ne!(full[6] & 1, 0);
    assert_eq!(&full[8..10], &12u16.to_le_bytes());
    let (o, out) = run(tmp.path(), "skipped.zip", &full);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(
        without_list(files_in(&out)),
        BTreeMap::from([("next".into(), digest(b"intact"))])
    );
    assert_eq!(
        text(&o).matches("it is encrypted").count(),
        2,
        "{}",
        text(&o)
    );
}

#[test]
fn nothing_in_the_output_folder_is_replaced() {
    let tmp = TempDir::new().unwrap();
    let mut entries = sample();
    entries.push(entry("existing", b"archive".to_vec(), BZIP2));
    let full = zip_bytes(&entries, false);
    let out = tmp.path().join("full.zip-out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("four.txt"), b"mine").unwrap();
    fs::write(out.join("existing"), b"keep").unwrap();
    let (o, out) = run(tmp.path(), "full.zip", &full);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(fs::read(out.join("four.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(out.join("existing")).unwrap(), b"keep");
    assert!(text(&o).contains("existing (at byte"), "{}", text(&o));
    assert_eq!(
        fs::read(out.join("three.bin")).unwrap(),
        entries[3].data,
        "{}",
        text(&o)
    );
    assert!(text(&o).contains("four.txt (at byte"), "{}", text(&o));
}

#[test]
fn what_is_not_a_zip_is_refused_before_anything_is_written() {
    let tmp = TempDir::new().unwrap();
    let archive = write(tmp.path(), "noise.zip", &noise(10_000, 5));
    let out = tmp.path().join("out");
    let o = salvage(&archive, &out);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(text(&o).contains("holds no ZIP entry"), "{}", text(&o));
    assert!(!out.exists());
}

#[test]
fn a_cut_zip_without_salvage_says_salvage_may_help() {
    let tmp = TempDir::new().unwrap();
    let full = zip_bytes(&sample(), false);
    let archive = write(tmp.path(), "cut.zip", &full[..full.len() / 2]);
    let (a, o) = (archive.to_str().unwrap(), tmp.path().join("out"));
    let o = hatchzip(
        &["extract", a, "-o", o.to_str().unwrap(), "--keep-archive"],
        &[],
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("--salvage"), "{}", text(&o));
    // The plain explanation is the whole message, without the zip crate's.
    assert!(
        text(&o).contains("without modifying it\n") && !text(&o).contains("EOCD"),
        "{}",
        text(&o)
    );
    assert_eq!(fs::read(&archive).unwrap(), &full[..full.len() / 2]);
}

#[test]
fn salvage_takes_no_flag_that_would_change_or_select_entries() {
    let tmp = TempDir::new().unwrap();
    let archive = write(tmp.path(), "a.zip", &zip_bytes(&sample(), false));
    let pw = write(tmp.path(), "pw.txt", b"pw");
    let a = archive.to_str().unwrap();
    for other in [
        &["--only", "four.txt"][..],
        &["--skip-damaged"],
        &["--replace"],
        &["--skip-existing"],
        &["--verify-first"],
        &["--nested"],
        &[
            "--sha256",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ],
        &["--no-checksum-file"],
        &["--password", "pw"],
        &["--password-file", pw.to_str().unwrap()],
        &["--password-stdin"],
    ] {
        let mut args = vec!["extract", a, "--salvage"];
        args.extend(other);
        let o = hatchzip(&args, &[]);
        assert_eq!(o.status.code(), Some(2), "{other:?}\n{}", text(&o));
    }
}

/// Salvages the split set whose first volume is `first` and checks that
/// no volume changed.
fn run_set(first: &Path, out: &Path) -> Output {
    let before = snapshot(first);
    let o = salvage(first, out);
    assert_unchanged(&before);
    assert!(
        text(&o).contains("The archive was not modified."),
        "{}",
        text(&o)
    );
    o
}

#[test]
fn a_numbered_split_set_is_read_through_every_volume() {
    let tmp = TempDir::new().unwrap();
    let mut entries = sample();
    // Cross both volume boundaries and the decoder's input buffer.
    entries.push(Entry {
        zip64: true,
        ..entry("wide.bz", noise(1_100_000, 47), BZIP2)
    });
    let full = zip_bytes(&entries, false);
    let (_, cd) = layout(&full);
    // The index is cut, so only salvage reads the set; every entry is
    // before the cut, spread over all three volumes.
    let cut = &full[..cd as usize + 30];
    let first = split(cut, &tmp.path().join("set.zip"), 3).remove(0);
    let out = tmp.path().join("out");
    let o = run_set(&first, &out);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let names: Vec<&str> = entries.iter().map(|e| e.name).collect();
    assert_eq!(files_in(&out), expected(&entries, &names), "{}", text(&o));
    assert!(out.join("dir").is_dir());

    // Cut before the index, the end the message names is the set's.
    let cut = &full[..cd as usize];
    let first = split(cut, &tmp.path().join("short.zip"), 3).remove(0);
    let out = tmp.path().join("short-out");
    let o = run_set(&first, &out);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(
        without_list(files_in(&out)),
        expected(&entries, &names),
        "{}",
        text(&o)
    );
    assert!(
        text(&o).contains(&format!("ends at byte {cd} without its index")),
        "{}",
        text(&o)
    );
}

#[test]
fn a_later_volume_is_not_where_salvage_starts() {
    let tmp = TempDir::new().unwrap();
    let full = zip_bytes(&sample(), false);
    let parts = split(&full, &tmp.path().join("set.zip"), 3);
    let out = tmp.path().join("out");
    let o = salvage(&parts[1], &out);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(text(&o).contains("set.zip.001"), "{}", text(&o));
    assert!(!out.exists());
}

#[test]
fn a_native_split_zip_is_read_through_every_segment() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    let full = zip_bytes(&entries, false);
    let (spans, _) = layout(&full);
    let s = Split {
        size: 80_000,
        ..Split::default()
    };
    let segments = split_zip_segments(&full, &s);
    assert!(segments.len() >= 4, "{}", segments.len());
    let names: Vec<&str> = entries.iter().map(|e| e.name).collect();

    let whole = tmp.path().join("whole");
    fs::create_dir(&whole).unwrap();
    let first = write_split_zip(&whole, "game", &segments, false);
    let out = tmp.path().join("whole-out");
    let o = run_set(&first, &out);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert_eq!(files_in(&out), expected(&entries, &names), "{}", text(&o));

    // The `.zip`, with the index, never arrived: what the `.zNN` parts
    // hold whole is salvaged.
    let cut = tmp.path().join("cut");
    fs::create_dir(&cut).unwrap();
    let first = write_split_zip(&cut, "game", &segments, false);
    fs::remove_file(cut.join("game.zip")).unwrap();
    let there: usize = segments[..segments.len() - 1].iter().map(Vec::len).sum();
    let marker = s.marker.len() as u64;
    let whole_ones: Vec<&str> = spans
        .iter()
        .filter(|sp| sp.2 + marker <= there as u64)
        .map(|sp| sp.0.as_str())
        .collect();
    assert!(whole_ones.len() >= 2, "{whole_ones:?}");
    let out = tmp.path().join("cut-out");
    let o = run_set(&first, &out);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(
        without_list(files_in(&out)),
        expected(&entries, &whole_ones),
        "{}",
        text(&o)
    );
    assert!(
        text(&o).contains(&format!("ends at byte {there} without its index")),
        "{}",
        text(&o)
    );
}

#[test]
fn a_second_salvage_into_the_same_folder_finds_its_files_there() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    let full = zip_bytes(&entries, false);
    let (spans, cd) = layout(&full);
    let cut = &full[..(cd - 10) as usize];
    let (first, out) = run(tmp.path(), "cut.zip", cut);
    assert_eq!(first.status.code(), Some(INCOMPLETE), "{}", text(&first));
    let list = fs::read_to_string(out.join(LIST)).unwrap();
    let files = files_in(&out);

    let (again, _) = run(tmp.path(), "cut.zip", cut);
    assert_eq!(again.status.code(), Some(INCOMPLETE), "{}", text(&again));
    let t = text(&again);
    let whole = expected(
        &entries,
        &spans.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
    );
    let salvaged = whole.keys().filter(|k| files.contains_key(*k)).count();
    assert!(salvaged >= 3, "{files:?}");
    assert!(
        t.contains(&format!(
            "{salvaged} files were already there from an earlier salvage"
        )),
        "{t}"
    );
    assert!(t.contains("Salvaged 0 files"), "{t}");
    assert!(!t.contains("already at its path"), "{t}");
    // The same entries are lost, so the same list stands: no second one.
    assert_eq!(fs::read_to_string(out.join(LIST)).unwrap(), list);
    assert!(!out.join("hatchzip-damaged-entries-2.txt").exists(), "{t}");
    assert_eq!(files_in(&out), files);
}

#[test]
fn a_different_file_of_the_same_name_is_still_never_replaced() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    let full = zip_bytes(&entries, false);
    let out = tmp.path().join("full.zip-out");
    fs::create_dir_all(&out).unwrap();
    // The same size as four.txt, other bytes.
    fs::write(out.join("four.txt"), b"FOUR").unwrap();
    let (o, out) = run(tmp.path(), "full.zip", &full);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(fs::read(out.join("four.txt")).unwrap(), b"FOUR");
    assert!(text(&o).contains("four.txt (at byte"), "{}", text(&o));
    assert!(text(&o).contains("already at its path"), "{}", text(&o));
}

#[test]
fn a_part_file_left_behind_is_named_and_kept() {
    let tmp = TempDir::new().unwrap();
    let entries = sample();
    let full = zip_bytes(&entries, false);
    let out = tmp.path().join("full.zip-out");
    fs::create_dir_all(out.join("a")).unwrap();
    // What a salvage killed while writing a/two.txt leaves.
    let part = out.join("a/two.txt.hatchzip-part");
    fs::write(&part, b"two two ").unwrap();
    let archive = write(tmp.path(), "full.zip", &full);
    let o = salvage(&archive, &out);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    let t = text(&o);
    assert!(
        t.contains("a/two.txt (at byte")
            && t.contains("a part file left by an interrupted salvage is at")
            && t.contains("two.txt.hatchzip-part: delete it and run again"),
        "{t}"
    );
    assert!(!t.contains("already at its path"), "{t}");
    assert_eq!(fs::read(&part).unwrap(), b"two two ");
    assert!(!out.join("a/two.txt").exists());
    assert_eq!(fs::read(out.join("three.bin")).unwrap(), entries[3].data);

    // Once it is deleted, the next run salvages the entry.
    fs::remove_file(&part).unwrap();
    let o = salvage(&archive, &out);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert_eq!(fs::read(out.join("a/two.txt")).unwrap(), entries[1].data);
}

/// A ZIP as macOS's `ditto` and Info-ZIP write one: Unix modes in the
/// central directory, a symbolic link stored as its target. Returns its
/// bytes and where each central directory record starts.
fn unix_zip(link_target: &str) -> (Vec<u8>, Vec<u64>) {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(STORED);
    w.start_file("sub/t.txt", opts.unix_permissions(0o644))
        .unwrap();
    w.write_all(b"the target").unwrap();
    w.add_symlink("link", link_target, opts).unwrap();
    w.start_file("run.sh", opts.unix_permissions(0o755))
        .unwrap();
    w.write_all(b"#!/bin/sh\necho hi\n").unwrap();
    w.start_file("plain.txt", opts.unix_permissions(0o600))
        .unwrap();
    w.write_all(b"plain").unwrap();
    let bytes = w.finish().unwrap().into_inner();
    let (_, cd) = layout(&bytes);
    let records = bytes
        .windows(4)
        .enumerate()
        .filter(|(i, b)| *i as u64 >= cd && *b == b"PK\x01\x02")
        .map(|(i, _)| i as u64)
        .collect();
    (bytes, records)
}

/// The permission bits of `path`, or `None` where the system has none.
fn mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(fs::metadata(path).unwrap().permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// What reads as the link's target: the link itself on Unix, the text file
/// that stands for it on Windows.
fn link_text(path: &Path) -> String {
    match fs::read_link(path) {
        Ok(t) => t.to_string_lossy().into_owned(),
        Err(_) => fs::read_to_string(path).unwrap(),
    }
}

#[test]
fn links_and_modes_come_from_the_index_where_it_is_there() {
    let tmp = TempDir::new().unwrap();
    let (full, records) = unix_zip("sub/t.txt");
    assert_eq!(records.len(), 4);

    let (o, out) = run(tmp.path(), "whole.zip", &full);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let t = text(&o);
    assert!(t.contains("Salvaged 3 files"), "{t}");
    assert!(t.contains("Made 1 symbolic link"), "{t}");
    assert_eq!(link_text(&out.join("link")), "sub/t.txt");
    if mode(&out.join("run.sh")).is_some() {
        assert!(fs::symlink_metadata(out.join("link")).unwrap().is_symlink());
        assert_eq!(fs::read(out.join("link")).unwrap(), b"the target");
        assert_eq!(mode(&out.join("run.sh")), Some(0o755));
        assert_eq!(mode(&out.join("plain.txt")), Some(0o600));
    }

    // Cut inside the index after the link's record: what the records
    // there say is applied, the rest keeps what the system gives.
    let cut = &full[..records[2] as usize + 10];
    let (o, out) = run(tmp.path(), "part.zip", cut);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert_eq!(link_text(&out.join("link")), "sub/t.txt");
    if mode(&out.join("run.sh")).is_some() {
        assert!(fs::symlink_metadata(out.join("link")).unwrap().is_symlink());
        assert_ne!(mode(&out.join("run.sh")), Some(0o755));
    }

    // Without the index nothing says it is a link: a small file holding
    // the target, as the docs say, and the run is not complete.
    let (_, cd) = layout(&full);
    let (o, out) = run(tmp.path(), "cut.zip", &full[..cd as usize]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert!(fs::symlink_metadata(out.join("link")).unwrap().is_file());
    assert_eq!(fs::read(out.join("link")).unwrap(), b"sub/t.txt");
}

/// 7-Zip writes the time in UTC only in the index, and `pack` writes a time
/// the extended timestamp cannot hold in the local header too. The DOS time
/// beside it is here another one, as in a ZIP from another time zone.
#[test]
fn the_windows_time_is_used_wherever_it_is() {
    // 100 ns steps since 1601.
    let ticks = |secs: i64| ((secs + 11_644_473_600) * 10_000_000 + 1_234_567) as u64;
    let time = |secs: i64| match u64::try_from(secs) {
        Ok(s) => UNIX_EPOCH + Duration::new(s, 123_456_700),
        Err(_) => {
            UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs())
                + Duration::from_nanos(123_456_700)
        }
    };
    let files = [
        ("index.txt", 1_700_000_000, true),
        ("both.txt", -152_391_233, false),
    ];
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, secs, index_only) in files {
        let mut field = vec![0; 4];
        field.extend([1, 0, 24, 0]);
        field.extend(ticks(secs).to_le_bytes());
        field.extend([0; 16]);
        let mut opts = FullFileOptions::default().compression_method(STORED);
        opts.add_extra_field(0x000a, field, index_only).unwrap();
        w.start_file(name, opts).unwrap();
        w.write_all(name.as_bytes()).unwrap();
    }
    let full = w.finish().unwrap().into_inner();
    let modified = |p: PathBuf| fs::metadata(p).unwrap().modified().unwrap();

    let tmp = TempDir::new().unwrap();
    let (o, out) = run(tmp.path(), "whole.zip", &full);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    for (name, secs, _) in files {
        assert_eq!(modified(out.join(name)), time(secs), "{name}");
    }

    // Without the index only the local header's is left.
    let (_, cd) = layout(&full);
    let (o, out) = run(tmp.path(), "cut.zip", &full[..cd as usize]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert_eq!(modified(out.join("both.txt")), time(-152_391_233));
    assert_ne!(modified(out.join("index.txt")), time(1_700_000_000));
}

/// On Windows the target is written as text. A failed flush must leave
/// neither that text at the final name nor an unfinished part.
#[test]
fn a_salvaged_text_link_is_flushed_before_it_takes_its_name() {
    let tmp = TempDir::new().unwrap();
    let (full, _) = unix_zip("sub/t.txt");
    let archive = write(tmp.path(), "links.zip", &full);
    let out = tmp.path().join("out");
    let o = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--salvage",
        ],
        &[("HATCHZIP_FAIL_LINK_COPY_FLUSH", "1")],
    );
    assert_eq!(fs::read(&archive).unwrap(), full);
    let link = out.join("link");
    if fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
        // A real symbolic link holds no text to flush.
        assert_ok(&o);
        return;
    }
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert!(
        text(&o).contains("simulated link copy flush failure"),
        "{}",
        text(&o)
    );
    assert!(!link.exists());
    assert!(
        files_in(&out)
            .keys()
            .all(|k| !k.ends_with(".hatchzip-part"))
    );
    assert_eq!(fs::read(out.join("sub/t.txt")).unwrap(), b"the target");
}

#[test]
fn a_crash_after_staging_a_text_link_does_not_block_salvage() {
    let tmp = TempDir::new().unwrap();
    let (full, _) = unix_zip("sub/t.txt");
    let archive = write(tmp.path(), "links.zip", &full);
    let out = tmp.path().join("out");
    let link = out.join("link");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let crash = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--salvage"],
        &[("HATCHZIP_CRASH_AT", "text-link-staged")],
    );
    if fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink()) {
        // Native symlinks have no staging step.
        assert_ok(&crash);
        return;
    }
    assert!(aborted(&crash), "{}", text(&crash));
    assert!(!link.exists());
    let staged = out.join("link.hatchzip-part.hatchzip-part");
    assert_eq!(fs::read(&staged).unwrap(), b"sub/t.txt");
    // Even a fully written part must be flushed again on retry.
    let fail = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--salvage"],
        &[("HATCHZIP_FAIL_LINK_COPY_FLUSH", "1")],
    );
    assert_eq!(fail.status.code(), Some(INCOMPLETE), "{}", text(&fail));
    assert!(text(&fail).contains("simulated link copy flush failure"));
    assert!(!link.exists());
    assert_eq!(fs::read(&staged).unwrap(), b"sub/t.txt");
    assert_ok(&salvage(&archive, &out));
    assert_eq!(link_text(&link), "sub/t.txt");
    assert_eq!(fs::read(out.join("sub/t.txt")).unwrap(), b"the target");
    assert_eq!(fs::read(&archive).unwrap(), full);
    assert!(
        files_in(&out)
            .keys()
            .all(|k| !k.ends_with(".hatchzip-part"))
    );
}

#[test]
fn a_link_extraction_would_refuse_is_listed_not_written() {
    let tmp = TempDir::new().unwrap();
    let (full, _) = unix_zip("bad\0target");
    let (o, out) = run(tmp.path(), "bad.zip", &full);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    let t = text(&o);
    assert!(
        t.contains("link (at byte") && t.contains("it is a symbolic link, and"),
        "{t}"
    );
    assert!(fs::symlink_metadata(out.join("link")).is_err(), "{t}");
    assert!(t.contains("Salvaged 3 files"), "{t}");
    assert_eq!(
        fs::read(out.join("run.sh")).unwrap(),
        b"#!/bin/sh\necho hi\n"
    );
}

#[test]
fn an_oversized_link_is_listed_and_its_target_file_is_removed() {
    let tmp = TempDir::new().unwrap();
    // One byte past the largest link target any platform accepts.
    let target = "a".repeat(64 * 1024 + 1);
    let (full, _) = unix_zip(&target);
    let (o, out) = run(tmp.path(), "long-link.zip", &full);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{t}");
    let reason = format!(
        "the link target is {} bytes long, and links on this system take at most",
        target.len()
    );
    assert!(t.contains(&reason) && t.contains("Salvaged 3 files"), "{t}");
    let list = fs::read_to_string(out.join(LIST)).unwrap();
    assert!(
        list.contains("link (at byte") && list.contains(&reason),
        "{list}"
    );
    assert_eq!(
        fs::symlink_metadata(out.join("link")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(fs::read(out.join("sub/t.txt")).unwrap(), b"the target");
    assert_eq!(fs::read(out.join("plain.txt")).unwrap(), b"plain");
}

fn push_unsigned_descriptor_entry(
    out: &mut Vec<u8>,
    name: &str,
    method: u16,
    data: &[u8],
    crc: u32,
    usize_val: u32,
) {
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0008u16.to_le_bytes()); // data descriptor flag
    out.extend_from_slice(&method.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]); // mod time + date
    out.extend_from_slice(&0u32.to_le_bytes()); // crc
    out.extend_from_slice(&0u32.to_le_bytes()); // csize
    out.extend_from_slice(&0u32.to_le_bytes()); // usize
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra len
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&usize_val.to_le_bytes());
}

#[test]
fn unsigned_empty_files_need_the_first_matching_index_record() {
    let tmp = TempDir::new().unwrap();
    let mut local = Vec::new();
    push_unsigned_descriptor_entry(&mut local, "a", 0, &[], 0, 0);
    let second = local.len() as u32;
    push_unsigned_descriptor_entry(&mut local, "b", 0, &[], 0, 0);

    // Out of order, including a different name at the same offset and
    // two conflicting records for b. Only the first matching one counts.
    for (tag, first_size) in [("empty", 0u32), ("nonempty", 1)] {
        let mut bytes = local.clone();
        for (offset, name, size) in [
            (second, b'x', 1),
            (second, b'b', first_size),
            (0, b'a', 0),
            (second, b'b', 1 - first_size),
        ] {
            let mut record = [0u8; 46];
            record[..4].copy_from_slice(b"PK\x01\x02");
            record[8] = 8;
            record[24..28].copy_from_slice(&size.to_le_bytes());
            record[28] = 1;
            record[42..].copy_from_slice(&offset.to_le_bytes());
            bytes.extend(record);
            bytes.push(name);
        }
        let mut end = [0u8; 22];
        end[..4].copy_from_slice(b"PK\x05\x06");
        end[8] = 4;
        end[10] = 4;
        end[12..16].copy_from_slice(&((bytes.len() - local.len()) as u32).to_le_bytes());
        end[16..20].copy_from_slice(&(local.len() as u32).to_le_bytes());
        bytes.extend(end);

        let (o, out) = run(tmp.path(), &format!("{tag}.zip"), &bytes);
        assert_eq!(fs::read(out.join("a")).unwrap(), b"");
        if first_size == 0 {
            assert_eq!(o.status.code(), Some(0), "{}", text(&o));
            assert_eq!(fs::read(out.join("b")).unwrap(), b"");
        } else {
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
            assert!(!out.join("b").exists());
        }
    }
}

#[test]
fn signatureless_descriptors_and_cut_empty_zip64_descriptors() {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    let tmp = TempDir::new().unwrap();

    // Valid streaming entries whose 12-byte descriptors omit PK\x07\x08.
    let stored_payload = b"hello from a signatureless stored entry".to_vec();
    let stored_crc = crc32fast::hash(&stored_payload);
    let plain_after = b"after stored with signatureless descriptor".to_vec();
    let after_crc = crc32fast::hash(&plain_after);
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&plain_after).unwrap();
    let deflated_after = enc.finish().unwrap();

    let mut raw = Vec::new();
    push_unsigned_descriptor_entry(&mut raw, "dir/", 0, &[], 0, 0);
    push_unsigned_descriptor_entry(
        &mut raw,
        "stored.bin",
        0,
        &stored_payload,
        stored_crc,
        stored_payload.len() as u32,
    );
    push_unsigned_descriptor_entry(
        &mut raw,
        "after.txt",
        8,
        &deflated_after,
        after_crc,
        plain_after.len() as u32,
    );

    let (o, out) = run(tmp.path(), "unsigned.zip", &raw);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert!(out.join("dir").is_dir());
    assert_eq!(fs::read(out.join("stored.bin")).unwrap(), stored_payload);
    assert_eq!(fs::read(out.join("after.txt")).unwrap(), plain_after);

    // An empty zip64 entry cut inside its 24-byte descriptor must report Cut,
    // never match the short 12-byte layout or emit bogus damaged bytes.
    let entries = vec![Entry {
        zip64: true,
        ..entry("empty.txt", Vec::new(), STORED)
    }];
    let full = zip_bytes(&entries, true);
    let (_, cd) = layout(&full);
    let cut = cd as usize - 2;
    let (o, out) = run(tmp.path(), "cut-empty-z64.zip", &full[..cut]);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert!(!out.join("empty.txt").exists(), "{}", text(&o));
    let list = fs::read_to_string(out.join(LIST)).unwrap();
    assert!(list.contains("empty.txt"), "{list}");
    assert!(list.contains("the archive ends inside it"), "{list}");
    assert!(!list.contains("CRC-32"), "{list}");
    assert!(!list.contains("(damaged bytes)"), "{list}");
}

#[test]
fn offset_zero_padding_with_embedded_zip_is_not_split() {
    let tmp = TempDir::new().unwrap();
    let embedded = zip_bytes(
        &[entry("evil.txt", b"not an archive entry".to_vec(), STORED)],
        false,
    );

    for (tag, zeros, zip64) in [("32bit", 12, false), ("zip64", 20, true)] {
        let mut payload = vec![0u8; zeros];
        payload.extend_from_slice(&embedded);
        payload.extend_from_slice(b"trailing payload bytes after embedded zip");
        let entries = vec![
            Entry {
                zip64,
                ..entry("a.bin", payload.clone(), STORED)
            },
            entry("b.txt", b"real second entry payload".to_vec(), STORED),
        ];
        let full = zip_bytes(&entries, true);

        // Intact archive with central directory.
        let (o, out) = run(tmp.path(), &format!("embed-{tag}.zip"), &full);
        assert_eq!(o.status.code(), Some(0), "{tag}\n{}", text(&o));
        assert_eq!(fs::read(out.join("a.bin")).unwrap(), payload);
        assert_eq!(
            fs::read(out.join("b.txt")).unwrap(),
            b"real second entry payload"
        );
        assert!(!out.join("evil.txt").exists());

        // Truncated inside b.txt (no central directory): a.bin must still be salvaged whole.
        let cut = data_start(&full, "b.txt") as usize + 5;
        let (o, out) = run(tmp.path(), &format!("embed-{tag}-cut.zip"), &full[..cut]);
        assert_eq!(o.status.code(), Some(INCOMPLETE), "{tag}\n{}", text(&o));
        assert_eq!(fs::read(out.join("a.bin")).unwrap(), payload);
        assert!(!out.join("evil.txt").exists());
        let list = fs::read_to_string(out.join(LIST)).unwrap();
        assert!(list.contains("b.txt"), "{list}");
        assert!(list.contains("the archive ends inside it"), "{list}");
    }

    // Truncated inside a.bin (4 KiB and 2 MiB tails) and truncated inside b.txt
    // after a 2 MiB a.bin (crossing the 1 MiB scan chunk boundary).
    for (label, tail_len) in [("4k", 4 * 1024), ("2m", 2 * 1024 * 1024)] {
        let mut payload = vec![0u8; 12];
        payload.extend_from_slice(&embedded);
        payload.extend(vec![b'x'; tail_len]);
        let full = zip_bytes(
            &[
                entry("a.bin", payload.clone(), STORED),
                entry("b.txt", b"real second entry payload".to_vec(), STORED),
            ],
            true,
        );

        let cut_in_a = data_start(&full, "a.bin") as usize + payload.len() - 64;
        let (o, out) = run(
            tmp.path(),
            &format!("embed-cut-a-{label}.zip"),
            &full[..cut_in_a],
        );
        assert_eq!(o.status.code(), Some(INCOMPLETE), "{label}\n{}", text(&o));
        assert!(!out.join("a.bin").exists());
        assert!(!out.join("evil.txt").exists());
        let list = fs::read_to_string(out.join(LIST)).unwrap();
        assert!(list.contains("a.bin"), "{list}");
        assert!(list.contains("the archive ends inside it"), "{list}");

        if tail_len > 1024 * 1024 {
            let cut_in_b = data_start(&full, "b.txt") as usize + 5;
            let (o, out) = run(
                tmp.path(),
                &format!("embed-cut-b-{label}.zip"),
                &full[..cut_in_b],
            );
            assert_eq!(o.status.code(), Some(INCOMPLETE), "{label}\n{}", text(&o));
            assert_eq!(fs::read(out.join("a.bin")).unwrap(), payload);
            assert!(!out.join("evil.txt").exists());
            let list = fs::read_to_string(out.join(LIST)).unwrap();
            assert!(list.contains("b.txt"), "{list}");
            assert!(list.contains("the archive ends inside it"), "{list}");
        }
    }

    // Cut entry starting with 12 zeros and an implausible PK\x03\x04 must report Cut.
    let mut cut_raw = Vec::new();
    cut_raw.extend_from_slice(b"PK\x03\x04");
    cut_raw.extend_from_slice(&20u16.to_le_bytes());
    cut_raw.extend_from_slice(&0x0008u16.to_le_bytes());
    cut_raw.extend_from_slice(&0u16.to_le_bytes());
    cut_raw.extend_from_slice(&[0u8; 16]);
    cut_raw.extend_from_slice(&5u16.to_le_bytes());
    cut_raw.extend_from_slice(&0u16.to_le_bytes());
    cut_raw.extend_from_slice(b"a.bin");
    cut_raw.extend_from_slice(&[0u8; 12]);
    cut_raw.extend_from_slice(b"PK\x03\x04");
    cut_raw.extend_from_slice(&[0xFF; 40]);

    let (o, out) = run(tmp.path(), "zeros-garbage-cut.zip", &cut_raw);
    assert_eq!(o.status.code(), Some(INCOMPLETE), "{}", text(&o));
    assert!(!out.join("a.bin").exists());
    let list = fs::read_to_string(out.join(LIST)).unwrap();
    assert!(list.contains("a.bin"), "{list}");
    assert!(list.contains("the archive ends inside it"), "{list}");
}

#[test]
fn unsigned_descriptor_whose_crc_equals_signature() {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    let tmp = TempDir::new().unwrap();
    let payload = [0xac, 0x0a, 0x7a, 0xd5];
    let sig_crc = crc32fast::hash(&payload);
    assert_eq!(sig_crc, 0x0807_4b50);

    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&payload).unwrap();
    let deflated = enc.finish().unwrap();
    let tail_data = b"after signature-crc entries";
    let tail_crc = crc32fast::hash(tail_data);

    let mut raw = Vec::new();
    let off0 = raw.len() as u32;
    push_unsigned_descriptor_entry(&mut raw, "stored.bin", 0, &payload, sig_crc, 4);
    let off1 = raw.len() as u32;
    push_unsigned_descriptor_entry(&mut raw, "deflated.bin", 8, &deflated, sig_crc, 4);
    let off2 = raw.len() as u32;
    push_unsigned_descriptor_entry(
        &mut raw,
        "tail.txt",
        0,
        tail_data,
        tail_crc,
        tail_data.len() as u32,
    );

    let cd_start = raw.len() as u32;
    for (name, method, crc, csize, usize_val, off) in [
        ("stored.bin", 0u16, sig_crc, 4u32, 4u32, off0),
        (
            "deflated.bin",
            8u16,
            sig_crc,
            deflated.len() as u32,
            4u32,
            off1,
        ),
        (
            "tail.txt",
            0u16,
            tail_crc,
            tail_data.len() as u32,
            tail_data.len() as u32,
            off2,
        ),
    ] {
        raw.extend_from_slice(b"PK\x01\x02");
        raw.extend_from_slice(&20u16.to_le_bytes());
        raw.extend_from_slice(&20u16.to_le_bytes());
        raw.extend_from_slice(&0x0008u16.to_le_bytes());
        raw.extend_from_slice(&method.to_le_bytes());
        raw.extend_from_slice(&[0u8; 4]);
        raw.extend_from_slice(&crc.to_le_bytes());
        raw.extend_from_slice(&csize.to_le_bytes());
        raw.extend_from_slice(&usize_val.to_le_bytes());
        raw.extend_from_slice(&(name.len() as u16).to_le_bytes());
        raw.extend_from_slice(&[0u8; 12]);
        raw.extend_from_slice(&off.to_le_bytes());
        raw.extend_from_slice(name.as_bytes());
    }
    let cd_size = raw.len() as u32 - cd_start;
    raw.extend_from_slice(b"PK\x05\x06");
    raw.extend_from_slice(&[0u8; 4]);
    raw.extend_from_slice(&3u16.to_le_bytes());
    raw.extend_from_slice(&3u16.to_le_bytes());
    raw.extend_from_slice(&cd_size.to_le_bytes());
    raw.extend_from_slice(&cd_start.to_le_bytes());
    raw.extend_from_slice(&0u16.to_le_bytes());

    let (o, out) = run(tmp.path(), "sig-crc.zip", &raw);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert_eq!(fs::read(out.join("stored.bin")).unwrap(), payload);
    assert_eq!(fs::read(out.join("deflated.bin")).unwrap(), payload);
    assert_eq!(fs::read(out.join("tail.txt")).unwrap(), tail_data);
}
