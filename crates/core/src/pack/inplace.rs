//! Debug-only experiment: pack one disposable lab file into Zstandard frames
//! while releasing the input. It destroys its input, so it is not reachable
//! from a release build. The design is `docs/design/single-file-zstd.md`.
//!
//! The one invariant: no byte of the source is released until the frame that
//! holds it is on disk, read back, compared and recorded.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zstd::zstd_safe;

use super::remove::{Unsafe, unsafe_place};
use crate::{fsutil, platform};

/// Input bytes per frame, unless a test asks for another size.
const FRAME: u64 = 32 << 20;
/// A few frames are held in memory at once, so their size is bounded.
const MAX_FRAME: u64 = 128 << 20;
/// Every frame but the last is padded so the next one starts on a multiple of
/// this: an append must never rewrite a sector that holds a committed frame.
const ALIGN: u64 = 4096;
const ZSTD_MAGIC: [u8; 4] = 0xFD2F_B528_u32.to_le_bytes();
const SKIP_MAGIC: [u8; 4] = 0x184D_2A50_u32.to_le_bytes();
/// The smallest skippable frame is its header.
const SKIP_HEADER: u64 = 8;
const RECORD_MAX: u64 = 64 << 10;
/// The largest input, far below the largest file ext4 or NTFS holds, so an
/// append never meets that limit with the source partly released.
const MAX_INPUT: u64 = 1 << 40;
/// One digest is kept in memory for every frame.
const MAX_FRAMES: u64 = 1 << 20;
const VERSION: u32 = 2;
pub(super) const WORK_SUFFIX: &str = ".hatchzip-inplace-source";
pub(super) const PART_SUFFIX: &str = ".hatchzip-inplace-part";

/// The names a run uses, spelled as the caller spelled the source.
pub struct Names {
    pub work: PathBuf,
    pub part: PathBuf,
    pub output: PathBuf,
}

pub struct Done {
    pub input: u64,
    pub archive: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    source: PathBuf,
    source_id: platform::Identity,
    archive_id: platform::Identity,
    lab_id: platform::Identity,
    size: u64,
    digest: [u8; 32],
    frame: u64,
    frames: u64,
    committed: u64,
    published: bool,
}

#[derive(Serialize, Deserialize)]
struct Record {
    state: State,
    checksum: [u8; 32],
}

/// Where a test can stop a run, by crashing or by failing the next step.
fn hook(point: &str, frame: u64) -> io::Result<()> {
    let at = format!("{point}:{frame}");
    let asked = |name| std::env::var(name).is_ok_and(|v| v == at);
    if asked("HATCHZIP_INPLACE_CRASH") {
        eprintln!("INPLACE_CRASH {at}");
        std::process::abort();
    }
    if asked("HATCHZIP_INPLACE_FAIL") {
        return Err(io::Error::other(format!("injected failure at {at}")));
    }
    Ok(())
}

fn sha(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn suffix(path: &Path, text: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(text);
    name.into()
}

fn names_of(source: &Path) -> Names {
    Names {
        work: suffix(source, WORK_SUFFIX),
        part: suffix(&suffix(source, ".zst"), PART_SUFFIX),
        output: suffix(source, ".zst"),
    }
}

// Pure layout and record logic.

/// An empty input still takes one frame.
fn frame_count(size: u64, frame: u64) -> u64 {
    size.div_ceil(frame).max(1)
}

/// The length of the skippable frame after a data frame of `len` bytes that
/// started aligned. A gap too small for a header takes one more unit.
fn padding(len: u64) -> u64 {
    match (ALIGN - len % ALIGN) % ALIGN {
        gap if gap != 0 && gap < SKIP_HEADER => gap + ALIGN,
        gap => gap,
    }
}

/// The most one frame and its padding can take in the archive.
fn worst_frame(len: u64) -> u64 {
    zstd_safe::compress_bound(len as usize) as u64 + SKIP_HEADER + ALIGN - 1
}

/// One frame as `zst.rs` writes it, padded unless it is the last.
fn encode(plain: &[u8], last: bool) -> Result<Vec<u8>> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3)?;
    encoder.include_checksum(true)?;
    encoder.set_pledged_src_size(Some(plain.len() as u64))?;
    io::Write::write_all(&mut encoder, plain)?;
    let mut bytes = encoder.finish()?;
    let pad = if last { 0 } else { padding(bytes.len() as u64) };
    if pad != 0 {
        bytes.extend(SKIP_MAGIC);
        bytes.extend(((pad - SKIP_HEADER) as u32).to_le_bytes());
        bytes.resize(bytes.len() + (pad - SKIP_HEADER) as usize, 0);
    }
    Ok(bytes)
}

/// Checks the frame `bytes` starts with, and its padding unless it is the
/// last, without encoding anything, so another zstd version can resume.
/// Returns the `len` bytes it decodes to and how much of `bytes` it took.
fn parse_frame(bytes: &[u8], len: u64, last: bool) -> Result<(Vec<u8>, usize)> {
    ensure!(
        bytes.len() > 4 && bytes[..4] == ZSTD_MAGIC,
        "no Zstandard frame where one was committed"
    );
    ensure!(bytes[4] & 0x04 != 0, "a committed frame has no checksum");
    ensure!(
        zstd_safe::get_frame_content_size(bytes).ok().flatten() == Some(len),
        "a committed frame declares the wrong content size"
    );
    let n = zstd_safe::find_frame_compressed_size(bytes)
        .map_err(|_| anyhow!("a committed frame is cut short or damaged"))?;
    let frame = bytes.get(..n).context("a committed frame is cut short")?;
    let mut plain = Vec::with_capacity(len as usize);
    zstd::stream::read::Decoder::new(frame)?
        .take(len + 1)
        .read_to_end(&mut plain)
        .context("decoding a committed frame")?;
    ensure!(
        plain.len() as u64 == len,
        "a committed frame decodes to the wrong length"
    );
    let pad = if last { 0 } else { padding(n as u64) as usize };
    if pad != 0 {
        let skip = bytes
            .get(n..n + pad)
            .context("the padding after a frame is cut short")?;
        ensure!(
            skip[..4] == SKIP_MAGIC
                && skip[4..8] == ((pad as u64 - SKIP_HEADER) as u32).to_le_bytes()
                && skip[8..].iter().all(|&b| b == 0),
            "the padding after a frame is wrong"
        );
    }
    Ok((plain, n + pad))
}

