//! A single `.xz` or `.zst` file that holds one file, not a tar: a disk
//! image, a dump. It extracts to one file named after the archive, front to
//! back, with the blocks or frames behind the decoder punched away. Killed at
//! every step of a resume point, resumed, and compared byte for byte;
//! damaged; freed from inside when it is one xz block or zstd frame;
//! refused in place when it carries no checks.
//!
//! `HATCHZIP_STREAM_STEP` shrinks the step between resume points to 256 KiB,
//! so with 1 MiB blocks and frames nearly every boundary is one of them.

mod common;

use std::fs;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use common::*;
use lzma_rust2::{CheckType, XzOptions, XzWriter};
use tempfile::TempDir;

const STEP: &str = "262144";
const CHUNK: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
enum Codec {
    Xz,
    Zstd,
    /// Zstd frames whose headers give their content size, so the file's
    /// size is known without a counting pass.
    ZstdSized,
    /// Several gzip members, one per three chunks, each with deflate block
    /// boundaries inside: points fall at both.
    Gz,
    /// Several bzip2 streams of 100 kB blocks, one stream per three chunks.
    Bz2,
}

const CODECS: [Codec; 5] = [
    Codec::Xz,
    Codec::Zstd,
    Codec::ZstdSized,
    Codec::Gz,
    Codec::Bz2,
];

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Codec::Xz => "disk.img.xz",
            Codec::Zstd | Codec::ZstdSized => "disk.img.zst",
            Codec::Gz => "disk.img.gz",
            Codec::Bz2 => "disk.img.bz2",
        }
    }

    /// The codec a resume point names.
    fn kind(self) -> &'static str {
        match self {
            Codec::Xz => "xz",
            Codec::Zstd | Codec::ZstdSized => "zstd",
            Codec::Gz => "gzip",
            Codec::Bz2 => "bzip2",
        }
    }

    /// The format `list`, `check` and the journal name.
    fn format(self) -> &'static str {
        match self {
            Codec::Xz => "xz",
            Codec::Zstd | Codec::ZstdSized => "zst",
            Codec::Gz => "gz",
            Codec::Bz2 => "bz2",
        }
    }

    /// `data` in pieces of `chunk` decoded bytes (one piece for
    /// `usize::MAX`), each with a check unless `check` is false.
    fn compress(self, data: &[u8], chunk: usize, check: bool) -> Vec<u8> {
        match self {
            Codec::Xz => {
                let mut opts = XzOptions::with_preset(0);
                opts.set_block_size(NonZeroU64::new(chunk as u64).filter(|_| chunk != usize::MAX));
                if !check {
                    opts.set_check_sum_type(CheckType::None);
                }
                let mut w = XzWriter::new(Vec::new(), opts).unwrap();
                w.write_all(data).unwrap();
                w.finish().unwrap()
            }
            Codec::Zstd | Codec::ZstdSized => {
                let mut out = Vec::new();
                // An empty file is still one frame.
                let parts: Vec<&[u8]> = match data {
                    [] => vec![data],
                    _ => data.chunks(chunk).collect(),
                };
                for part in parts {
                    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
                    enc.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(check))
                        .unwrap();
                    if matches!(self, Codec::ZstdSized) {
                        enc.set_pledged_src_size(Some(part.len() as u64)).unwrap();
                    }
                    enc.write_all(part).unwrap();
                    out.extend_from_slice(&enc.finish().unwrap());
                }
                out
            }
            Codec::Gz | Codec::Bz2 => {
                let mut out = Vec::new();
                let pieces: Vec<&[u8]> = match data {
                    [] => vec![data],
                    _ => data.chunks(chunk.saturating_mul(3)).collect(),
                };
                for piece in pieces {
                    if matches!(self, Codec::Gz) {
                        let mut enc =
                            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
                        enc.write_all(piece).unwrap();
                        out.extend_from_slice(&enc.finish().unwrap());
                    } else {
                        let mut enc =
                            bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::new(1));
                        enc.write_all(piece).unwrap();
                        out.extend_from_slice(&enc.finish().unwrap());
                    }
                }
                out
            }
        }
    }

    fn build(self, dir: &Path, data: &[u8]) -> PathBuf {
        let path = dir.join(self.name());
        fs::write(&path, self.compress(data, CHUNK, true)).unwrap();
        path
    }
}

