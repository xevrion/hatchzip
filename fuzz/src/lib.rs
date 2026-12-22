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
use hatchzip_core::journal::{Journal, Paths};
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
        let _ = job.space_needed(true, false, 4096);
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

/// Loads `data` as a saved UnRAR decoder and the packed data it decodes
/// next; see `archive::rar::snapshot::fuzz_restore` for the layout and what
/// it asserts.
#[cfg(feature = "rar")]
pub fn rar_restore(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    hatchzip_core::archive::fuzz_rar_restore(&folder().join("restore.rar"), data);
}

/// Splits `data` into names at NUL bytes and runs the ZIP name encoding
/// detection over those that are not UTF-8, then reads every name in each
/// encoding; see `archive::names::fuzz` for what it asserts.
pub fn names(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    hatchzip_core::archive::names::fuzz(data);
}

/// Stands in the journal for the folder the input is written to, which
/// differs per process, so a journal can name the archive beside it.
const DIR: &str = "@DIR@";
/// Stand in the journal for the CRC-32s of the saved index and the folders
/// file, which a mutation would almost never get right by chance.
const TAIL_CRC: &str = "@TAIL_CRC@";
const FOLDERS_CRC: &str = "@FOLDERS_CRC@";

/// Takes `data` as the progress files of an extraction of `a.zip` cut short:
/// three little-endian `u16` lengths, then the journal, the saved index and
/// the folders file, and the archive in the rest. Each is written next to
/// `a.zip`, then read as a resume reads them, without write access:
/// `Journal::load`, the folders file, and `session::open`, which on a
/// journal it accepts plans the rest of the run and is then verified as
/// `hatchzip test` would.
///
/// A journal is a file next to the archive, which anyone who could put the
/// archive there could have written. Whatever loads must load the same way
/// again once saved, as every commit of a resumed run saves it, and what
/// `Journal::load` refuses `session::open` must refuse too, never take for
/// a fresh extraction.
pub fn journal(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let Some((lengths, rest)) = data.split_first_chunk::<6>() else {
        return;
    };
    let len = |i: usize| usize::from(u16::from_le_bytes([lengths[i], lengths[i + 1]]));
    let (journal, rest) = rest.split_at(len(0).min(rest.len()));
    let (tail, rest) = rest.split_at(len(2).min(rest.len()));
    let (folders, archive) = rest.split_at(len(4).min(rest.len()));

    let dir = folder();
    let path = dir.join("a.zip");
    let paths = Paths::for_archive(&path);
    let quoted = serde_json::to_string(&dir.to_string_lossy()).expect("quoting the fuzz folder");
    let journal = String::from_utf8_lossy(journal)
        .replace(DIR, &quoted[1..quoted.len() - 1])
        .replace(TAIL_CRC, &crc32fast::hash(tail).to_string())
        .replace(FOLDERS_CRC, &crc32fast::hash(folders).to_string());
    fs::write(&path, archive).expect("writing the fuzz archive");
    fs::write(&paths.journal, journal).expect("writing the fuzz journal");
    fs::write(&paths.tail, tail).expect("writing the fuzz saved index");
    fs::write(&paths.folders, folders).expect("writing the fuzz folders file");

    let loaded = Journal::load(&paths);
    if let Ok((journal, _)) = &loaded {
        let _ = journal.check_folders(&paths);
    }
    let reads = Arc::new(Reads::default());
    let opened = session::open(
        &path,
        &paths,
        session::Output::Default,
        None,
        false,
        None,
        &reads,
    );
    match (&loaded, &opened) {
        (Err(_), Ok(State::Fresh(..))) => {
            panic!("a journal that does not load was passed over for a fresh extraction")
        }
        (Err(_), Ok(_)) => panic!("a journal that does not load was resumed"),
        _ => {}
    }
    if let Ok(State::Resume(job, _)) = &opened {
        let _ = job.in_place_refusal();
        if job.remaining_size() <= MAX_DECODED {
            let _ = job.verify(&|_: u64| {});
        }
    }

    // Without write access nothing is made, moved or deleted, whatever the
    // journal says: not the output folder, not a replaced files folder.
    let mut beside: Vec<_> = fs::read_dir(dir)
        .expect("listing the fuzz folder")
        .map(|e| e.expect("listing the fuzz folder").file_name())
        .collect();
    beside.sort();
    assert_eq!(
        beside,
        [
            "a.zip",
            "a.zip.hatchzip",
            "a.zip.hatchzip-folders",
            "a.zip.hatchzip-tail"
        ],
        "a resume without write access changed the folder"
    );

    let Ok((journal, _)) = loaded else {
        return;
    };
    let before = serde_json::to_value(&journal).expect("serializing a loaded journal");
    journal.save(&paths).expect("saving a loaded journal");
    let (again, _) = Journal::load(&paths)
        .unwrap_or_else(|e| panic!("a journal that loaded does not load once saved: {e:#}"));
    let after = serde_json::to_value(&again).expect("serializing a reloaded journal");
    assert_eq!(
        before, after,
        "a journal changed when saved and loaded again"
    );
}