/// [`parse_frame`] on bytes that must hold nothing else.
fn exact_frame(bytes: &[u8], len: u64, last: bool) -> Result<Vec<u8>> {
    let (plain, used) = parse_frame(bytes, len, last)?;
    ensure!(used == bytes.len(), "more than one frame where one was due");
    Ok(plain)
}

fn record_bytes(state: &State) -> Result<Vec<u8>> {
    let checksum = sha(&serde_json::to_vec(state)?);
    let mut record = serde_json::json!({ "checksum": checksum });
    record["state"] = serde_json::to_value(state)?;
    Ok(serde_json::to_vec(&record)?)
}

/// A record decides what gets punched and deleted, so every field that can be
/// checked against another is.
fn parse_record(bytes: &[u8]) -> Result<State> {
    ensure!(
        bytes.len() as u64 <= RECORD_MAX,
        "the checkpoint is too large"
    );
    let value: serde_json::Value =
        serde_json::from_slice(bytes).context("the checkpoint is not readable")?;
    ensure!(
        value["state"]["version"] == VERSION,
        "the checkpoint is from another version of this experiment"
    );
    let record: Record = serde_json::from_value(value).context("the checkpoint is not readable")?;
    let s = record.state;
    ensure!(
        record.checksum == sha(&serde_json::to_vec(&s)?),
        "the checkpoint checksum is wrong"
    );
    ensure!(
        s.size == s.source_id.size && s.frame != 0 && s.frame <= MAX_FRAME,
        "the checkpoint sizes are inconsistent"
    );
    within_limits(s.size, s.frame)?;
    let count = frame_count(s.size, s.frame);
    ensure!(
        s.frames <= count
            && (s.frames == 0) == (s.committed == 0)
            && s.committed <= s.frames.saturating_mul(worst_frame(s.frame))
            && (s.frames == count || s.committed.is_multiple_of(ALIGN))
            && (!s.published || s.frames == count),
        "the checkpoint offsets are inconsistent"
    );
    Ok(s)
}

fn within_limits(size: u64, frame: u64) -> Result<()> {
    ensure!(
        size <= MAX_INPUT,
        "the input is {size} bytes, and this experiment takes at most {MAX_INPUT}"
    );
    ensure!(
        frame_count(size, frame) <= MAX_FRAMES,
        "the input needs more than {MAX_FRAMES} frames; use a larger HATCHZIP_INPLACE_FRAME"
    );
    Ok(())
}

/// The record is marked published only once the archive has its final name.
fn check_published(published: bool, part: bool, output: bool) -> Result<()> {
    ensure!(
        !published || (output && !part),
        "the checkpoint says the archive was published, but it is not under its final name \
         alone; keep every file and put the .zst back under its name"
    );
    Ok(())
}

// Files.

/// Refuses what a .zst does not keep, which removing the file would destroy.
fn require_nothing_extra(path: &Path) -> Result<()> {
    let shown = platform::shown_path(path);
    let meta = fs::symlink_metadata(path).with_context(|| format!("looking at {shown}"))?;
    let lost = platform::lost_metadata(path, &meta)
        .with_context(|| format!("reading what {shown} carries"))?;
    ensure!(
        lost.is_empty(),
        "{shown} has {}, which a .zst does not keep; remove that and try again",
        lost.iter()
            .map(|l| l.detail.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

/// Only an explicit "not found" means a name is free.
fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("looking at {}", platform::shown_path(path))),
    }
}

fn same_object(a: platform::Identity, b: platform::Identity) -> bool {
    a.file == b.file && a.volume == b.volume
}

/// The name still leads to the file that is held, which has no other name.
fn check_named(path: &Path, file: &File, expected: platform::Identity) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("looking at {}", platform::shown_path(path)))?;
    let held = platform::file_identity(file)?;
    ensure!(
        meta.is_file()
            && platform::file_link_count(file)? == 1
            && same_object(held, expected)
            && same_object(platform::path_identity(path)?, held),
        "{} was replaced or given another name; nothing more was released",
        platform::shown_path(path)
    );
    Ok(())
}

fn require_alone(path: &Path) -> Result<()> {
    let seen = platform::open_elsewhere(path)
        .with_context(|| format!("asking who has {} open", platform::shown_path(path)))?;
    ensure!(
        seen == platform::OpenElsewhere::No,
        "{} may be open in another program ({seen:?}); close it and run again",
        platform::shown_path(path)
    );
    Ok(())
}

fn hold(path: &Path) -> Result<platform::Exclusive> {
    platform::open_exclusive(path).with_context(|| {
        format!(
            "taking {} for writing; close whatever else uses it and run again",
            platform::shown_path(path)
        )
    })
}