/// Half noise, half zeros, as a disk image is: the zeros compress to
/// almost nothing, so the output runs far ahead of the archive there.
fn image() -> Vec<u8> {
    let mut data = noise(4_000_000, 91);
    data.resize(7_000_000, 0);
    data.extend_from_slice(&noise(1_234_567, 92));
    data
}

fn stream_env<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut env = vec![("HATCHZIP_STREAM_STEP", STEP)];
    env.extend_from_slice(extra);
    env
}

fn keep(archive: &Path, out: &Path) -> std::process::Output {
    hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-archive",
            "--keep-free",
            "0",
            "--yes",
        ],
        &[],
    )
}

/// The output folder holds exactly the one file, equal to `data`.
fn assert_file(out: &Path, data: &[u8]) {
    let names: Vec<_> = fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["disk.img"], "the output folder holds {names:?}");
    assert!(
        fs::read(out.join("disk.img")).unwrap() == data,
        "disk.img differs"
    );
}

#[test]
fn several_blocks_or_frames_extract_in_place() {
    let data = image();
    for codec in CODECS {
        let tmp = TempDir::new().unwrap();
        let archive = codec.build(tmp.path(), &data);
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_file(&out, &data);
        assert_consumed(&archive);
    }
}

/// The file gets the compressed file's modification time, as `gzip -d`,
/// `bzip2 -d`, `xz -d` and `zstd -d` give it. Freeing space changes the
/// archive's own time, so a run that goes on after that takes it from the
/// journal.
#[test]
fn the_file_keeps_the_archives_modification_time() {
    let data = image();
    let secs = 1_046_676_400; // 2003-03-03
    // With a fraction, in steps of 100 ns, which every system here stores.
    let time = std::time::UNIX_EPOCH + std::time::Duration::new(secs, 123_456_700);
    for codec in CODECS {
        for run in ["kept", "in place", "resumed"] {
            let tmp = TempDir::new().unwrap();
            let archive = codec.build(tmp.path(), &data);
            fs::File::options()
                .write(true)
                .open(&archive)
                .unwrap()
                .set_modified(time)
                .unwrap();
            let out = tmp.path().join("out");
            if run == "resumed" {
                let crash = [
                    ("HATCHZIP_CRASH_AT", "stream-after-punch"),
                    ("HATCHZIP_CRASH_AFTER", "1"),
                ];
                assert!(aborted(&extract(&archive, &out, &stream_env(&crash))));
                let now = fs::metadata(&archive).unwrap().modified().unwrap();
                assert_ne!(now, time, "{codec:?}: nothing was freed");
            }
            assert_ok(&match run {
                "kept" => keep(&archive, &out),
                _ => extract(&archive, &out, &stream_env(&[])),
            });
            assert_file(&out, &data);
            let found = fs::metadata(out.join("disk.img")).unwrap().modified();
            assert_eq!(found.unwrap(), time, "{codec:?} {run}");
        }
    }
}

/// With no `-o`, the file is written next to its archive, as `xz -d`
/// writes it, and the archive is freed in place as usual.
#[test]
fn the_default_output_is_next_to_the_archive() {
    let data = image();
    for codec in [Codec::Xz, Codec::Zstd, Codec::Gz, Codec::Bz2] {
        let tmp = TempDir::new().unwrap();
        let archive = codec.build(tmp.path(), &data);
        assert_ok(&default_run(&archive, &[], &stream_env(&[])));
        assert_consumed(&archive);
        assert_file(tmp.path(), &data);
    }
}

