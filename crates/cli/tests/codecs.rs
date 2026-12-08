//! Every compression method the decoders claim, on archives made by real
//! tools (`tests/fixtures/codecs/`), each extracted in place and compared
//! byte for byte with the content the fixtures were made from. All of them
//! come from 7-Zip 25.01 except `zip-xz.zip`, made with 7-Zip 26.05,
//! `7z-zstd.7z`, made with py7zr 1.0.0, and `7z-lz4.7z` and
//! `7z-brotli.7z`, made with 7-Zip ZS 25.01 (7-Zip 25.01 with the Zstandard,
//! LZ4 and Brotli coders from mcmilk/7-Zip-zstd v1.5.7-R4). Neither upstream
//! 7-Zip nor py7zr can write LZ4, and only py7zr can write Brotli.
//!
//! The fixtures were made from three files:
//!   game/text.txt   400 lines of text
//!   game/noise.bin  3000 bytes from a fixed linear congruential generator
//!   game/tool.exe   "MZ" and a byte ramp, so the BCJ filter has x86-ish input
//! with, for example, `7z a -tzip -mm=PPMd zip-ppmd.zip game`,
//! `7z a -t7z -m0=BCJ -m1=LZMA2 7z-bcj.7z game`,
//! `7z a -tzip -mm=XZ zip-xz.zip game`, for the py7zr archive
//! `SevenZipFile("7z-zstd.7z", "w", filters=[{"id": FILTER_ZSTD}])`, and for
//! the 7-Zip ZS archives `7zz a 7z-lz4.7z -m0=lz4 -mx3 game` and
//! `7zz a 7z-brotli.7z -m0=brotli -mx5 game`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use tempfile::TempDir;

fn expected() -> Vec<(&'static str, Vec<u8>)> {
    let text: String = (0..400)
        .map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n"))
        .collect();
    let mut x: u64 = 12345;
    let noise = (0..3000)
        .map(|_| {
            x = (x * 1_103_515_245 + 12_345) & 0x7fff_ffff;
            (x >> 16) as u8
        })
        .collect();
    let mut tool = b"MZ".to_vec();
    tool.extend((0..20).flat_map(|_| 0..=255u8));
    vec![
        ("game/text.txt", text.into_bytes()),
        ("game/noise.bin", noise),
        ("game/tool.exe", tool),
    ]
}

fn extract_fixture(name: &str) {
    let tmp = TempDir::new().unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codecs")
        .join(name);
    let archive = tmp.path().join(name);
    fs::copy(&src, &archive).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[]));
    for (path, data) in expected() {
        let got = fs::read(out.join(path)).unwrap_or_else(|e| panic!("{name}: {path}: {e}"));
        assert!(got == data, "{name}: {path} differs");
    }
    assert_consumed(&archive);
}

#[test]
fn zip_deflate64() {
    extract_fixture("zip-deflate64.zip");
}

#[test]
fn zip_bzip2() {
    extract_fixture("zip-bzip2.zip");
}

#[test]
fn zip_lzma() {
    extract_fixture("zip-lzma.zip");
}

#[test]
fn zip_xz() {
    extract_fixture("zip-xz.zip");
}

#[test]
fn zip_ppmd() {
    extract_fixture("zip-ppmd.zip");
}

#[test]
fn sevenz_lzma() {
    extract_fixture("7z-lzma.7z");
}

#[test]
fn sevenz_bcj_and_lzma2() {
    extract_fixture("7z-bcj.7z");
}

#[test]
fn sevenz_bzip2() {
    extract_fixture("7z-bzip2.7z");
}

#[test]
fn sevenz_deflate() {
    extract_fixture("7z-deflate.7z");
}

#[test]
fn sevenz_ppmd() {
    extract_fixture("7z-ppmd.7z");
}

#[test]
fn sevenz_zstd() {
    extract_fixture("7z-zstd.7z");
}

#[test]
fn sevenz_lz4() {
    extract_fixture("7z-lz4.7z");
}