fn read_source(file: &File, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut bytes = vec![0; len as usize];
    platform::read_exact_at(file, &mut bytes, offset).context("reading the source file")?;
    Ok(bytes)
}

/// Reads from the disk rather than the cache, which can still hold what a
/// failed write never stored.
fn read_disk(file: &File, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut disk = platform::Uncached::default();
    let mut bytes = vec![0; len as usize];
    let mut done = 0;
    while done < bytes.len() {
        match disk.read_at(file, &mut bytes[done..], offset + done as u64) {
            Ok((0, _)) => bail!("the archive is shorter than expected"),
            Ok((n, true)) => done += n,
            Ok((_, false)) => bail!(
                "this file system cannot read the archive back from the disk; \
                 nothing more was released"
            ),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("reading back the archive"),
        }
    }
    Ok(bytes)
}

/// The frame at `offset` of the archive: what it decodes to and its length
/// with padding.
fn read_frame(
    archive: &File,
    offset: u64,
    len: u64,
    frame: u64,
    last: bool,
) -> Result<(Vec<u8>, u64)> {
    let left = archive
        .metadata()?
        .len()
        .checked_sub(offset)
        .context("the archive is shorter than the checkpoint says")?;
    let window = read_disk(archive, offset, left.min(worst_frame(frame)))?;
    let (plain, used) = parse_frame(&window, len, last)?;
    Ok((plain, used as u64))
}

/// Checks the whole archive against the digest of the input, from the disk.
fn verify_final(state: &State, archive: &File) -> Result<()> {
    let count = frame_count(state.size, state.frame);
    ensure!(
        state.frames == count && archive.metadata()?.len() == state.committed,
        "the finished archive has the wrong length; keep it and the source"
    );
    let mut hash = Sha256::new();
    let mut at = 0;
    for i in 0..count {
        let len = (state.size - i * state.frame).min(state.frame);
        let (plain, used) = read_frame(archive, at, len, state.frame, i + 1 == count)?;
        hash.update(plain);
        at += used;
    }
    ensure!(
        at == state.committed && <[u8; 32]>::from(hash.finalize()) == state.digest,
        "the finished archive does not decode to the input; keep it and the source"
    );
    Ok(())
}

/// Below `released` a unit may have been punched: every byte still allocated
/// must be the original, unless the whole unit reads as zeros. Above it
/// nothing was ever released, so every byte must be the original.
fn check_source(source: &File, offset: u64, plain: &[u8], released: u64, unit: u64) -> Result<()> {
    let end = offset + plain.len() as u64;
    let cut = released.clamp(offset, end);
    let part = |a: u64, b: u64| &plain[(a - offset) as usize..(b - offset) as usize];
    if offset < cut {
        for (mut at, hi) in platform::data_ranges(source, offset, cut)? {
            while at < hi {
                let start = at / unit * unit;
                let stop = (start + unit).min(hi);
                if read_source(source, at, stop - at)? != part(at, stop) {
                    let whole = read_source(source, start, (start + unit).min(cut) - start)?;
                    ensure!(
                        whole.iter().all(|&b| b == 0),
                        "the source changed in a released range"
                    );
                }
                at = stop;
            }
        }
    }
    ensure!(
        read_source(source, cut, end - cut)? == part(cut, end),
        "the source changed where nothing was released"
    );
    Ok(())
}

fn punch(file: &File, offset: u64, len: u64) -> Result<()> {
    if len != 0 {
        ensure!(
            platform::punch_hole(file, offset, len).context("releasing the source range")?,
            "the file system would not release the range"
        );
    }
    Ok(())
}

// The run.

struct Paths {
    lab: PathBuf,
    state_dir: PathBuf,
    source: PathBuf,
    names: Names,
    record: PathBuf,
}

/// The file that marks a folder as a lab. Without it any folder holding a
/// `state` folder would do.
const MARKER: &str = "hatchzip-inplace-lab";

/// Holds the run to a disposable lab folder. A resume comes through here too,
/// so what must never run has to be refused here and not in [`preflight`].
fn gate(path: &Path, resume_run: bool) -> Result<(Paths, File)> {
    ensure!(
        platform::INPLACE_LAB,
        "the in-place lab is not supported on this system"
    );
    let env = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .with_context(|| format!("set {name}; this experiment runs only in a lab folder"))
    };
    let lab_arg = env("HATCHZIP_INPLACE_LAB")?;
    let state_arg = env("HATCHZIP_STATE_DIR")?;
    ensure!(
        lab_arg.is_absolute() && state_arg.is_absolute() && path.is_absolute(),
        "lab, state and source paths must be absolute"
    );
    let lab = fs::canonicalize(&lab_arg).context("opening the lab folder")?;
    let marker = lab.join(MARKER);
    ensure!(
        fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()),
        "this folder is not marked as a lab; create an empty file named {MARKER} in it, only if \
         everything there can be lost"
    );
    let state_dir = fs::canonicalize(&state_arg).context("opening the lab state folder")?;
    ensure!(
        state_dir == lab.join("state")
            && state_arg == lab_arg.join("state")
            && fs::symlink_metadata(&state_arg)?.is_dir(),
        "the state folder must be the lab's own state folder"
    );
    // A checkpoint on a tmpfs mounted there would not outlast the source.
    ensure!(
        platform::path_identity(&state_dir)?.volume == platform::path_identity(&lab)?.volume,
        "the state folder must be on the same volume as the lab; unmount what is mounted there"
    );
    let parent = path.parent().context("the source has no folder")?;
    ensure!(
        parent == lab_arg && fs::canonicalize(parent)? == lab,
        "the source must be directly inside the lab folder"
    );
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("the source name is not UTF-8")?;
    ensure!(
        !name.contains(':')
            && !name.eq_ignore_ascii_case(MARKER)
            && platform::name_problem(name).is_none()
            && super::reserved(&name.to_lowercase()).is_none(),
        "this source name is not allowed"
    );
    let source = lab.join(name);
    let names = names_of(&source);
    // A Windows short name can refer to the marker too. Once a run has
    // moved the source to its working name, whatever took the original
    // name is left alone.
    let check = if resume_run && present(&names.work)? {
        &names.work
    } else {
        &source
    };
    if present(check)? {
        let id = platform::path_identity(check).context("identifying the source")?;
        let marker_id = platform::path_identity(&marker).context("identifying the lab marker")?;
        ensure!(
            !same_object(id, marker_id),
            "the lab marker cannot be packed"
        );
    }
    let record = state_dir.join("inplace.json");
    let lock_path = state_dir.join("inplace.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .or_else(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                platform::open_read_no_follow(&lock_path)
            } else {
                Err(e)
            }
        })
        .context("opening the lab lock")?;
    ensure!(
        lock.metadata()?.is_file() && platform::file_link_count(&lock)? == 1,
        "the lab lock is not a plain file"
    );
    lock.try_lock().context("another lab run holds the lock")?;
    let paths = Paths {
        names,
        lab,
        state_dir,
        source,
        record,
    };
    Ok((paths, lock))
}