/// A file already at that name is the person's: it is refused as any entry
/// in the way is, with nothing changed, and the usual choices apply.
#[test]
fn a_file_already_next_to_the_archive_is_not_replaced_unasked() {
    let data = image();
    let tmp = TempDir::new().unwrap();
    let archive = Codec::Xz.build(tmp.path(), &data);
    let original = fs::read(&archive).unwrap();
    let theirs = tmp.path().join("disk.img");
    fs::write(&theirs, b"mine").unwrap();
    let refused = default_run(&archive, &[], &[]);
    assert!(!refused.status.success());
    assert_eq!(fs::read(&theirs).unwrap(), b"mine");
    assert_eq!(fs::read(&archive).unwrap(), original);
    assert_no_side_files(&archive);

    assert_ok(&default_run(&archive, &["--skip-existing"], &[]));
    assert_eq!(fs::read(&theirs).unwrap(), b"mine");

    let archive = Codec::Xz.build(tmp.path(), &data);
    assert_ok(&default_run(&archive, &["--replace"], &stream_env(&[])));
    assert!(fs::read(&theirs).unwrap() == data);
    assert_consumed(&archive);
}

fn default_run(archive: &Path, extra: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut args = vec![
        "extract",
        archive.to_str().unwrap(),
        "--keep-free",
        "0",
        "--yes",
    ];
    args.extend_from_slice(extra);
    hatchzip(&args, env)
}

#[test]
fn list_and_check_show_the_one_file() {
    let data = image();
    for codec in CODECS {
        let tmp = TempDir::new().unwrap();
        let archive = codec.build(tmp.path(), &data);
        let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);
        assert_ok(&run);
        let doc: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        let result = &doc["archives"][0];
        let entries = result["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{codec:?}: {result}");
        assert_eq!(entries[0]["path"], "disk.img", "{codec:?}");
        assert_eq!(entries[0]["kind"], "file", "{codec:?}");
        assert_eq!(entries[0]["size_bytes"], data.len() as u64, "{codec:?}");
        assert_json_listing(&archive, &archive);

        let run = hatchzip(&["check", archive.to_str().unwrap(), "--json"], &[]);
        assert_ok(&run);
        let doc: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        let result = &doc["archives"][0];
        assert_eq!(result["format"], codec.format(), "{codec:?}");
        assert_eq!(result["entry_count"], 1, "{codec:?}");
        let plan = &result["space_plan"];
        assert!(
            plan["in_place_refusal_reason"].is_null(),
            "{codec:?}: {doc}"
        );
        assert_eq!(plan["fits_in_place"], true, "{codec:?}: {doc}");
    }
}

/// One xz block is freed from inside as it decodes, between its LZMA2
/// chunks, and survives a crash after a point inside it.
#[test]
fn one_xz_block_extracts_in_place_from_inside_it() {
    let data = image();
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join(Codec::Xz.name());
    fs::write(&archive, Codec::Xz.compress(&data, usize::MAX, true)).unwrap();
    let out = tmp.path().join("out");
    let env = [("HATCHZIP_STREAM_STEP", STEP)];
    let crashed = extract(
        &archive,
        &out,
        &[
            ("HATCHZIP_STREAM_STEP", STEP),
            ("HATCHZIP_CRASH_AT", "stream-after-punch"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert!(!crashed.status.success());
    assert_ok(&extract(&archive, &out, &env));
    assert_file(&out, &data);
    assert_no_side_files(&archive);
}

/// One zstd frame, with or without its size in the header, is freed from
/// inside as it decodes, between its blocks, survives a crash after a point
/// inside it, and extracts when kept.
#[test]
fn one_frame_extracts_in_place_from_inside_it_and_when_kept() {
    let data = image();
    for codec in [Codec::Zstd, Codec::ZstdSized] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join(codec.name());
        fs::write(&archive, codec.compress(&data, usize::MAX, true)).unwrap();
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("in-place");
        let crashed = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_STREAM_STEP", STEP),
                ("HATCHZIP_CRASH_AT", "stream-after-punch"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ],
        );
        assert!(!crashed.status.success(), "{codec:?}");
        assert_ok(&extract(&archive, &out, &stream_env(&[])));
        assert_file(&out, &data);
        assert_no_side_files(&archive);

        fs::write(&archive, &original).unwrap();
        let out = tmp.path().join("out");
        assert_ok(&keep(&archive, &out));
        assert_file(&out, &data);
        assert_eq!(fs::read(&archive).unwrap(), original);
        assert_no_side_files(&archive);
    }
}

#[test]
fn blocks_or_frames_without_a_check_are_refused_in_place() {
    let data = image();
    for codec in [Codec::Xz, Codec::Zstd] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join(codec.name());
        fs::write(&archive, codec.compress(&data, CHUNK, false)).unwrap();
        let original = fs::read(&archive).unwrap();
        let out = tmp.path().join("out");
        let refused = extract(&archive, &out, &[]);
        assert!(!refused.status.success(), "{codec:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("check"), "{codec:?}: {stderr}");
        assert_eq!(fs::read(&archive).unwrap(), original);

        assert_ok(&keep(&archive, &out));
        assert_file(&out, &data);
    }
}

/// A file of zeros as short as an empty tar is still one file under a bare
/// name: its zeros are extracted, so neither it nor its length is lost.
#[test]
fn a_short_file_of_zeros_is_extracted_as_a_file() {
    for codec in CODECS {
        let tmp = TempDir::new().unwrap();
        let ext = codec.format();
        let archive = tmp.path().join(format!("blank.img.{ext}"));
        fs::write(&archive, codec.compress(&[0u8; 4096], usize::MAX, true)).unwrap();
        let out = tmp.path().join("out");
        // One block or frame is kept by xz and zstd, so keep it for all.
        assert_ok(&keep(&archive, &out));
        assert_eq!(
            fs::read(out.join("blank.img")).unwrap(),
            [0u8; 4096],
            "{codec:?}"
        );
    }
}

/// An empty file has nothing to free, so even one block extracts in place.
#[test]
fn an_empty_file_extracts_in_place() {
    for codec in [Codec::Xz, Codec::ZstdSized, Codec::Gz, Codec::Bz2] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join(codec.name());
        fs::write(&archive, codec.compress(b"", usize::MAX, true)).unwrap();
        let out = tmp.path().join("out");
        assert_ok(&extract(&archive, &out, &[]));
        assert_file(&out, b"");
        assert_consumed(&archive);
    }
}

