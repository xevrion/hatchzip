//! What every fuzz target shares. The parsers read archives from disk, so
//! each input is written to a file under the name the target gives it, then
//! taken through the same read-only path as `hatchzip test`: open, plan,
//! decode every unit, write nothing, and through the block report of
//! `hatchzip check`. The targets that write, `salvage`, `stream` and
//! `pack_journal`, do so inside a folder of their own and check that nothing
//! outside it, or of the person's in it, changed.
//!
//! An error is the expected answer to a damaged archive. Only a panic, a
//! crash, a hang or running out of memory is a finding.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Result, bail};
use hatchzip_core::archive::storage::{Reads, Storage, Tail};
use hatchzip_core::archive::{self, Kind, SPLIT_ZIP};
use hatchzip_core::engine::Job;
use hatchzip_core::journal::{Journal, Paths};
use hatchzip_core::session::{self, State};
use sha2::{Digest, Sha256};

pub mod records;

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

/// Journals of a longer archive than this are loaded but not resumed. No
/// input holds one near it.
const MAX_JOURNALED: u64 = 1024 * 1024;

/// Whether the archive `journal` is about was at most [`MAX_JOURNALED`].
fn short_enough(journal: &Journal) -> bool {
    let len = journal
        .parts
        .iter()
        .try_fold(0u64, |sum, (_, len)| sum.checked_add(*len));
    len.is_some_and(|len| len <= MAX_JOURNALED)
}

/// One folder per process, so parallel fuzzing jobs never overwrite each
/// other's inputs. The records this computer keeps of its runs go in another
/// one beside it, never in the profile of the person fuzzing.
fn folder() -> &'static PathBuf {
    static FOLDER: OnceLock<PathBuf> = OnceLock::new();
    FOLDER.get_or_init(|| {
        let temp = fs::canonicalize(std::env::temp_dir()).expect("resolving the temp folder");
        let folder = temp.join(format!("hatchzip-fuzz-{}", std::process::id()));
        // A process that crashed can have had the same number.
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).expect("creating the folder for fuzz inputs");
        session::set_state_dir(state_folder(&folder));
        folder
    })
}

/// Where the records of runs go, instead of the person's profile.
fn state_folder(folder: &Path) -> PathBuf {
    let mut state = folder.as_os_str().to_owned();
    state.push("-state");
    PathBuf::from(state)
}

/// Writes `data` to a file called `name` and checks it as `hatchzip test`
/// does, without a password. The name matters where the content alone does
/// not decide the format: a tar without the `ustar` magic, or a gzip stream
/// that only its name says holds a tar.
pub fn check(name: &str, data: &[u8]) {
    check_with(name, data, None);
}

/// The password of every seed of the `encrypted` target.
const PASSWORD: &str = "secret";

/// [`check`] for an encrypted archive, with its password: the header is
/// decrypted where it is encrypted, the password is checked against the
/// first entry as a run does before it touches anything, and every unit is
/// decrypted as it is decoded.
pub fn encrypted(data: &[u8]) {
    check_with("archive", data, Some(PASSWORD));
}

fn check_with(name: &str, data: &[u8], password: Option<&str>) {
    if data.len() > MAX_INPUT {
        return;
    }
    let path = folder().join(name);
    fs::write(&path, data).expect("writing the fuzz input");
    if let Ok(job) = open(&path, password) {
        let _ = decode(&job);
    }
}