struct Run {
    paths: Paths,
    state: State,
    source: platform::Exclusive,
    /// Where `source` is now.
    source_at: PathBuf,
    archive: platform::Exclusive,
    archive_at: PathBuf,
    /// The source's identity as this run's own last operation left it.
    stamp: platform::Identity,
    /// The digest of every uncommitted frame of the input, by frame index.
    digests: Vec<[u8; 32]>,
    unit: u64,
    keep_free: u64,
}

fn unit_of(lab: &Path, file: &File) -> Result<u64> {
    Ok(
        platform::output_unit(lab, file).context("the release unit of this disk is unknown")?
            as u64,
    )
}

/// Free space one frame needs: the frame, two checkpoints and rounding.
fn need(len: u64, unit: u64) -> u64 {
    worst_frame(len) + 2 * RECORD_MAX + 4 * unit
}

fn require_space(dir: &Path, keep_free: u64, len: u64, unit: u64) -> Result<()> {
    let free = fsutil::available_space(dir)?;
    let wanted = keep_free.saturating_add(need(len, unit));
    ensure!(
        free >= wanted,
        "not enough free space for the next frame: {free} bytes free, {wanted} needed; \
         free some space and run again"
    );
    Ok(())
}

impl Run {
    fn save(&self) -> Result<()> {
        let bytes = record_bytes(&self.state)?;
        ensure!(
            bytes.len() as u64 <= RECORD_MAX,
            "the checkpoint is too large"
        );
        fsutil::write_atomic(&self.paths.record, &bytes).context("saving the checkpoint")
    }

    fn count(&self) -> u64 {
        frame_count(self.state.size, self.state.frame)
    }

    /// Offset and length of a frame's input.
    fn span(&self, index: u64) -> (u64, u64) {
        let offset = index * self.state.frame;
        (offset, (self.state.size - offset).min(self.state.frame))
    }

    fn restamp(&mut self) -> Result<()> {
        self.stamp = platform::file_identity(&self.source)?;
        Ok(())
    }

    /// Checked before every step that trusts the names or the content.
    fn check_held(&self) -> Result<()> {
        check_named(&self.source_at, &self.source, self.state.source_id)?;
        check_named(&self.archive_at, &self.archive, self.state.archive_id)?;
        ensure!(
            same_object(platform::path_identity(&self.paths.lab)?, self.state.lab_id),
            "the lab folder was replaced"
        );
        let now = platform::file_identity(&self.source)?;
        ensure!(
            now.size == self.state.size
                && (platform::EXCLUDES_WRITERS
                    || (now.mtime, now.ctime) == (self.stamp.mtime, self.stamp.ctime)),
            "something else changed the source; nothing more was released"
        );
        Ok(())
    }

    fn rename_to_work(&mut self) -> Result<()> {
        let work = self.paths.names.work.clone();
        platform::rename_no_replace(&self.source_at, &work)
            .context("renaming the source to its working name")?;
        self.source_at = work;
        self.source.sync_all().context("flushing the source")?;
        fsutil::sync_dir(&self.paths.lab)?;
        // Whatever was at the name is what moved; make sure it was ours.
        check_named(&self.source_at, &self.source, self.state.source_id)?;
        self.restamp()
    }