#[test]
fn damage_is_refused_before_anything_is_touched() {
    let data = image();
    for codec in CODECS {
        let tmp = TempDir::new().unwrap();
        let good = codec.compress(&data, CHUNK, true);
        let mut flipped = good.clone();
        let at = flipped.len() / 3;
        flipped[at] ^= 0x55;
        let mut truncated = good.clone();
        truncated.truncate(good.len() - 40);
        for (what, bytes) in [("flipped", flipped), ("truncated", truncated)] {
            let archive = tmp.path().join(format!("{what}-{}", codec.name()));
            fs::write(&archive, &bytes).unwrap();
            let out = tmp.path().join(format!("{what}-out"));
            let run = extract(&archive, &out, &[]);
            assert!(!run.status.success(), "{codec:?} {what}");
            assert_eq!(
                run.status.code(),
                Some(4),
                "{codec:?} {what}: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            assert_eq!(fs::read(&archive).unwrap(), bytes, "{codec:?} {what}");
            assert!(!out.exists(), "{codec:?} {what}: output was created");
            assert_no_side_files(&archive);
        }
    }
}

/// A point in the middle of a hole must cover real, readable zeros, even
/// when no later data has extended the file yet.
#[test]
fn sparse_image_resumes_in_a_zero_run() {
    use fs4::FileExt;
    use sha2::{Digest, Sha256};

    let mut data = vec![0; 2 * CHUNK + 13];
    data.extend(noise(CHUNK, 91));
    data.resize(8 * CHUNK + 87, 0);
    data.extend(noise(CHUNK, 92));
    data.resize(12 * CHUNK + 119, 0);
    let digest = Sha256::digest(&data);
    for kept in [true, false] {
        let tmp = TempDir::new().unwrap();
        let archive = Codec::Xz.build(tmp.path(), &data);
        let out = tmp.path().join("out");
        // What the run that finished said, for an allocation failure.
        let last = if kept {
            let original = fs::read(&archive).unwrap();
            let check = hatchzip(
                &[
                    "check",
                    archive.to_str().unwrap(),
                    "--json",
                    "--keep-archive",
                ],
                &[],
            );
            assert_ok(&check);
            let doc: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
            let plan = &doc["archives"][0]["space_plan"];
            assert!(plan["needed_bytes"].as_u64().unwrap() >= data.len() as u64);
            let run = keep(&archive, &out);
            assert_ok(&run);
            assert_eq!(fs::read(&archive).unwrap(), original);
            run
        } else {
            let crash = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", "stream-after-journal"),
                    ("HATCHZIP_CRASH_AFTER", "4"),
                ]),
            );
            assert!(aborted(&crash), "{crash:?}");
            let n = journal(&archive)["resume"]["written"].as_u64().unwrap() as usize;
            assert!((4 * CHUNK..8 * CHUNK).contains(&n), "point at {n}");
            let part = out.join("disk.img.hatchzip-part");
            assert!(fs::read(part).unwrap() == data[..n]);
            let run = extract(&archive, &out, &stream_env(&[]));
            assert_ok(&run);
            assert_consumed(&archive);
            run
        };
        let path = out.join("disk.img");
        let file = fs::File::open(&path).unwrap();
        assert_eq!(file.metadata().unwrap().len(), data.len() as u64);
        assert_eq!(Sha256::digest(fs::read(path).unwrap()), digest);
        if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some() {
            let used = file.allocated_size().unwrap();
            // More than the test below allows: with other tests writing,
            // this was about 1 MiB over its data on APFS, before the run
            // gave back what is past a file's end (see #715).
            assert!(
                used < 4 * CHUNK as u64,
                "{used} bytes allocated, kept={kept}, stderr:\n{}",
                String::from_utf8_lossy(&last.stderr)
            );
        }
    }
}

