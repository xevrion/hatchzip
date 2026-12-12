//! What every fuzz target shares. The parsers read archives from disk, so
//! each input is written to a file under the name the target gives it, then
//! taken through the same read-only path as `hatchzip test`: open, plan,
//! decode every unit, write nothing, and through the block report of
//! `hatchzip check`. Nothing here extracts, since extraction deletes its
//! input.
//!
//! An error is the expected answer to a damaged archive. Only a panic, a
//! crash, a hang or running out of memory is a finding.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use hatchzip_core::archive::storage::{Reads, Storage};
use hatchzip_core::session::{self, State};

/// Longer inputs are skipped. Every parser is reached far below this, and a
/// compressed tar is decoded whole while it opens, before anything can look
/// at its sizes, so this is what bounds that work: deflate expands at most
/// about 1032 to 1. Bzip2, xz and zstd have no such bound: a block of a few
/// hundred bytes that passes its check can decode to tens of megabytes, so
/// for them this only bounds how many such blocks fit.
pub const MAX_INPUT: usize = 256 * 1024;

/// Archives that declare more output than this are opened and planned but
/// not decoded. A few bytes can declare gigabytes, and decoding them would
/// only measure the decoder's speed until the fuzzer's timeout fires. Every
/// format's reader stops at the size its entry declares, so this bounds the
/// work.
const MAX_DECODED: u64 = 16 * 1024 * 1024;

/// One folder per process, so parallel fuzzing jobs never overwrite each
/// other's inputs.
fn folder() -> &'static PathBuf {
    static FOLDER: OnceLock<PathBuf> = OnceLock::new();
    FOLDER.get_or_init(|| {
        let folder = std::env::temp_dir().join(format!("hatchzip-fuzz-{}", std::process::id()));
        fs::create_dir_all(&folder).expect("creating the folder for fuzz inputs");
        folder
    })
}

/// Writes `data` to a file called `name` and checks it as `hatchzip test`
/// does, without a password. The name matters where the content alone does
/// not decide the format: a tar without the `ustar` magic, or a gzip stream
/// that only its name says holds a tar.
pub fn check(name: &str, data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let path = folder().join(name);
    fs::write(&path, data).expect("writing the fuzz input");
    let Ok((primary, paths)) = session::locate(&path) else {
        return;
    };
    let reads = Arc::new(Reads::default());
    let Ok(State::Fresh(job, _)) = session::open(
        &primary,
        &paths,
        session::Output::Default,
        None,
        false,
        None,
        &reads,
    ) else {
        return;
    };
    // The space check replays every unit's sizes and offsets, which is
    // where arithmetic on values straight from the archive lives. It is
    // left out for a compressed tar, whose plan first probes whether the
    // folder can punch holes by writing a scratch file.
    if !job.is_stream() {
        let _ = job.space_needed(true, false);
    }
    // What a front end asks before it extracts in place: the answer comes
    // from the index, block and frame tables the archive itself declared.
    let _ = job.in_place_refusal();
    // The LZMA2 chunk headers `check` follows in a large 7z block, here in
    // a block of any size, since no input is large.
    let _ = job.block_restarts(0, &|| false);
    if job.remaining_size() <= MAX_DECODED {
        let _ = job.verify(&|_: u64| {});
    }
}

/// Splits `data` into a small archive and a checksum file beside it, then
/// reads them as `hatchzip extract` and `check` do before touching anything:
/// the `.sfv` check, and finding and checking a SHA-256 file. The first byte
/// is the archive's length, so mutations move the split. The checksum bytes
/// are written under both names: each parser passes over the other's lines,
/// so one input reaches both.
pub fn checksums(data: &[u8]) {
    let Some((&len, rest)) = data.split_first() else {
        return;
    };
    if data.len() > MAX_INPUT {
        return;
    }
    let (archive, sums) = rest.split_at(usize::from(len).min(rest.len()));
    let path = folder().join("a.zip");
    fs::write(&path, archive).expect("writing the fuzz archive");
    fs::write(folder().join("a.zip.sfv"), sums).expect("writing the fuzz .sfv");
    fs::write(folder().join("a.zip.sha256"), sums).expect("writing the fuzz .sha256");
    let Ok(storage) = Storage::open(&path, false) else {
        return;
    };
    let _ = session::check_sfv(&storage, &|| false);
    if let Some(file) = session::find_checksum_file(&storage) {
        let _ = file.whole();
        let _ = file.volumes();
        let _ = file.check(&storage, &|| false);
    }
}

/// Salvage writes what it reads, so its inputs stay smaller than the rest:
/// deflate expands at most about 1032 to 1, which keeps each run's output
/// under about 16 MiB.
const MAX_SALVAGE_INPUT: usize = 16 * 1024;

/// Reads `data` as `hatchzip extract --salvage` does: the scan for local
/// headers from the front, then each entry decoded and checked into a fresh
/// output folder. Unlike the other targets this writes files, so it checks
/// afterwards that nothing appeared beside the output folder and removes it.
pub fn salvage(data: &[u8]) {
    if data.len() > MAX_SALVAGE_INPUT {
        return;
    }
    let path = folder().join("a.zip");
    let out = folder().join("out");
    fs::write(&path, data).expect("writing the fuzz input");
    if out.exists() {
        fs::remove_dir_all(&out).expect("clearing the output of the last run");
    }
    if let Ok(done) = hatchzip_core::salvage::salvage_zip(&path, Some(&out), 0) {
        assert_eq!(done.output, out, "salvage wrote to another folder");
    }
    let mut beside: Vec<_> = fs::read_dir(folder())
        .expect("listing the fuzz folder")
        .map(|e| e.expect("listing the fuzz folder").file_name())
        .collect();
    beside.sort();
    assert!(
        beside.iter().all(|n| n == "a.zip" || n == "out"),
        "salvage wrote outside its output folder: {beside:?}"
    );
    let _ = fs::remove_dir_all(&out);
}

/// Reads `data` as an `.xz` container alone, with no tar behind it: the
/// index, the block headers and their filter chains, a resumed run's parse
/// from block headers with everything before them zeroed, and every block
/// decoded and checked when the blocks declare at most `MAX_DECODED` bytes.
pub fn xz(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    hatchzip_core::archive::tarxz::fuzz_container(data, MAX_DECODED);
}