    /// Every committed frame and every byte of the source, before anything is
    /// changed. Returns the length of the uncommitted tail.
    fn validate(&mut self) -> Result<u64> {
        let s = &self.state;
        let count = self.count();
        let released = (s.frames * s.frame).min(s.size) / self.unit * self.unit;
        let mut hash = Sha256::new();
        let mut at = 0;
        self.digests = vec![[0; 32]; count as usize];
        for i in 0..count {
            let (offset, len) = self.span(i);
            if i < s.frames {
                let (plain, used) = read_frame(&self.archive, at, len, s.frame, i + 1 == count)?;
                check_source(&self.source, offset, &plain, released, self.unit)?;
                hash.update(&plain);
                at += used;
            } else {
                let plain = read_source(&self.source, offset, len)?;
                self.digests[i as usize] = sha(&plain);
                hash.update(&plain);
            }
        }
        ensure!(
            at == s.committed,
            "the archive frames do not end where the checkpoint says"
        );
        ensure!(
            <[u8; 32]>::from(hash.finalize()) == s.digest,
            "the archive and the rest of the source do not add up to the input; keep both"
        );
        let tail = self
            .archive
            .metadata()?
            .len()
            .checked_sub(s.committed)
            .context("the archive is shorter than the checkpoint says")?;
        if tail != 0 {
            // Only what a stopped write of the next frame leaves may go.
            ensure!(
                s.frames < count && self.archive_at == self.paths.names.part,
                "the archive has unexpected data after its last frame; keep both files"
            );
            let (offset, len) = self.span(s.frames);
            let next = encode(
                &read_source(&self.source, offset, len)?,
                s.frames + 1 == count,
            )?;
            ensure!(
                tail <= next.len() as u64
                    && next.starts_with(&read_disk(&self.archive, s.committed, tail)?),
                "the archive ends in data this run did not write; keep both files"
            );
        }
        Ok(tail)
    }

    /// Commits one frame and then releases its input.
    fn frame(&mut self) -> Result<()> {
        let index = self.state.frames;
        let n = index + 1;
        let last = n == self.count();
        let (offset, len) = self.span(index);
        hook("before-frame", n)?;
        let plain = read_source(&self.source, offset, len)?;
        ensure!(
            sha(&plain) == self.digests[index as usize],
            "the source changed since it was first read; nothing more was released"
        );
        require_space(&self.paths.lab, self.keep_free, len, self.unit)?;
        let bytes = encode(&plain, last)?;
        let at = self.state.committed;
        ensure!(
            self.archive.metadata()?.len() == at,
            "the archive changed under this run"
        );
        let half = bytes.len() / 2;
        platform::write_all_at(&self.archive, &bytes[..half], at).context("writing a frame")?;
        hook("mid-frame", n)?;
        platform::write_all_at(&self.archive, &bytes[half..], at + half as u64)
            .context("writing a frame")?;
        hook("before-sync", n)?;
        self.archive.sync_all().context("flushing the archive")?;
        hook("after-sync", n)?;
        let stored = read_disk(&self.archive, at, bytes.len() as u64)?;
        ensure!(
            exact_frame(&stored, len, last)? == plain
                && self.archive.metadata()?.len() == at + bytes.len() as u64,
            "the frame read back from the disk does not match the source"
        );
        hook("after-verify", n)?;
        ensure!(
            read_source(&self.source, offset, len)? == plain,
            "the source changed while its frame was written"
        );
        self.check_held()?;
        hook("before-checkpoint", n)?;
        self.state.frames = n;
        self.state.committed = at + bytes.len() as u64;
        self.save()?;
        hook("after-checkpoint", n)?;
        self.check_held()?;
        hook("before-punch", n)?;
        let whole = len / self.unit * self.unit;
        let half = whole / 2 / self.unit * self.unit;
        punch(&self.source, offset, half)?;
        hook("mid-punch", n)?;
        punch(&self.source, offset + half, whole - half)?;
        hook("before-source-sync", n)?;
        self.source.sync_all().context("flushing the source")?;
        hook("after-punch", n)?;
        self.restamp()
    }

    fn finish(mut self) -> Result<Done> {
        verify_final(&self.state, &self.archive)?;
        if self.archive_at == self.paths.names.part {
            hook("before-publish", 1)?;
            self.check_held()?;
            platform::rename_no_replace(&self.archive_at, &self.paths.names.output)
                .context("giving the archive its name")?;
            self.archive_at = self.paths.names.output.clone();
            hook("after-rename-final", 1)?;
        }
        self.archive.sync_all().context("flushing the archive")?;
        fsutil::sync_dir(&self.paths.lab)?;
        hook("after-publish", 1)?;
        self.check_held()?;
        self.state.published = true;
        self.save()?;
        hook("after-published-record", 1)?;
        hook("before-cleanup", 1)?;
        self.check_held()?;
        require_nothing_extra(&self.source_at)?;
        let name = self
            .source_at
            .file_name()
            .and_then(|n| n.to_str())
            .context("the working name is not UTF-8")?;
        let now = platform::file_identity(&self.source)?;
        ensure!(
            platform::remove_same(&self.paths.lab, name, &now)
                .context("removing the working source")?,
            "the working source changed just before its removal; it was kept"
        );
        hook("after-unlink", 1)?;
        let done = Done {
            input: self.state.size,
            archive: self.state.committed,
        };
        drop(self.source);
        fsutil::sync_dir(&self.paths.lab)?;
        hook("after-cleanup", 1)?;
        remove_record(&self.paths)?;
        Ok(done)
    }
}

fn remove_record(paths: &Paths) -> Result<()> {
    fs::remove_file(&paths.record).context("removing the checkpoint")?;
    hook("after-record-removed", 1)?;
    fsutil::sync_dir(&paths.state_dir)
}