/// What a sparse image may allocate beyond its data: a few partial units
/// at the edges of its zero runs, on NTFS 64 KiB each.
const SPARSE_SLACK: u64 = 8 * 65_536;

/// Wherever a run stops, the resumed image allocates no more than its data.
/// At a point on a unit boundary the file ends in a hole the stopped run
/// punched, and on APFS the next append backs all of it with blocks again.
/// Unaligned points, including ones a later sync is cut back to, keep
/// their partial unit as data. The last 87 bytes would take 1 MiB on APFS
/// when the disk is busy, if the run did not give back what is past the end.
#[test]
fn sparse_image_resumes_without_backing_old_holes() {
    use fs4::FileExt;
    use sha2::{Digest, Sha256};

    let mut data = noise(CHUNK, 93);
    data.resize(5 * CHUNK, 0);
    data.extend(noise(CHUNK / 2, 94));
    data.resize(8 * CHUNK + 87, 0);
    let digest = Sha256::digest(&data);
    // Blocks of whole MiB put a point at the end of the first run, right
    // before data. The others put every point off the unit grid.
    for block in [CHUNK, CHUNK + 1000] {
        let compressed = Codec::Xz.compress(&data, block, true);
        for at in ["stream-after-journal", "stream-after-sync"] {
            for after in 0.. {
                let what = format!("block {block}, {at} {after}");
                let tmp = TempDir::new().unwrap();
                let archive = tmp.path().join(Codec::Xz.name());
                fs::write(&archive, &compressed).unwrap();
                let out = tmp.path().join("out");
                let after = after.to_string();
                let crash = extract(
                    &archive,
                    &out,
                    &stream_env(&[("HATCHZIP_CRASH_AT", at), ("HATCHZIP_CRASH_AFTER", &after)]),
                );
                if !aborted(&crash) {
                    assert_ok(&crash);
                    assert!(after != "0", "{what}: never stopped");
                    break;
                }
                let resume = extract(&archive, &out, &stream_env(&[]));
                assert_ok(&resume);
                assert_consumed(&archive);
                let path = out.join("disk.img");
                assert_eq!(Sha256::digest(fs::read(&path).unwrap()), digest, "{what}");
                if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some() {
                    let used = fs::File::open(&path).unwrap().allocated_size().unwrap();
                    if let (Some(probe), true) = (
                        std::env::var_os("PROBE_EXTENTS"),
                        used > 3 * CHUNK as u64 / 2 + 100_000,
                    ) {
                        eprintln!("PROBE {what}: {used}");
                        for wait in [0, 3] {
                            std::thread::sleep(std::time::Duration::from_secs(wait));
                            let o = std::process::Command::new("python3")
                                .arg(&probe)
                                .arg(&path)
                                .output()
                                .unwrap();
                            eprintln!("{}", String::from_utf8_lossy(&o.stdout));
                        }
                    }
                    assert!(
                        used <= 3 * CHUNK as u64 / 2 + SPARSE_SLACK,
                        "{what}: {used} bytes allocated, crash stderr:\n{}\nresume stderr:\n{}",
                        String::from_utf8_lossy(&crash.stderr),
                        String::from_utf8_lossy(&resume.stderr)
                    );
                }
            }
        }
    }
}

