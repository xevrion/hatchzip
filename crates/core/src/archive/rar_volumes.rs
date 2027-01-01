//! What the journal records about the volumes of a solid RAR while it is
//! extracted in place: enough to tell the run's own volumes from others put
//! under their names, before one is punched or deleted
//! (`docs/design/solid-rar.md`, section 6).
//!
//! A set made again has the same volume names, lengths and main headers, and
//! a file written over in place keeps its file number. So a volume whose
//! files are all out is known by what its freed range holds: every piece of
//! it reads as zeros, or as the bytes whose SHA-256 was recorded before it
//! was punched. A partial punch can be completed on resume, with additional
//! identity checks, before the strict deletion check runs.
//!
//! None of this needs UnRAR, so a build without it still reads the journal.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Damaged;
use super::storage::Storage;
use super::targz::hex;
use crate::platform;

/// The most of a volume one recorded SHA-256 covers.
pub(crate) const PIECE: u64 = 16 << 20;

/// The smallest punch alignment used by the supported filesystems.
pub(crate) const CHUNK: usize = 4096;

/// How much is read at a time.
const BUF: usize = 1 << 20;

/// The length of a SHA-256.
const SUM: usize = 32;

/// One entry for each volume of the set, in order.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(transparent)]
pub struct Volumes(pub Vec<Volume>);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// The file's number, where the file system keeps one for good.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<u64>,
    /// Initially covers the whole volume. At a point, covers every byte
    /// before it outside the recorded pieces.
    /// The final commit extends coverage to the end of the volume.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "hex")]
    pub remaining_sha256: Vec<u8>,
    /// How long the volume's own first headers are, its signature to its
    /// main header. They are never freed: UnRAR opens no volume without.
    pub kept: u64,
    #[serde(with = "hex")]
    pub kept_sha256: Vec<u8>,
    /// The SHA-256 over the headers behind those, from the resume point on.
    /// Empty for a volume that lies before the point, which needs none.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "hex")]
    pub headers_sha256: Vec<u8>,
    /// Where the first piece freed begins. Every offset here is one in the
    /// volume.
    #[serde(default)]
    pub from: u64,
    /// Where each piece freed ends, which is where the next one begins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ends: Vec<u64>,
    /// The SHA-256 of what each piece held, one behind the other.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "hex")]
    pub sums: Vec<u8>,
    /// One list per piece. Older journals can prove only whole pieces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkSums>,
    /// The file at this volume's name is not the run's. Nothing in the
    /// volume is needed any more, so the run goes on and leaves it alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(transparent)]
pub struct ChunkSums(#[serde(with = "hex")] Vec<u8>);

/// A piece of a volume to free: which volume, and where in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    volume: usize,
    range: Range<u64>,
}

/// What a freed piece holds now.
#[derive(PartialEq)]
enum Holds {
    Zeros,
    Original,
    Other,
}

impl Volume {
    fn pieces(&self) -> impl Iterator<Item = (Range<u64>, &[u8])> {
        let starts = std::iter::once(self.from).chain(self.ends.iter().copied());
        starts
            .zip(&self.ends)
            .map(|(from, &to)| from..to)
            .zip(self.sums.chunks(SUM))
    }

    fn pending(&self) -> impl Iterator<Item = (Range<u64>, &[u8])> {
        self.pieces()
            .zip(&self.chunks)
            .filter_map(|(piece, chunks)| (!chunks.0.is_empty()).then_some(piece))
    }

    /// Where the next piece to free begins, aligned to `unit`.
    fn freed_to(&self, unit: u64) -> Option<u64> {
        match self.ends.last() {
            Some(&end) => Some(end),
            None => self.kept.checked_next_multiple_of(unit),
        }
    }

    /// Whether `file`, `len` bytes long when the run began, can only be the
    /// run's own volume: the file number, the length, the kept headers, and
    /// every freed piece.
    pub(crate) fn is(&self, file: &File, len: u64) -> io::Result<bool> {
        Ok(self.same_file(file, len)? && self.pieces_match(file)?)
    }

    pub(crate) fn same_file(&self, file: &File, len: u64) -> io::Result<bool> {
        Ok(self.matches_identity(&platform::file_identity(file)?, len)
            && self.keeps_headers(file)?)
    }