/// Everything that can be refused, before anything is created. Returns the
/// source's identity and release unit.
fn preflight(
    paths: &Paths,
    keep_free: u64,
    frame: u64,
) -> Result<(platform::Identity, u64, Option<platform::Identity>)> {
    let source = &paths.source;
    let shown = platform::shown_path(source);
    // Taken before anything is looked at, so that all of it is about the
    // file that gets opened.
    let seen = platform::path_identity(source).with_context(|| format!("looking at {shown}"))?;
    let meta = fs::symlink_metadata(source).with_context(|| format!("looking at {shown}"))?;
    ensure!(meta.is_file(), "{shown} is not a regular file");
    if let Some(why) = platform::special_file(source, &meta) {
        bail!("{shown}: {why}");
    }
    ensure!(
        platform::names(source, &meta)? == 1,
        "{shown} has other hard links; releasing it would damage them"
    );
    ensure!(
        !platform::foreign_owner(&meta),
        "{shown} belongs to another user"
    );
    require_nothing_extra(source)?;
    match unsafe_place(&paths.lab, &paths.lab) {
        Some(Unsafe::Unreliable(what)) => bail!("the lab is on {what}"),
        Some(Unsafe::Synced(root)) => bail!("the lab is inside the synced folder {root}"),
        None => {}
    }
    // Scoped: `open_elsewhere` also counts our own handles.
    let (id, unit) = {
        let file =
            platform::open_read_no_follow(source).with_context(|| format!("opening {shown}"))?;
        let id = platform::file_identity(&file)?;
        ensure!(
            id == seen,
            "{shown} changed while it was checked; try again"
        );
        within_limits(id.size, frame)?;
        let mut covered = 0;
        for (lo, hi) in platform::data_ranges(&file, 0, id.size)? {
            if lo > covered {
                break;
            }
            covered = covered.max(hi);
        }
        ensure!(covered >= id.size, "{shown} is a sparse file");
        let held = platform::held_elsewhere(&file)?;
        ensure!(
            matches!(held, platform::Held::Bytes(0) | platform::Held::Unlisted),
            "releasing {shown} may not free its space ({held:?})"
        );
        (id, unit_of(&paths.lab, &file)?)
    };
    require_alone(source)?;

    let names = &paths.names;
    let stale_part = if present(&names.part)? {
        // An empty one is ours, from a setup stopped before its checkpoint.
        // Its identity is taken here and removed only once all checks pass.
        let id = platform::path_identity(&names.part)?;
        let meta = fs::symlink_metadata(&names.part)?;
        ensure!(
            meta.is_file() && id.size == 0 && platform::names(&names.part, &meta)? == 1,
            "{} already exists; move it away",
            platform::shown_path(&names.part)
        );
        // An empty file can still carry streams or attributes, or be open.
        require_nothing_extra(&names.part)?;
        require_alone(&names.part)?;
        Some(id)
    } else {
        None
    };
    for taken in [&names.work, &names.output] {
        ensure!(
            !present(taken)?,
            "{} already exists; move it away",
            platform::shown_path(taken)
        );
    }
    let count = frame_count(id.size, frame);
    if let Some(max) = platform::max_file_size(&paths.lab) {
        ensure!(
            count.saturating_mul(worst_frame(frame.min(id.size))) <= max,
            "the archive could grow past the largest file this disk holds"
        );
    }
    ensure!(
        unit != 0 && frame.is_multiple_of(unit),
        "the frame size {frame} is not a multiple of the release unit {unit}"
    );
    require_space(&paths.lab, keep_free, id.size.min(frame), unit)?;
    ensure!(
        fsutil::can_punch(&paths.lab),
        "this file system cannot release parts of a file"
    );
    Ok((id, unit, stale_part))
}

fn start(paths: Paths, keep_free: u64) -> Result<Run> {
    ensure!(
        !present(&paths.record)?,
        "an interrupted run is recorded in {}; run the same command with --resume",
        platform::shown_path(&paths.record)
    );
    let frame = match std::env::var("HATCHZIP_INPLACE_FRAME") {
        Ok(v) => v
            .parse()
            .context("HATCHZIP_INPLACE_FRAME is not a number")?,
        Err(_) => FRAME,
    };
    ensure!(
        frame != 0 && frame <= MAX_FRAME,
        "the frame size must be from 1 to {MAX_FRAME} bytes"
    );
    let (expected, unit, stale_part) = preflight(&paths, keep_free, frame)?;

    let source = hold(&paths.source)?;
    check_named(&paths.source, &source, expected)?;
    source.sync_all().context("flushing the source")?;
    let id = platform::file_identity(&source)?;
    ensure!(id == expected, "the source changed while it was checked");
    let mut hash = Sha256::new();
    let mut digests = Vec::new();
    for i in 0..frame_count(id.size, frame) {
        let offset = i * frame;
        let plain = read_source(&source, offset, (id.size - offset).min(frame))?;
        hash.update(&plain);
        digests.push(sha(&plain));
    }
    ensure!(
        platform::file_identity(&source)? == id,
        "the source changed while it was first read"
    );
    hook("after-hash", 1)?;

    let part = paths.names.part.clone();
    if let Some(stale_id) = stale_part {
        let name = part
            .file_name()
            .and_then(|n| n.to_str())
            .context("the partial name is not UTF-8")?;
        ensure!(
            platform::remove_same(&paths.lab, name, &stale_id)?,
            "{} could not be removed; move it away",
            platform::shown_path(&part)
        );
    }
    let archive_id = {
        let file = platform::create_new_no_follow(&part).context("creating the archive")?;
        let meta = fs::symlink_metadata(&paths.source)?;
        // While it is empty, so its content is never readable more widely.
        platform::apply_mode(&file, Some(platform::zip_mode(&meta)))
            .context("setting the archive's permissions")?;
        file.sync_all().context("flushing the archive")?;
        fsutil::sync_dir(&paths.lab)?;
        platform::file_identity(&file)?
    };
    let archive = hold(&part)?;
    check_named(&part, &archive, archive_id)?;
    ensure!(
        archive.metadata()?.len() == 0,
        "the new archive is no longer empty"
    );
    hook("after-create", 1)?;

    let mut run = Run {
        state: State {
            version: VERSION,
            source: paths.source.clone(),
            source_id: id,
            archive_id,
            lab_id: platform::path_identity(&paths.lab)?,
            size: id.size,
            digest: hash.finalize().into(),
            frame,
            frames: 0,
            committed: 0,
            published: false,
        },
        source_at: paths.source.clone(),
        archive_at: part,
        stamp: id,
        source,
        archive,
        digests,
        unit,
        keep_free,
        paths,
    };
    run.save()?;
    hook("before-rename", 1)?;
    check_named(&run.source_at, &run.source, id)?;
    run.rename_to_work()?;
    hook("after-rename", 1)?;
    hook("after-setup", 1)?;
    Ok(run)
}