fn journal(archive: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(&side_files(archive)[0]).unwrap()).unwrap()
}

/// Bytes the archive occupies on disk, where the system can say.
#[cfg(unix)]
fn allocated(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(fs::metadata(path).ok()?.blocks() * 512)
}

#[cfg(not(unix))]
fn allocated(_path: &Path) -> Option<u64> {
    None
}

/// What a crashed run must leave: the archive at its full length, every
/// byte from the journaled point on untouched, the point inside the one
/// file, and with `punched`, the space before it given back.
fn check_crashed(codec: Codec, archive: &Path, original: &[u8], punched: bool, what: &str) {
    let now = fs::read(archive).unwrap();
    assert_eq!(
        now.len(),
        original.len(),
        "{what}: the archive was truncated"
    );
    let j = journal(archive);
    assert_eq!(j["format"], codec.format(), "{what}");
    let Some(bit) = j["resume"]["bit"].as_u64() else {
        assert!(now == original, "{what}: changed with no resume point");
        return;
    };
    let stream = &j["resume"]["stream"];
    // A gzip point leaves its kind out, as journals from before the other
    // codecs had none.
    let kind = stream["kind"].as_str().unwrap_or("gzip");
    assert_eq!(kind, codec.kind(), "{what}");
    assert_eq!(stream["at"]["file"]["path"], "disk.img", "{what}");
    assert_eq!(stream["at"]["file"]["data_start"], 0, "{what}");
    assert_eq!(stream["tar_pos"], j["resume"]["written"], "{what}");
    let byte = (bit / 8) as usize;
    assert!(
        now[byte..] == original[byte..],
        "{what}: changed past the point"
    );
    if punched
        && std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some()
        && let Some(used) = allocated(archive)
    {
        let before = (original.len() as u64).next_multiple_of(4096);
        assert!(
            used + byte as u64 <= before + 2 * 65_536,
            "{what}: {used} of {} bytes still allocated past a punch to {byte}",
            original.len()
        );
    }
}

#[test]
fn runs_survive_a_crash_at_every_step_of_a_point() {
    let data = image();
    for codec in CODECS {
        for point in [
            "stream-after-sync",
            "stream-after-journal",
            "stream-after-punch",
        ] {
            for after in [0u32, 1, 3] {
                let tmp = TempDir::new().unwrap();
                let archive = codec.build(tmp.path(), &data);
                let original = fs::read(&archive).unwrap();
                let out = tmp.path().join("out");
                let after_s = after.to_string();
                let what = format!("{codec:?} {point}#{after}");
                let crashed = extract(
                    &archive,
                    &out,
                    &stream_env(&[
                        ("HATCHZIP_CRASH_AT", point),
                        ("HATCHZIP_CRASH_AFTER", &after_s),
                    ]),
                );
                assert!(!crashed.status.success(), "{what} should have crashed");
                check_crashed(
                    codec,
                    &archive,
                    &original,
                    point == "stream-after-punch",
                    &what,
                );
                assert_ok(&extract(&archive, &out, &stream_env(&[])));
                assert_file(&out, &data);
                assert_consumed(&archive);
            }
        }
    }
}

/// Crashing again and again inside the one file loses nothing: every
/// resumed run goes on from the last point the previous one made durable.
#[test]
fn crashing_again_and_again_is_harmless() {
    let data = image();
    for codec in [Codec::Xz, Codec::Zstd, Codec::Gz, Codec::Bz2] {
        let tmp = TempDir::new().unwrap();
        let archive = codec.build(tmp.path(), &data);
        let out = tmp.path().join("out");
        let mut last = 0;
        for round in 0..4 {
            let crashed = extract(
                &archive,
                &out,
                &stream_env(&[
                    ("HATCHZIP_CRASH_AT", "stream-after-punch"),
                    ("HATCHZIP_CRASH_AFTER", "1"),
                ]),
            );
            if crashed.status.success() {
                break;
            }
            let written = journal(&archive)["resume"]["written"].as_u64().unwrap();
            assert!(written > last, "{codec:?} round {round}: no progress");
            last = written;
        }
        if archive.exists() {
            assert_ok(&extract(&archive, &out, &stream_env(&[])));
        }
        assert_file(&out, &data);
        assert_consumed(&archive);
    }
}