    fn matches_identity(&self, found: &platform::Identity, len: u64) -> bool {
        found.size == len && self.same_number(found)
    }

    pub(crate) fn same_number(&self, found: &platform::Identity) -> bool {
        self.id.is_none_or(|id| id == found.file)
            && self.device.is_none_or(|device| device == found.volume)
    }

    fn pieces_match(&self, file: &File) -> io::Result<bool> {
        let mut buf = vec![0; BUF];
        for (range, sum) in self.pieces() {
            if !matches!(
                holds(file, range, sum, &mut buf)?,
                Holds::Zeros | Holds::Original
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Check the consumed bytes even if no complete block was freed.
    pub(crate) fn consumed_matches(&self, file: &File, end: u64) -> io::Result<bool> {
        Ok(self.gaps_match(file, end)? && self.pieces_match(file)?)
    }

    fn gaps_match(&self, file: &File, end: u64) -> io::Result<bool> {
        Ok(self.ends.last().is_none_or(|&last| last <= end)
            && self.remaining_sha256.len() == SUM
            && self.remaining(file, end)? == self.remaining_sha256)
    }

    /// A hole can span more than one filesystem transaction. Where file
    /// numbers are kept, only the original file may finish such a punch.
    /// Elsewhere (FAT, exFAT, Android's shared storage) none was recorded,
    /// and the chunk digests decide, as the piece digests do for the rest.
    #[cfg(feature = "rar")]
    pub(crate) fn resume_pieces(
        &self,
        file: &File,
        len: u64,
        end: u64,
        v: usize,
        partial: &mut Vec<PartialPunch>,
    ) -> io::Result<bool> {
        if (!self.ends.is_empty() && !self.same_file(file, len)?) || !self.gaps_match(file, end)? {
            return Ok(false);
        }
        let mut buf = vec![0; BUF];
        for (i, (range, sum)) in self.pieces().enumerate() {
            match holds(file, range.clone(), sum, &mut buf)? {
                Holds::Original | Holds::Zeros => {}
                Holds::Other => {
                    let Some(chunks) = self.chunks.get(i) else {
                        return Ok(false);
                    };
                    let Some(hash) = chunks.verify(file, range.clone(), &mut buf)? else {
                        return Ok(false);
                    };
                    partial.push(PartialPunch { v, range, hash });
                }
            }
        }
        Ok(true)
    }

    // Never extend a checkpoint by trusting whatever is at its offset now.
    // Its pieces may already be holes, so only reread the alignment gaps.
    fn check_remaining(&self, file: &File, end: u64, path: &Path) -> Result<()> {
        if self
            .remaining(file, end)
            .with_context(|| format!("checking {}", path.display()))?
            != self.remaining_sha256
        {
            return Err(changed(path));
        }
        Ok(())
    }

    fn remaining(&self, file: &File, len: u64) -> io::Result<Vec<u8>> {
        let mut sha = Sha256::new();
        let mut buf = vec![0; BUF];
        // The pieces form one contiguous range, or none at all.
        let (first, last) = self.ends.last().map_or((0, 0), |&end| (self.from, end));
        for range in [0..first, last..len] {
            let mut at = range.start;
            while at < range.end {
                let n = (range.end - at).min(BUF as u64) as usize;
                platform::read_exact_at(file, &mut buf[..n], at)?;
                sha.update(&buf[..n]);
                at += n as u64;
            }
        }
        Ok(sha.finalize().to_vec())
    }

    /// Whether the headers that are never freed are still what they were.
    pub(crate) fn keeps_headers(&self, file: &File) -> io::Result<bool> {
        let mut kept = vec![0; usize::try_from(self.kept).unwrap_or(usize::MAX)];
        match platform::read_exact_at(file, &mut kept, 0) {
            Ok(()) => Ok(Sha256::digest(&kept)[..] == self.kept_sha256[..]),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(feature = "rar")]
#[cfg_attr(not(rar_snapshot), allow(dead_code))]
pub(crate) struct PartialPunch {
    v: usize,
    range: Range<u64>,
    hash: [u8; SUM],
}

#[cfg(all(feature = "rar", rar_snapshot))]
impl PartialPunch {
    /// Recheck through the writable handle after the decoder has verified
    /// the rest of the set. The original journal already covers this range.
    pub(crate) fn finish(&self, storage: &Storage, volumes: &Volumes) -> Result<()> {
        let part = &storage.parts()[self.v];
        let was = &volumes.0[self.v];
        let file = volume(storage, self.v, was.id)?;
        let range = self.range.clone();
        if !was
            .same_file(&file, part.len)
            .with_context(|| format!("checking {}", part.path.display()))?
            || holds(&file, range.clone(), &self.hash, &mut vec![0; BUF])
                .with_context(|| format!("checking {}", part.path.display()))?
                != Holds::Original
        {
            return Err(changed(&part.path));
        }
        if !platform::punch_hole(&file, range.start, range.end - range.start)
            .with_context(|| format!("finishing a punch in {}", part.path.display()))?
        {
            bail!(
                "{} cannot free the interrupted range. Resume on a filesystem that supports holes",
                part.path.display()
            );
        }
        Ok(())
    }
}

#[cfg(feature = "rar")]
impl ChunkSums {
    // Bind the recheck on the writable handle to exactly the bytes verified here.
    fn verify(
        &self,
        file: &File,
        range: Range<u64>,
        buf: &mut [u8],
    ) -> io::Result<Option<[u8; SUM]>> {
        let mut sums = self.0.chunks_exact(SUM);
        let mut sha = Sha256::new();
        let mut at = range.start;
        while at < range.end {
            let n = (range.end - at).min(buf.len() as u64) as usize;
            platform::read_exact_at(file, &mut buf[..n], at)?;
            for chunk in buf[..n].chunks(CHUNK) {
                let Some(sum) = sums.next() else {
                    return Ok(None);
                };
                if chunk.iter().any(|&b| b != 0) && Sha256::digest(chunk)[..] != *sum {
                    return Ok(None);
                }
            }
            sha.update(&buf[..n]);
            at += n as u64;
        }
        Ok(Some(sha.finalize().into()))
    }
}

/// What `range` of `file` holds, where the SHA-256 of its original bytes is
/// `sum`. A hole is all zeros and needs no hashing.
fn holds(file: &File, range: Range<u64>, sum: &[u8], buf: &mut [u8]) -> io::Result<Holds> {
    let mut sha = Sha256::new();
    let mut zeros = 0;
    let mut at = range.start;
    while at < range.end {
        let n = (range.end - at).min(buf.len() as u64) as usize;
        platform::read_exact_at(file, &mut buf[..n], at)?;
        if zeros == at - range.start && buf[..n].iter().all(|&b| b == 0) {
            zeros += n as u64;
        } else {
            if zeros > 0 && zeros == at - range.start {
                // The first piece that is not zeros: those before it count.
                let blank = [0; 4096];
                let mut left = zeros;
                while left > 0 {
                    let k = left.min(blank.len() as u64) as usize;
                    sha.update(&blank[..k]);
                    left -= k as u64;
                }
            }
            sha.update(&buf[..n]);
        }
        at += n as u64;
    }
    Ok(if zeros == range.end - range.start {
        Holds::Zeros
    } else {
        let hash: [u8; SUM] = sha.finalize().into();
        if hash == sum {
            Holds::Original
        } else {
            Holds::Other
        }
    })
}

/// Volume `v`, open for writing, checked to be the file the run knows it as.
fn volume(storage: &Storage, v: usize, id: Option<u64>) -> Result<File> {
    let path = &storage.parts()[v].path;
    let file = storage
        .volume_for_punching(v)
        .with_context(|| format!("opening {}", path.display()))?;
    if let Some(id) = id
        && platform::file_identity(&file)
            .with_context(|| format!("identifying {}", path.display()))?
            .file
            != id
    {
        bail!(
            "{} was replaced during the extraction, so nothing more was freed. Put the original \
             volume back and run the same command again",
            path.display()
        );
    }
    Ok(file)
}

impl Volumes {
    /// Whether this can describe the set `parts` lists. Read from a journal,
    /// so nothing here is trusted.
    pub(crate) fn fits(&self, parts: &[(PathBuf, u64)]) -> bool {
        self.0.len() == parts.len()
            && self.0.iter().zip(parts).all(|(v, (_, len))| {
                let ends = std::iter::once(v.from).chain(v.ends.iter().copied());
                v.kept > 0
                    && v.kept <= *len
                    && v.kept_sha256.len() == SUM
                    && matches!(v.headers_sha256.len(), 0 | SUM)
                    && (v.ends.is_empty() || v.from >= v.kept)
                    && ends.clone().zip(ends.skip(1)).all(|(a, b)| a < b)
                    && v.ends.last().is_none_or(|end| end <= len)
                    && (v.chunks.is_empty()
                        || (v.chunks.len() == v.ends.len()
                            && v.pieces().zip(&v.chunks).all(|((range, _), chunks)| {
                                chunks.0.is_empty()
                                    || (range.end - range.start)
                                        .div_ceil(CHUNK as u64)
                                        .checked_mul(SUM as u64)
                                        == Some(chunks.0.len() as u64)
                            })))
                    && Some(v.sums.len()) == v.ends.len().checked_mul(SUM)
            })
    }

    /// Before the first point even restore needs to distinguish an exact
    /// copy from a volume with the same headers and different packed data.
    pub(crate) fn bind_initial(&mut self, storage: &Storage) -> Result<()> {
        for (v, (entry, part)) in self.0.iter_mut().zip(storage.parts()).enumerate() {
            let file = storage
                .volume_for_reading(v)
                .with_context(|| format!("opening {}", part.path.display()))?;
            if !entry
                .same_file(&file, part.len)
                .with_context(|| format!("checking {}", part.path.display()))?
            {
                return Err(changed(&part.path));
            }
            entry.remaining_sha256 = entry
                .remaining(&file, part.len)
                .with_context(|| format!("checking {}", part.path.display()))?;
        }
        Ok(())
    }

    /// Only the point in force needs chunk hashes. Earlier pieces still
    /// need their whole digest for the final deletion check.
    fn carry(&mut self, before: &Self) {
        for (now, was) in self.0.iter_mut().zip(&before.0) {
            now.from = was.from;
            now.ends.clone_from(&was.ends);
            now.sums.clone_from(&was.sums);
            now.chunks.clear();
        }
    }

    /// Finish retries while the old journal still covers a second crash.
    /// Never discard a chunk list until the punch is durable and checked.
    pub(crate) fn advance(&mut self, storage: &Storage, before: &Self, retry: bool) -> Result<()> {
        if retry {
            let pending = self.not_freed(storage, before)?;
            if !self.free(storage, &pending)? {
                bail!(
                    "Cannot finish freeing the RAR volumes. Resume on a filesystem that supports holes"
                );
            }
        }
        let mut buf = vec![0; BUF];
        for (v, (now, was)) in self.0.iter().zip(&before.0).enumerate() {
            if now.left || was.chunks.is_empty() {
                continue;
            }
            let path = &storage.parts()[v].path;
            let file = volume(storage, v, was.id)?;
            file.sync_all()
                .with_context(|| format!("flushing {}", path.display()))?;
            for (range, sum) in was.pending() {
                if holds(&file, range, sum, &mut buf)
                    .with_context(|| format!("checking {}", path.display()))?
                    == Holds::Other
                {
                    return Err(changed(path));
                }
            }
        }
        self.carry(before);
        Ok(())
    }

    /// Adds what lies before `to`, an offset in the joined archive, and is
    /// not freed yet, with the SHA-256 of what it holds, and returns it for
    /// [`Self::free`] once the journal names it.
    ///
    /// Pieces are aligned to the filesystem's freeing unit. A power loss
    /// can still leave only some of a piece's blocks freed.
    pub(crate) fn add_freed(
        &mut self,
        storage: &Storage,
        to: u64,
        unit: u64,
    ) -> Result<Vec<Piece>> {
        let unit = unit.max(1);
        let mut added = Vec::new();
        let mut buf = vec![0; BUF];
        for (v, part) in storage.parts().iter().enumerate() {
            let Some(entry) = self.0.get_mut(v).filter(|_| part.start < to) else {
                break;
            };
            let end = (to - part.start).min(part.len) / unit * unit;
            let Some(mut at) = entry.freed_to(unit).filter(|&at| at < end && !entry.left) else {
                continue;
            };
            let file = volume(storage, v, entry.id)?;
            if entry.ends.is_empty() {
                entry.from = at;
            }
            entry
                .chunks
                .resize_with(entry.ends.len(), ChunkSums::default);
            while at < end {
                let mut chunks = ChunkSums::default();
                let piece = at..end.min(at.saturating_add(PIECE));
                let mut sha = Sha256::new();
                while at < piece.end {
                    let n = (piece.end - at).min(buf.len() as u64) as usize;
                    platform::read_exact_at(&file, &mut buf[..n], at)
                        .with_context(|| format!("reading {}", part.path.display()))?;
                    for chunk in buf[..n].chunks(CHUNK) {
                        chunks.0.extend(Sha256::digest(chunk));
                    }
                    sha.update(&buf[..n]);
                    at += n as u64;
                }
                entry.ends.push(piece.end);
                entry.sums.extend(sha.finalize());
                entry.chunks.push(chunks);
                added.push(Piece {
                    volume: v,
                    range: piece,
                });
            }
        }
        Ok(added)
    }

    /// Bind the alignment gaps as well as the pieces. Once a volume lies
    /// wholly before the previous point, never replace its original digest.
    pub(crate) fn record_consumed(
        &mut self,
        storage: &Storage,
        to: u64,
        before: Option<(&Self, u64)>,
    ) -> Result<()> {
        for (v, (entry, part)) in self.0.iter_mut().zip(storage.parts()).enumerate() {
            if part.start >= to {
                break;
            }
            if entry.left {
                continue;
            }
            if let Some(was) = before.map(|(b, _)| &b.0[v])
                && was.headers_sha256.is_empty()
                && was.ends.last() == entry.ends.last()
            {
                entry.remaining_sha256.clone_from(&was.remaining_sha256);
                continue;
            }
            let file = volume(storage, v, entry.id)?;
            if let Some((before, at)) = before
                && part.start < at
            {
                before.0[v].check_remaining(&file, (at - part.start).min(part.len), &part.path)?;
            }
            entry.remaining_sha256 = entry
                .remaining(&file, (to - part.start).min(part.len))
                .with_context(|| format!("checking {}", part.path.display()))?;
        }
        Ok(())
    }

    /// The recorded pieces that still hold what they did, because a run was
    /// stopped before it punched them, or a power cut brought them back.
    fn not_freed(&self, storage: &Storage, before: &Self) -> Result<Vec<Piece>> {
        let mut found = Vec::new();
        let mut buf = vec![0; BUF];
        for (v, entry) in before.0.iter().enumerate() {
            if self.0[v].left || entry.chunks.is_empty() {
                continue;
            }
            let file = volume(storage, v, entry.id)?;
            for (range, sum) in entry.pending() {
                let now = holds(&file, range.clone(), sum, &mut buf)
                    .with_context(|| format!("reading {}", storage.parts()[v].path.display()))?;
                if now == Holds::Original {
                    found.push(Piece { volume: v, range });
                }
            }
        }
        Ok(found)
    }

    /// Gives back the space of `pieces`. Returns false if the file system
    /// can't.
    pub(crate) fn free(&self, storage: &Storage, pieces: &[Piece]) -> Result<bool> {
        for of_one in pieces.chunk_by(|a, b| a.volume == b.volume) {
            let v = of_one[0].volume;
            let file = volume(storage, v, self.0[v].id)?;
            for Piece { range, .. } in of_one {
                let done = platform::punch_hole(&file, range.start, range.end - range.start)
                    .with_context(|| {
                        format!("freeing space in {}", storage.parts()[v].path.display())
                    })?;
                if !done {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Bind the final journal to the files that are about to be removed.
    /// A replacement must never acquire the original volume's identity.
    pub(crate) fn for_cleanup(
        &self,
        storage: &Storage,
        point: Option<(&Self, u64)>,
    ) -> Result<Self> {
        let mut records = self.clone();
        if let Some((point, _)) = point {
            records.carry(point);
        }
        for (v, (entry, part)) in records.0.iter_mut().zip(storage.parts()).enumerate() {
            if entry.left {
                continue;
            }
            let file = storage
                .volume_for_reading(v)
                .with_context(|| format!("opening {}", part.path.display()))?;
            let checked = platform::file_identity(&file)
                .with_context(|| format!("identifying {}", part.path.display()))?;
            if !entry.matches_identity(&checked, part.len) {
                entry.left = true;
                continue;
            }
            if !entry
                .keeps_headers(&file)
                .with_context(|| format!("checking {}", part.path.display()))?
            {
                return Err(changed(&part.path));
            }
            if let Some((before, at)) = point
                && part.start < at
            {
                let was = &before.0[v];
                if !was.chunks.is_empty() {
                    volume(storage, v, was.id)?
                        .sync_all()
                        .with_context(|| format!("flushing {}", part.path.display()))?;
                }
                let end = (at - part.start).min(part.len);
                if !was
                    .consumed_matches(&file, end)
                    .with_context(|| format!("checking {}", part.path.display()))?
                {
                    return Err(changed(&part.path));
                }
                if end == part.len {
                    entry.remaining_sha256.clone_from(&was.remaining_sha256);
                    continue;
                }
            }
            entry.remaining_sha256 = entry
                .remaining(&file, part.len)
                .with_context(|| format!("checking {}", part.path.display()))?;
        }
        Ok(records)
    }

    /// Check each name immediately before deleting it, last volume first.
    pub(crate) fn remove(&self, parts: &[(PathBuf, u64)], when: Removal) -> Result<Vec<PathBuf>> {
        let live = !matches!(when, Removal::Resume);
        let lowest = usize::from(matches!(when, Removal::Later));
        let mut first = match when {
            Removal::Finish(file) => Some(file),
            _ => None,
        };
        let mut left = Vec::new();
        for (v, (entry, (path, len))) in self.0.iter().zip(parts).enumerate().skip(lowest).rev() {
            let held = if v == 0 { first.take() } else { None };
            if !entry.left && remove_if_own(entry, path, *len, live, held)? {
                continue;
            }
            if std::fs::symlink_metadata(path).is_ok() {
                left.push(path.clone());
            }
        }
        left.reverse();
        Ok(left)
    }
}

pub(crate) enum Removal {
    /// The first volume stays locked until the links are made.
    Later,
    /// Keep reading through the run's handle until the last check.
    Finish(File),
    /// After a restart, leave and report files that no longer match.
    Resume,
}

fn changed(path: &Path) -> anyhow::Error {
    Damaged(anyhow::anyhow!(
        "{} changed during extraction. Put the original volume back and run the same command again",
        path.display()
    ))
    .into()
}

/// Whether nothing is at `path` any more, after deleting the volume there if
/// it is the run's own. One that cannot be read is not known to be.
fn remove_if_own(
    entry: &Volume,
    path: &Path,
    len: u64,
    live: bool,
    held: Option<File>,
) -> Result<bool> {
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    let file = match held.map_or_else(|| platform::open_read_no_follow(path), Ok) {
        Ok(file) => file,
        Err(e) if gone(&e) => return Ok(true),
        Err(_) => return Ok(false),
    };
    let Ok(checked) = platform::file_identity(&file) else {
        return Ok(false);
    };
    // Preview journals without a final digest cannot prove ownership.
    if entry.remaining_sha256.len() != SUM
        || !entry.is(&file, len).unwrap_or(false)
        || !entry
            .remaining(&file, len)
            .is_ok_and(|sum| sum == entry.remaining_sha256)
    {
        // After a restart an unrelated file may now occupy the name.
        if live && entry.matches_identity(&checked, len) {
            return Err(changed(path));
        }
        return Ok(false);
    }
    drop(file);
    // Reading the volume took a while, and the name is what gets deleted.
    match platform::path_identity(path) {
        Ok(now) if now == checked => {}
        Err(e) if gone(&e) => return Ok(true),
        _ => return Ok(false),
    }
    match std::fs::remove_file(path) {
        Err(e) if !gone(&e) => Err(e).with_context(|| format!("deleting {}", path.display())),
        _ => Ok(true),
    }
}

/// What to tell the person about volumes [`Volumes::remove`] left.
pub(crate) fn left_in_place(left: &[PathBuf]) -> Option<String> {
    let names: Vec<_> = left.iter().map(|p| p.display().to_string()).collect();
    match names.as_slice() {
        [] => None,
        [one] => Some(format!(
            "{one} is not the volume this extraction read, so it was left in place. Every file \
             of the archive is extracted; delete it if you do not need it"
        )),
        all => Some(format!(
            "{} are not the volumes this extraction read, so they were left in place. Every \
             file of the archive is extracted; delete them if you do not need them",
            all.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    const UNIT: u64 = 4096;

    /// Two volumes of five units each, whose first 100 bytes are kept, and
    /// the record a run starts with.
    fn set() -> (TempDir, Storage, Volumes, Vec<Vec<u8>>) {
        let dir = TempDir::new().unwrap();
        let bytes: Vec<Vec<u8>> = (1..=2u8)
            .map(|v| (0..5 * UNIT).map(|i| (i % 251) as u8 ^ v).collect())
            .collect();
        let paths: Vec<_> = bytes
            .iter()
            .enumerate()
            .map(|(v, b)| {
                let path = dir.path().join(format!("set.part{}.rar", v + 1));
                fs::write(&path, b).unwrap();
                (path, b.len() as u64)
            })
            .collect();
        let storage = Storage::from_parts(&paths, true).unwrap();
        let volumes = paths.iter().zip(&bytes).map(|((path, _), b)| Volume {
            id: Some(platform::path_identity(path).unwrap().file),
            device: Some(platform::path_identity(path).unwrap().volume),
            remaining_sha256: Vec::new(),
            kept: 100,
            kept_sha256: Sha256::digest(&b[..100]).to_vec(),
            headers_sha256: Vec::new(),
            from: 0,
            ends: Vec::new(),
            sums: Vec::new(),
            chunks: Vec::new(),
            left: false,
        });
        let volumes = Volumes(volumes.collect());
        (dir, storage, volumes, bytes)
    }

    fn write_at(path: &Path, at: u64, bytes: &[u8]) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        platform::write_all_at(&file, bytes, at).unwrap();
    }

    #[test]
    fn pieces_are_whole_units_and_go_on_where_the_last_ended() {
        let (_dir, storage, mut volumes, _) = set();
        let first = volumes.add_freed(&storage, 2 * UNIT + 7, UNIT).unwrap();
        // The unit with the kept headers and the one the point is in stay.
        assert_eq!(
            first,
            [Piece {
                volume: 0,
                range: UNIT..2 * UNIT
            }]
        );
        let next = volumes
            .add_freed(&storage, 5 * UNIT + 3 * UNIT, UNIT)
            .unwrap();
        assert_eq!(
            next,
            [
                Piece {
                    volume: 0,
                    range: 2 * UNIT..5 * UNIT
                },
                Piece {
                    volume: 1,
                    range: UNIT..3 * UNIT
                }
            ]
        );
        assert!(volumes.fits(&storage.record()));
        assert!(
            volumes
                .add_freed(&storage, 8 * UNIT, UNIT)
                .unwrap()
                .is_empty()
        );
    }

    /// A piece reads as zeros or as it was. Anything else, one byte of
    /// another file or a piece that is partly zeros, is not the run's.
    #[test]
    fn only_zeros_or_the_original_bytes_are_the_runs() {
        let (dir, storage, mut volumes, bytes) = set();
        volumes.add_freed(&storage, 5 * UNIT, UNIT).unwrap();
        // While a run holds the first volume, Windows lets no one write it.
        drop(storage);
        let path = dir.path().join("set.part1.rar");
        let own = || {
            let file = File::open(&path).unwrap();
            volumes.0[0].is(&file, 5 * UNIT).unwrap()
        };
        assert!(own());
        write_at(&path, UNIT, &vec![0; 4 * UNIT as usize]);
        assert!(own());
        write_at(&path, UNIT, &bytes[0][UNIT as usize..2 * UNIT as usize]);
        assert!(!own(), "partly zeros");
        write_at(&path, UNIT, &bytes[0][UNIT as usize..]);
        assert!(own());
        write_at(&path, 3 * UNIT, b"another file");
        assert!(!own(), "written over");
        write_at(&path, 0, &bytes[0]);
        write_at(&path, 99, b"?");
        assert!(!own(), "another main header");
        write_at(&path, 0, &bytes[0]);
        assert!(own());
        // The unit behind the kept headers is neither freed nor compared.
        write_at(&path, 100, b"?");
        assert!(own());
    }

    #[test]
    fn a_volume_that_is_not_the_runs_is_left_and_named() {
        let (dir, storage, mut volumes, bytes) = set();
        volumes.add_freed(&storage, 10 * UNIT, UNIT).unwrap();
        let parts = storage.record();
        let volumes = volumes.for_cleanup(&storage, None).unwrap();
        drop(storage);
        let [one, two] = ["set.part1.rar", "set.part2.rar"].map(|n| dir.path().join(n));
        write_at(&two, 2 * UNIT, b"someone else's");
        assert_eq!(volumes.remove(&parts, Removal::Resume).unwrap(), [&*two]);
        assert!(!one.exists() && two.exists());

        // A copy with the same bytes is another file.
        fs::write(&one, &bytes[0]).unwrap();
        if platform::path_identity(&one).unwrap().file != volumes.0[0].id.unwrap() {
            assert_eq!(
                volumes.remove(&parts[..1], Removal::Resume).unwrap(),
                [&*one]
            );
        }
        // One that is gone was deleted already.
        fs::remove_file(&one).unwrap();
        write_at(&two, 0, &bytes[1]);
        assert!(volumes.remove(&parts, Removal::Resume).unwrap().is_empty());
        assert!(!two.exists());
    }

    #[test]
    fn a_volume_replaced_during_the_run_is_not_punched() {
        let (dir, storage, mut volumes, bytes) = set();
        let pieces = volumes.add_freed(&storage, 10 * UNIT, UNIT).unwrap();
        let two = dir.path().join("set.part2.rar");
        let copy = dir.path().join("copy");
        fs::write(&copy, &bytes[1]).unwrap();
        fs::rename(&copy, &two).unwrap();
        let err = volumes.free(&storage, &pieces).unwrap_err();
        assert!(format!("{err:#}").contains("was replaced"), "{err:#}");
        assert!(fs::read(&two).unwrap() == bytes[1]);
    }

    #[test]
    fn what_was_not_punched_is_found_again() {
        let (_dir, storage, mut volumes, _) = set();
        volumes.add_freed(&storage, 3 * UNIT, UNIT).unwrap();
        let more = volumes.add_freed(&storage, 5 * UNIT, UNIT).unwrap();
        // Through the run's own handle, as a punch goes.
        let first = storage.volume_for_punching(0).unwrap();
        platform::write_all_at(&first, &vec![0; 2 * UNIT as usize], UNIT).unwrap();
        assert_eq!(volumes.not_freed(&storage, &volumes).unwrap(), more);
        volumes.0[0].left = true;
        assert!(volumes.not_freed(&storage, &volumes).unwrap().is_empty());
    }

    #[test]
    fn a_point_retires_only_confirmed_pieces() {
        let (_dir, storage, mut before, _) = set();
        before.add_freed(&storage, 3 * UNIT, UNIT).unwrap();
        before.add_freed(&storage, 5 * UNIT, UNIT).unwrap();
        let mut next = before.clone();
        let file = storage.volume_for_punching(0).unwrap();
        platform::write_all_at(&file, &vec![0; UNIT as usize], UNIT).unwrap();
        assert!(next.advance(&storage, &before, false).is_err());
        assert_eq!(next, before);

        // One piece is now all zeros and the other is still original.
        platform::write_all_at(&file, &vec![0; UNIT as usize], 2 * UNIT).unwrap();
        next.advance(&storage, &before, false).unwrap();
        assert!(next.0[0].chunks.is_empty());
        assert_eq!(next.0[0].sums, before.0[0].sums);
        assert!(next.not_freed(&storage, &next).unwrap().is_empty());
        assert!(next.0[0].is(&file, 5 * UNIT).unwrap());
    }

    #[test]
    fn a_record_that_cannot_be_this_sets_is_refused() {
        let (_dir, storage, mut volumes, _) = set();
        volumes.add_freed(&storage, 8 * UNIT, UNIT).unwrap();
        let parts = storage.record();
        assert!(volumes.fits(&parts));
        let broken: [fn(&mut Volumes); 11] = [
            |v| v.0.truncate(1),
            |v| v.0[0].kept = 0,
            |v| v.0[0].kept = u64::MAX,
            |v| v.0[0].kept_sha256.truncate(5),
            |v| v.0[0].headers_sha256 = vec![1],
            |v| v.0[0].from = 1,
            |v| v.0[0].ends = vec![5 * UNIT, 5 * UNIT],
            |v| v.0[1].ends = vec![6 * UNIT],
            |v| v.0[1].sums.truncate(31),
            |v| v.0[1].chunks[0].0.truncate(31),
            |v| v.0[0].chunks.push(ChunkSums::default()),
        ];
        for (i, spoil) in broken.iter().enumerate() {
            let mut bad = volumes.clone();
            spoil(&mut bad);
            assert!(!bad.fits(&parts), "{i}");
        }
    }
}