enum Resumed {
    Run(Box<Run>),
    /// Only the checkpoint was left to remove.
    Done(Done),
}

fn resume(paths: Paths, keep_free: u64) -> Result<Resumed> {
    ensure!(
        present(&paths.record)?,
        "there is no checkpoint to resume; run without --resume"
    );
    let mut bytes = Vec::new();
    platform::open_read_no_follow(&paths.record)
        .context("opening the checkpoint")?
        .take(RECORD_MAX + 1)
        .read_to_end(&mut bytes)
        .context("reading the checkpoint")?;
    let state = parse_record(&bytes)?;
    ensure!(
        state.source == paths.source
            && same_object(platform::path_identity(&paths.lab)?, state.lab_id),
        "the checkpoint is for another file or lab folder"
    );
    let names = &paths.names;
    let work = present(&names.work)?;
    let part = present(&names.part)?;
    let output = present(&names.output)?;
    check_published(state.published, part, output)?;
    ensure!(
        !(part && output),
        "both {} and {} exist; move away the one this run did not make",
        platform::shown_path(&names.part),
        platform::shown_path(&names.output)
    );
    let archive_at = if part {
        names.part.clone()
    } else {
        ensure!(output, "the archive is missing; keep the source");
        names.output.clone()
    };

    if state.published && !work {
        require_alone(&archive_at)?;
        let archive = hold(&archive_at)?;
        check_named(&archive_at, &archive, state.archive_id)?;
        verify_final(&state, &archive)?;
        archive.sync_all().context("flushing the archive")?;
        fsutil::sync_dir(&paths.lab)?;
        let done = Done {
            input: state.size,
            archive: state.committed,
        };
        remove_record(&paths)?;
        return Ok(Resumed::Done(done));
    }

    // Before the first frame the source may still have its own name. Once it
    // has its working name, whatever took the original one is left alone.
    let source_at = if work {
        names.work.clone()
    } else {
        ensure!(
            state.frames == 0 && present(&paths.source)?,
            "the working source {} is missing",
            platform::shown_path(&names.work)
        );
        paths.source.clone()
    };
    ensure!(
        !output || state.frames == frame_count(state.size, state.frame),
        "the published archive is incomplete; keep both files"
    );
    require_alone(&source_at)?;
    require_alone(&archive_at)?;
    let source = hold(&source_at)?;
    check_named(&source_at, &source, state.source_id)?;
    let archive = hold(&archive_at)?;
    check_named(&archive_at, &archive, state.archive_id)?;
    require_nothing_extra(&source_at)?;
    let unit = unit_of(&paths.lab, &source)?;
    ensure!(
        unit != 0 && state.frame.is_multiple_of(unit),
        "the checkpoint frame size does not fit the release unit {unit}"
    );
    let stamp = platform::file_identity(&source)?;
    ensure!(stamp.size == state.size, "the source changed size");

    let mut run = Run {
        paths,
        state,
        source,
        source_at,
        archive,
        archive_at,
        stamp,
        digests: Vec::new(),
        unit,
        keep_free,
    };
    let tail = run.validate()?;
    hook("resume-validated", 1)?;
    run.check_held()?;
    if run.source_at != run.paths.names.work {
        run.rename_to_work()?;
    }
    // A stop may have come between a write and its flush, so flush all of it
    // again before anything is destroyed on the strength of it.
    run.archive.sync_all().context("flushing the archive")?;
    run.source.sync_all().context("flushing the source")?;
    run.save()?;
    fsutil::sync_dir(&run.paths.lab)?;
    fsutil::sync_dir(&run.paths.state_dir)?;
    hook("resume-synced", 1)?;
    if tail != 0 {
        platform::set_len_now(&run.archive, run.state.committed)
            .context("cutting the unfinished frame")?;
        run.archive.sync_all().context("flushing the archive")?;
    }
    hook("resume-truncated", 1)?;
    if run.state.frames != 0 {
        run.check_held()?;
        let (offset, len) = run.span(run.state.frames - 1);
        punch(&run.source, offset, len / run.unit * run.unit)?;
        run.source.sync_all().context("flushing the source")?;
        run.restamp()?;
    }
    hook("resume-punched", 1)?;
    Ok(Resumed::Run(Box::new(run)))
}