/// Once a block was punched, the archive can't be put back. Before the
/// first point nothing was released, and restore leaves the archive.
#[test]
fn restore_refuses_only_once_something_was_freed() {
    let data = image();
    for codec in [Codec::Xz, Codec::Zstd] {
        for (point, refused) in [("stream-after-punch", true), ("stream-after-sync", false)] {
            let tmp = TempDir::new().unwrap();
            let archive = codec.build(tmp.path(), &data);
            let original = fs::read(&archive).unwrap();
            let out = tmp.path().join("out");
            let crash = stream_env(&[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "0")]);
            assert!(!extract(&archive, &out, &crash).status.success());
            let run = hatchzip(
                &[
                    "restore",
                    archive.to_str().unwrap(),
                    "-o",
                    out.to_str().unwrap(),
                ],
                &[],
            );
            if refused {
                assert!(!run.status.success(), "{codec:?}: restore should refuse");
            } else {
                assert_ok(&run);
                assert_eq!(fs::read(&archive).unwrap(), original);
                assert_no_side_files(&archive);
            }
            assert_ok(&extract(&archive, &out, &stream_env(&[])));
            assert_file(&out, &data);
            assert_consumed(&archive);
        }
    }
}

/// A journal whose point names another file, or claims more than the
/// container holds, is refused before the archive is touched.
#[test]
fn a_journal_that_does_not_match_the_archive_is_refused() {
    let data = image();
    for codec in [Codec::Xz, Codec::ZstdSized] {
        for tamper in ["path", "size", "written"] {
            let tmp = TempDir::new().unwrap();
            let archive = codec.build(tmp.path(), &data);
            let out = tmp.path().join("out");
            let crash = stream_env(&[
                ("HATCHZIP_CRASH_AT", "stream-after-journal"),
                ("HATCHZIP_CRASH_AFTER", "1"),
            ]);
            assert!(!extract(&archive, &out, &crash).status.success());
            let path = side_files(&archive)[0].clone();
            let mut j = journal(&archive);
            let file = &mut j["resume"]["stream"]["at"]["file"];
            match tamper {
                "path" => file["path"] = "../escape".into(),
                "size" => file["size"] = (data.len() as u64 + 1).into(),
                _ => {
                    let w = j["resume"]["written"].as_u64().unwrap() + 4096;
                    j["resume"]["written"] = w.into();
                    j["resume"]["stream"]["tar_pos"] = w.into();
                }
            }
            fs::write(&path, serde_json::to_vec(&j).unwrap()).unwrap();
            let before = fs::read(&archive).unwrap();
            let run = extract(&archive, &out, &stream_env(&[]));
            assert!(!run.status.success(), "{codec:?} {tamper}: resumed");
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(
                stderr.contains("inconsistent"),
                "{codec:?} {tamper}: {stderr}"
            );
            assert_eq!(fs::read(&archive).unwrap(), before, "{codec:?} {tamper}");
        }
    }
}