#[test]
fn sevenz_brotli() {
    extract_fixture("7z-brotli.7z");
}

// The fixtures above hold three small files, which fit one batch and, in
// the 7z, one block. The archives below are written here instead, with
// enough entries and blocks for the run to cut the archive several times
// while it decodes these two methods.

/// A ZIP of `files` with every entry in XZ.
fn zip_xz_of(dir: &Path, files: &Files) -> PathBuf {
    use std::io::Write;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    w.add_directory(format!("{EMPTY_DIR}/"), SimpleFileOptions::default())
        .unwrap();
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Xz);
    for (n, data) in files {
        w.start_file(n, opts).unwrap();
        w.write_all(data).unwrap();
    }
    let bytes = w.finish().unwrap().into_inner();

    // A writer that fell back to another method would leave these tests
    // passing without decoding any XZ.
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i).unwrap();
        assert!(
            entry.is_dir() || entry.compression() == CompressionMethod::Xz,
            "entry {i} is {:?}",
            entry.compression()
        );
    }

    let path = dir.join("game.zip");
    fs::write(&path, bytes).unwrap();
    path
}

/// A 7z of `files` in three solid blocks, each one Zstandard.
fn sevenz_zstd_of(dir: &Path, files: &Files) -> PathBuf {
    use sevenz_rust2::encoder_options::ZstandardOptions;
    use sevenz_rust2::{Archive, ArchiveEntry, ArchiveWriter, EncoderMethod, SourceReader};

    let path = dir.join("game.7z");
    let mut w = ArchiveWriter::create(&path).unwrap();
    w.set_content_methods(vec![ZstandardOptions::default().into()]);
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    let all: Vec<_> = files.iter().collect();
    for chunk in all.chunks(all.len().div_ceil(3)) {
        let entries = chunk
            .iter()
            .map(|(n, _)| ArchiveEntry::new_file(n))
            .collect();
        let readers = chunk
            .iter()
            .map(|(_, d)| SourceReader::new(std::io::Cursor::new(d.to_vec())))
            .collect();
        w.push_archive_entries(entries, readers).unwrap();
    }
    w.finish().unwrap();

    let blocks = Archive::open(&path).unwrap().blocks;
    assert!(blocks.len() >= 3, "{} blocks", blocks.len());
    for block in &blocks {
        let ids: Vec<_> = block.coders.iter().map(|c| c.encoder_method_id()).collect();
        assert_eq!(ids, [EncoderMethod::ID_ZSTD]);
    }
    path
}

fn extracts_in_place_and_kept(build: impl Fn(&Path) -> PathBuf) {
    let files = sample_files();

    let tmp = TempDir::new().unwrap();
    let archive = build(tmp.path());
    let before = snapshot(&archive);
    let (a, out) = (archive.to_str().unwrap(), tmp.path().join("kept"));
    let kept = hatchzip(
        &[
            "extract",
            a,
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            "0",
            "--keep-archive",
        ],
        &[("HATCHZIP_BATCH_ENTRIES", "1")],
    );
    assert_ok(&kept);
    assert_tree(&out, &files);
    assert_unchanged(&before);
    assert_no_side_files(&archive);

    // One unit per batch, so the archive is cut after each of them.
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

#[test]
fn zip_xz_written_here_extracts_in_place_and_kept() {
    let files = sample_files();
    extracts_in_place_and_kept(|d| zip_xz_of(d, &files));
}

#[test]
fn zip_xz_resumes_after_a_crash() {
    let files = sample_files();
    crash_and_resume(|d| zip_xz_of(d, &files), &files, &[0, 3, 20]);
}

#[test]
fn sevenz_zstd_written_here_extracts_in_place_and_kept() {
    let files = sample_files();
    extracts_in_place_and_kept(|d| sevenz_zstd_of(d, &files));
}

#[test]
fn sevenz_zstd_resumes_after_a_crash() {
    let files = sample_files();
    crash_and_resume(|d| sevenz_zstd_of(d, &files), &files, &[0, 1, 2]);
}