/// Run the in-place experiment on a disposable lab file only. `started` is
/// told the working names before the first release.
pub fn run(
    path: &Path,
    keep_free: u64,
    resume_run: bool,
    started: &mut dyn FnMut(&Names),
) -> Result<Done> {
    let (paths, _lock) = gate(path, resume_run)?;
    hook("after-lock", 1)?;
    let record = paths.record.clone();
    let inner = || {
        let mut run = if resume_run {
            match resume(paths, keep_free)? {
                Resumed::Run(run) => *run,
                Resumed::Done(done) => return Ok(done),
            }
        } else {
            start(paths, keep_free)?
        };
        started(&names_of(path));
        while run.state.frames < run.count() {
            run.frame()?;
        }
        run.finish()
    };
    inner().map_err(|e: anyhow::Error| {
        if matches!(present(&record), Ok(false)) {
            e
        } else {
            e.context(
                "an interrupted run is kept: do not delete the source, its working file or the \
                 archive; once the cause is fixed, the same command with --resume continues it",
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inplace_padding_reaches_the_next_boundary_from_every_residue() {
        for len in 0..3 * ALIGN {
            let pad = padding(len);
            assert!(
                pad == 0 || (SKIP_HEADER..=4103).contains(&pad),
                "{len} {pad}"
            );
            assert!((len + pad).is_multiple_of(ALIGN), "{len} {pad}");
            assert_eq!(pad == 0, len.is_multiple_of(ALIGN));
        }
    }

    /// Runs on every system, unlike the end to end tests: where the lab is
    /// unsupported, a resume must stop at that and look at nothing else.
    #[test]
    fn inplace_unsupported_systems_are_refused_before_anything_else() {
        for resume in [false, true] {
            let e = run(Path::new("missing"), 0, resume, &mut |_| {})
                .err()
                .unwrap();
            assert_eq!(
                e.to_string().contains("not supported on this system"),
                !platform::INPLACE_LAB,
                "{e:#}"
            );
        }
    }

    #[test]
    fn inplace_frames_are_checked_exactly() {
        let plain: Vec<u8> = (0..20_000u32).flat_map(u32::to_le_bytes).collect();
        let len = plain.len() as u64;
        let padded = encode(&plain, false).unwrap();
        let bare = encode(&plain, true).unwrap();
        assert!(padded.len().is_multiple_of(ALIGN as usize));
        assert!(padded.len() > bare.len());
        assert_eq!(exact_frame(&padded, len, false).unwrap(), plain);
        assert_eq!(exact_frame(&bare, len, true).unwrap(), plain);

        let two = [bare.clone(), bare.clone()].concat();
        assert!(exact_frame(&two, len, true).is_err(), "two frames");
        for cut in [0, 5, bare.len() / 2, bare.len() - 1] {
            assert!(
                exact_frame(&bare[..cut], len, true).is_err(),
                "cut at {cut}"
            );
        }
        assert!(exact_frame(&padded[..padded.len() - 1], len, false).is_err());
        assert!(exact_frame(&bare, len + 1, true).is_err(), "content size");

        let mut unchecked = bare.clone();
        unchecked[4] &= !0x04;
        unchecked.truncate(bare.len() - 4);
        assert!(exact_frame(&unchecked, len, true).is_err(), "no checksum");

        for at in [bare.len(), bare.len() + 4, padded.len() - 1] {
            let mut bad = padded.clone();
            bad[at] ^= 1;
            assert!(exact_frame(&bad, len, false).is_err(), "padding at {at}");
        }
    }

    #[test]
    fn inplace_record_rejects_tampering() {
        let id = platform::Identity {
            size: 3 * ALIGN,
            mtime: (1, 0),
            ctime: (1, 0),
            file: 2,
            volume: 3,
        };
        let state = |frames, committed| State {
            version: VERSION,
            source: "/lab/file".into(),
            source_id: id,
            archive_id: id,
            lab_id: id,
            size: id.size,
            digest: [7; 32],
            frame: ALIGN,
            frames,
            committed,
            published: false,
        };
        let good = record_bytes(&state(1, ALIGN)).unwrap();
        assert_eq!(parse_record(&good).unwrap(), state(1, ALIGN));

        let text = String::from_utf8(good.clone()).unwrap();
        let edited = text.replace("\"frames\":1", "\"frames\":2");
        assert!(parse_record(edited.as_bytes()).is_err(), "checksum");
        assert!(parse_record(&good[..good.len() - 1]).is_err(), "cut");

        // A correct checksum does not make an impossible record acceptable.
        let refused = |s: State| parse_record(&record_bytes(&s).unwrap()).is_err();
        assert!(refused(state(4, 4 * ALIGN)), "too many frames");
        assert!(refused(state(0, ALIGN)), "bytes without frames");
        assert!(refused(state(1, 0)), "frames without bytes");
        assert!(refused(state(1, ALIGN + 1)), "unaligned");
        let mut s = state(1, ALIGN);
        s.size = 0;
        assert!(refused(s), "size");
        let mut s = state(1, ALIGN);
        s.frame = 0;
        assert!(refused(s), "frame");
        let mut s = state(1, ALIGN);
        s.published = true;
        assert!(refused(s), "published too early");
        let mut s = state(1, ALIGN);
        s.version = 1;
        assert!(refused(s), "version");

        let sized = |size| {
            let mut s = state(1, ALIGN);
            s.size = size;
            s.source_id.size = size;
            s
        };
        assert!(!refused(sized(MAX_FRAMES * ALIGN)), "most frames");
        assert!(refused(sized(MAX_FRAMES * ALIGN + 1)), "too many digests");
        let mut s = sized(MAX_INPUT);
        s.frame = MAX_FRAME;
        assert!(!refused(s), "largest input");
        let mut s = sized(MAX_INPUT + 1);
        s.frame = MAX_FRAME;
        assert!(refused(s), "input too large");
    }

    #[test]
    fn inplace_published_needs_the_final_name_alone() {
        for (part, output) in [(false, false), (true, false), (true, true)] {
            assert!(
                check_published(true, part, output).is_err(),
                "{part} {output}"
            );
            assert!(check_published(false, part, output).is_ok());
        }
        assert!(check_published(true, false, true).is_ok());
    }
}