fn format_of(archive: &Path) -> String {
    let run = hatchzip(&["list", archive.to_str().unwrap(), "--json"], &[]);
    let doc: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap_or_default();
    doc["archives"][0]["format"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A tar under a bare `.xz` or `.zst` name is recognised by its header, not
/// by whether the tar parser takes it: one whose first entry the parser
/// refuses is refused as before, never extracted as one file and deleted.
#[test]
fn a_tar_whose_first_entry_is_refused_stays_a_tar() {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::GNUSparse);
    h.set_size(4096);
    h.set_mode(0o644);
    let mut b = tar::Builder::new(Vec::new());
    b.append_data(&mut h, "sparse.bin", &[7u8; 4096][..])
        .unwrap();
    let tar = b.into_inner().unwrap();
    for codec in [Codec::Xz, Codec::Zstd, Codec::Gz, Codec::Bz2] {
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join(format!("backup.{}", codec.format()));
        let bytes = codec.compress(&tar, CHUNK, true);
        fs::write(&archive, &bytes).unwrap();
        let out = tmp.path().join("out");
        let run = extract(&archive, &out, &[]);
        assert!(!run.status.success(), "{codec:?}: extracted");
        assert_eq!(fs::read(&archive).unwrap(), bytes, "{codec:?}: changed");
        assert!(
            !out.join("backup").exists(),
            "{codec:?}: extracted as one file"
        );
        assert_no_side_files(&archive);
    }
}

/// An old tar has no `ustar` mark and is still a tar under a bare name. An
/// empty tar is nothing but zeros, so under a bare name it is one file of
/// zeros, which loses nothing; under a tar name it is a tar. Zeros before
/// data, as an ISO starts, are one file.
#[test]
fn old_tars_are_tars_and_zeros_are_one_file_unless_named_tar() {
    let empty = tar::Builder::new(Vec::new()).into_inner().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_old();
    h.set_size(5);
    h.set_mode(0o644);
    b.append_data(&mut h, "old.txt", &b"hello"[..]).unwrap();
    let old = b.into_inner().unwrap();
    let mut iso = vec![0u8; 32 * 1024];
    iso.extend_from_slice(&noise(200_000, 3));
    for codec in [Codec::Xz, Codec::Zstd, Codec::Gz, Codec::Bz2] {
        let raw_name = codec.format();
        let tar_name = format!("tar.{raw_name}");
        let tar_name = tar_name.as_str();
        let tmp = TempDir::new().unwrap();
        for (what, data, expected) in [
            ("empty", &empty, raw_name),
            ("old", &old, tar_name),
            ("iso", &iso, raw_name),
        ] {
            let archive = tmp.path().join(format!("{what}.{raw_name}"));
            fs::write(&archive, codec.compress(data, CHUNK, true)).unwrap();
            assert_eq!(format_of(&archive), expected, "{codec:?} {what}");
        }
        let named = tmp.path().join(format!("empty.{tar_name}"));
        fs::write(&named, codec.compress(&empty, CHUNK, true)).unwrap();
        assert_eq!(format_of(&named), tar_name, "{codec:?} named empty tar");
    }
}

/// xz blocks checked with SHA-256 are verified like CRC-64 ones, so a file
/// of several such blocks extracts in place.
#[test]
fn sha256_checked_blocks_extract_in_place() {
    let data = image();
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join(Codec::Xz.name());
    let mut opts = XzOptions::with_preset(0);
    opts.set_block_size(NonZeroU64::new(CHUNK as u64));
    opts.set_check_sum_type(CheckType::Sha256);
    let mut w = XzWriter::new(Vec::new(), opts).unwrap();
    w.write_all(&data).unwrap();
    fs::write(&archive, w.finish().unwrap()).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &stream_env(&[])));
    assert_file(&out, &data);
    assert_consumed(&archive);
}

/// The output folder is the one the archive and its progress files are in;
/// a crash at any step of a point resumes there and touches nothing else.
#[test]
fn a_crash_next_to_the_archive_resumes_there() {
    let data = image();
    for point in [
        "stream-after-sync",
        "stream-after-journal",
        "stream-after-punch",
    ] {
        let tmp = TempDir::new().unwrap();
        let archive = Codec::Xz.build(tmp.path(), &data);
        let neighbour = tmp.path().join("notes.txt");
        fs::write(&neighbour, b"leave me").unwrap();
        let crash = stream_env(&[("HATCHZIP_CRASH_AT", point), ("HATCHZIP_CRASH_AFTER", "1")]);
        assert!(
            !default_run(&archive, &[], &crash).status.success(),
            "{point}"
        );
        assert_ok(&default_run(&archive, &[], &stream_env(&[])));
        assert_consumed(&archive);
        assert!(
            fs::read(tmp.path().join("disk.img")).unwrap() == data,
            "{point}"
        );
        assert_eq!(fs::read(&neighbour).unwrap(), b"leave me", "{point}");
    }
}