/// Opens the archive at `path` for reading and takes it through everything
/// a front end asks of it before it decodes anything.
fn open(path: &Path, password: Option<&str>) -> Result<Job> {
    let (primary, paths) = session::locate(path)?;
    let reads = Arc::new(Reads::default());
    let opened = session::open(
        &primary,
        &paths,
        session::Output::Default,
        None,
        false,
        password,
        &reads,
    );
    let State::Fresh(job, _) = opened? else {
        bail!("there are progress files next to the archive");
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
    if password.is_some() {
        let _ = job.check_password();
    }
    Ok(job)
}

/// Decodes every unit of `job`, writing nothing, and returns whether all of
/// it did. `None` when it declares too much output to decode here.
fn decode(job: &Job) -> Option<bool> {
    (job.remaining_size() <= MAX_DECODED).then(|| job.verify(&|_: u64| {}).is_ok())
}

/// The sectors of an `iso` input's image. UDF's anchor is in sector 256, and
/// the files of a small image written with `-udf` start a few sectors past
/// it.
const IMAGE_SECTORS: u16 = 512;
const SECTOR: usize = 2048;

/// Reads `data` as a disc image, ISO 9660 or UDF, given as the sectors that
/// hold something: a UDF image is longer than an input may be, and nearly all
/// of a small one is zeros, which mutations would be spent on. The first two
/// bytes are how many sectors the image has, and each piece after that a
/// sector number, a length and that many bytes, both little-endian `u16`s.
/// Values past the image or the sector wrap around, so every input is one.
///
/// The image is checked as any archive, then as `hatchzip restore` leaves it
/// when a run was cut short at each of its files; see [`restored`].
pub fn iso(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let u16_at = |at: usize| Some(u16::from_le_bytes([*data.get(at)?, *data.get(at + 1)?]));
    let Some(sectors) = u16_at(0) else {
        return;
    };
    let sectors = sectors % IMAGE_SECTORS + 1;
    let path = folder().join("a.iso");
    let mut image = fs::File::create(&path).expect("creating the fuzz image");
    image
        .set_len(u64::from(sectors) * SECTOR as u64)
        .expect("sizing the fuzz image");
    let mut at = 2;
    while let (Some(sector), Some(len)) = (u16_at(at), u16_at(at + 2)) {
        let len = usize::from(len) % (SECTOR + 1);
        let start = at + 4;
        let end = (start + len).min(data.len());
        image
            .seek(SeekFrom::Start(u64::from(sector % sectors) * SECTOR as u64))
            .and_then(|_| image.write_all(&data[start..end]))
            .expect("writing the fuzz image");
        at = start + len;
    }
    drop(image);
    if let Ok(job) = open(&path, None) {
        let _ = decode(&job);
        let image = fs::read(&path).expect("reading the fuzz image back");
        restored(&job, &image);
    }
}

/// Reads `data` as an archive whose extraction in place was cut short after
/// each of its units in turn, and rebuilds its index as `hatchzip restore`
/// does; see [`restored`].
pub fn restore(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let path = folder().join("archive");
    fs::write(&path, data).expect("writing the fuzz input");
    if let Ok(job) = open(&path, None) {
        restored(&job, data);
    }
}

/// Where [`restored`] cuts the archive `job` reads: at the start of every
/// unit but the lowest, with which nothing would be left to restore, or of
/// some spread over an archive with many.
fn cuts(job: &Job) -> Vec<u64> {
    const MOST: usize = 8;
    let mut starts: Vec<u64> = job.units.iter().map(|u| u.start).collect();
    starts.sort_unstable();
    starts.dedup();
    let cuts = starts.get(1..).unwrap_or_default();
    let step = cuts.len().div_ceil(MOST).max(1);
    cuts.iter().step_by(step).copied().collect()
}

/// The index of `bytes`, the archive `job` reads, as a run saves it before it
/// cuts anything.
fn saved_tail(job: &Job, bytes: &[u8]) -> Arc<Tail> {
    Arc::new(Tail {
        start: job.tail_start,
        bytes: bytes[job.tail_start as usize..].to_vec(),
    })
}

/// Opens the archive at `path`, restored after a run on `job`'s archive was
/// cut short at `keep`, and checks it lists exactly the entries below that.
/// A ZIP's names that are not UTF-8 are read as `job` read them, as restore
/// reads them from the journal: detected again over only the names below the
/// cut, they can be taken for another encoding.
///
/// A link in a UDF image counts as the empty file its UDF names say it is:
/// only its Rock Ridge names know better, which are passed over when one of
/// them can't be read, and the cut can take the one that can't.
fn assert_restored(path: &Path, job: &Job, keep: u64) {
    let in_an_image = job.format_name == "iso";
    let list = |units: &[archive::Unit]| -> Vec<(PathBuf, Kind, u64)> {
        let mut items: Vec<_> = units
            .iter()
            .filter(|u| u.start < keep)
            .flat_map(|u| &u.items)
            .map(|i| match i.kind {
                Kind::Symlink if in_an_image => (i.path.clone(), Kind::File, 0),
                _ => (i.path.clone(), i.kind.clone(), i.size),
            })
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    };
    let storage = Arc::new(Storage::open(path, false).expect("opening the restored archive"));
    let again = archive::open_as_detected(&storage, None, job.name_encoding())
        .unwrap_or_else(|e| panic!("restored at {keep}, the archive does not open: {e:#}"));
    assert_eq!(
        list(&again.units),
        list(&job.units),
        "restored at {keep}, the archive lists other entries"
    );
}

/// `bytes`, the archive `job` reads, as an extraction in place leaves it when
/// it is stopped: cut at the start of a unit, with its index only in the
/// saved tail. Restore patches what is below the cut and appends a new index,
/// which must leave the archive listing exactly the entries below the cut.
/// Restore itself checks that too, and puts everything back when it is not
/// so, but then an archive cut short can't be made one again, which its
/// message asks people to report.
///
/// An archive that can't be extracted in place is never in that state, and a
/// compressed tar has no index to rebuild. A ZIP with something in front of
/// it, as a self-extractor has, is left out: a signature planted there can be
/// taken for the index, and then restore's own check is what refuses it.
fn restored(job: &Job, bytes: &[u8]) {
    let glued = job.format_name == "zip" && job.units.iter().all(|u| u.start > 0);
    if job.is_stream() || job.in_place_refusal().is_some() || glued {
        return;
    }
    let tail = saved_tail(job, bytes);
    let path = folder().join("cut");
    for keep in cuts(job) {
        let mut left = bytes[..keep as usize].to_vec();
        fs::write(&path, &left).expect("writing the cut archive");
        let parts = [(path.clone(), bytes.len() as u64)];
        let storage = Storage::from_parts(&parts, false).expect("opening the cut archive");
        let tail = tail.clone();
        let Ok(index) = archive::rebuild_index(
            job.format_name,
            &storage,
            tail,
            keep,
            &[],
            None,
            job.fixed_zip64(),
        ) else {
            continue;
        };
        for (at, patch) in &index.patches {
            let at = *at as usize;
            left.get_mut(at..at + patch.len())
                .expect("a patch past the cut, where the new index goes")
                .copy_from_slice(patch);
        }
        left.extend_from_slice(&index.append);
        fs::write(&path, &left).expect("writing the restored archive");
        assert_restored(&path, job, keep);
    }
}

/// [`restored`] for a native split ZIP, whose volumes `job` reads and
/// `joined` holds one after another. The volumes past the cut are gone, and
/// where the `.zip` is one of them, the new index becomes a `.zip` of its own.
fn restored_split_zip(job: &Job, joined: &[u8]) {
    if job.in_place_refusal().is_some() {
        return;
    }
    let tail = saved_tail(job, joined);
    let parts = job.storage.parts();
    let zip = &parts.last().expect("a set has volumes").path;
    for keep in cuts(job) {
        let tail = tail.clone();
        let Ok(index) = archive::rebuild_index(
            job.format_name,
            &job.storage,
            tail,
            keep,
            &[],
            None,
            job.fixed_zip64(),
        ) else {
            continue;
        };
        let dir = folder().join("restored");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("creating the folder for the restored set");
        let at = |path: &Path| dir.join(path.file_name().expect("a volume has a name"));
        let left: Vec<_> = parts.iter().filter(|p| p.start < keep).collect();
        for (i, part) in left.iter().enumerate() {
            let end = (part.start + part.len).min(keep);
            let mut volume = joined[part.start as usize..end as usize].to_vec();
            if i + 1 == left.len() && !index.new_last {
                volume.extend_from_slice(&index.append);
            }
            fs::write(at(&part.path), volume).expect("writing a restored volume");
        }
        if index.new_last {
            fs::write(at(zip), &index.append).expect("writing the restored set's index");
        }
        assert_restored(&at(&parts[0].path), job, keep);
    }
}

/// Cuts `data` into the volumes of a split set and reads the set. The first
/// byte picks how it is split, and two little-endian `u16`s how long the
/// first two volumes are; the rest is the third.
///
/// A numbered set (`.001`, `.002`) is its archive cut anywhere, so it must
/// read exactly as the archive in one file does: the same entries, and data
/// that decodes in both or in neither. A native split ZIP (`.z01`, ...,
/// `.zip`) has an index of its own, which `hatchzip restore` rebuilds for the
/// volumes left, and RAR volumes have headers of their own.
pub fn split(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let Some((&[kind, a0, a1, b0, b1], rest)) = data.split_first_chunk::<5>() else {
        return;
    };
    let first = usize::from(u16::from_le_bytes([a0, a1])).min(rest.len());
    let (first, rest) = rest.split_at(first);
    let second = usize::from(u16::from_le_bytes([b0, b1])).min(rest.len());
    let (second, third) = rest.split_at(second);
    let volumes: Vec<&[u8]> = [first, second, third]
        .into_iter()
        .filter(|v| !v.is_empty())
        .collect();
    let Some(last) = volumes.len().checked_sub(1) else {
        return;
    };
    let dir = folder().join("set");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("creating the folder for the set");
    let name = |i: usize| match kind % 3 {
        0 => format!("a.bin.{:03}", i + 1),
        1 if i == last && last > 0 => "a.zip".to_string(),
        1 => format!("a.z{:02}", i + 1),
        _ => format!("a.part{}.rar", i + 1),
    };
    for (i, volume) in volumes.iter().enumerate() {
        fs::write(dir.join(name(i)), volume).expect("writing a volume");
    }
    let set = open(&dir.join(name(0)), None);
    // A volume past the end of a tar is not taken for the tar's, which the
    // same bytes at the end of one file are.
    let stray = set.as_ref().is_err_and(|e| e.is::<archive::StrayVolume>());
    let set = set.ok();
    let set_decodes = set.as_ref().map(decode);
    let joined = volumes.concat();
    if let Some(job) = set.as_ref().filter(|j| j.format_name == SPLIT_ZIP) {
        restored_split_zip(job, &joined);
    }
    // UnRAR reads a set by the volumes' own headers, not as one file.
    if kind % 3 != 0 || stray || joined.starts_with(b"Rar!") {
        return;
    }
    let whole = dir.join("a.bin");
    fs::write(&whole, joined).expect("writing the joined archive");
    let whole = open(&whole, None).ok();
    let whole_decodes = whole.as_ref().map(decode);
    let list = |job: &Option<Job>| -> Option<Vec<(PathBuf, u64)>> {
        let job = job.as_ref()?;
        // One compressed file is named after the archive.
        let one = archive::extracts_one_file(job.format_name);
        let items = job.units.iter().flat_map(|u| &u.items);
        Some(
            items
                .map(|i| (if one { PathBuf::new() } else { i.path.clone() }, i.size))
                .collect(),
        )
    };
    assert_eq!(list(&set), list(&whole), "the set lists other entries");
    assert_eq!(set_decodes, whole_decodes, "the set decodes otherwise");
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

/// Reads `data` as `curl ... | hatchzip extract -` does: a tar, compressed
/// or not, front to back from a pipe, each entry written into a fresh output
/// folder as it arrives. Like [`salvage`] it writes, and no larger inputs. A
/// tar's links can point anywhere, and an entry after one could be written
/// through it, so a file of the person's sits beside the output folder, which
/// must be as it was, with nothing new next to it.
pub fn stream(data: &[u8]) {
    if data.len() > MAX_SALVAGE_INPUT {
        return;
    }
    let out = folder().join("out");
    let theirs = folder().join("theirs");
    remove(&out);
    fs::write(&theirs, b"theirs").expect("writing the file beside the output");
    if let Ok(done) = hatchzip_core::stream::extract(data, &out, 0) {
        assert_eq!(done.output, out, "the pipe was extracted to another folder");
    }
    let mut beside: Vec<_> = fs::read_dir(folder())
        .expect("listing the fuzz folder")
        .map(|e| e.expect("listing the fuzz folder").file_name())
        .collect();
    beside.sort();
    assert!(
        beside.iter().all(|n| n == "out" || n == "theirs"),
        "a pipe was extracted outside its output folder: {beside:?}"
    );
    assert_eq!(
        fs::read(&theirs).ok().as_deref(),
        Some(&b"theirs"[..]),
        "a pipe changed a file outside its output folder"
    );
    remove(&out);
}

/// Removes `dir` and all in it, whatever modes a tar gave its folders.
fn remove(dir: &Path) {
    fn open_up(dir: &Path) {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        for entry in fs::read_dir(dir).expect("listing an output folder") {
            let entry = entry.expect("listing an output folder");
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                open_up(&entry.path());
            }
        }
    }
    if fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        open_up(dir);
        fs::remove_dir_all(dir).expect("clearing the output of the last run");
    }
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
/// Stand for the length and SHA-256 of the saved decoder state, which are
/// checked before any of it is read.
const STATE_LEN: &str = "@STATE_LEN@";
const STATE_SHA256: &str = "@STATE_SHA256@";

/// Takes `data` as the progress files of an extraction of `a.zip` cut short:
/// four little-endian `u16` lengths, then the journal, the saved index, the
/// folders file and the decoder state of a point inside an xz block or a zstd
/// frame, and the archive in the rest, in whichever format the journal says.
/// Each is written next to `a.zip`, the state under both of its names, then
/// read as a resume reads them, without write access:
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
    let Some(([journal, tail, folders, state], archive)) = records::pieces::<4>(data) else {
        return;
    };

    let dir = folder();
    let path = dir.join("a.zip");
    let paths = Paths::for_archive(&path);
    let sha256: String = Sha256::digest(state)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let journal = records::filled(
        journal,
        &[
            (DIR, records::quoted(dir)),
            (TAIL_CRC, crc32fast::hash(tail).to_string()),
            (FOLDERS_CRC, crc32fast::hash(folders).to_string()),
            (STATE_LEN, state.len().to_string()),
            (STATE_SHA256, sha256),
        ],
    );
    fs::write(&path, archive).expect("writing the fuzz archive");
    fs::write(&paths.journal, journal).expect("writing the fuzz journal");
    fs::write(&paths.tail, tail).expect("writing the fuzz saved index");
    fs::write(&paths.folders, folders).expect("writing the fuzz folders file");
    for path in &paths.state {
        fs::write(path, state).expect("writing the fuzz decoder state");
    }

    let loaded = Journal::load(&paths);
    if let Ok((journal, _)) = &loaded {
        let _ = journal.check_folders(&paths);
        if !short_enough(journal) {
            return;
        }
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
            "a.zip.hatchzip-state-0",
            "a.zip.hatchzip-state-1",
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
