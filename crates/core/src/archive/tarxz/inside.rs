//! Resume points inside an xz block, between two LZMA2 chunks.
//!
//! A one-block stream (`xz -T1`, or xz before 5.4) has no block boundary
//! after its start, so without these nothing of it could be freed while it
//! extracts. Every LZMA chunk starts its range coder afresh, so between two
//! chunks the decoder's whole state is the dictionary and the LZMA state,
//! which the patched lzma-rust2 (vendor/lzma-rust2) saves and restores. The
//! engine writes the state to a snapshot file before it journals the point
//! (see `SolidWalker::keep_state`); docs/how-it-works.md, "Inside one xz
//! block or zstd frame", has the design and its measurements.
//!
//! Before a point is journaled, the state is read back from the disk, a
//! second decoder is restored from what was read and saved again to the
//! same bytes, and the next [`NEXT`] bytes it decodes have to match what
//! the running decoder gives. The journal records their SHA-256, and a
//! resumed run, whose decoder comes from the file, checks it again before
//! anything is touched.
//!
//! Without the patched crate (a build against crates.io's copy, as `cargo
//! install` makes), [`usable`] refuses every block and [`Inner`] has no
//! values, so a one-block stream is refused in place as before.

use super::{Block, Check, Filter, dict_for};

/// The largest dictionary a point inside a block is taken with. The state
/// is about this large, kept twice on the disk (the file in force and the
/// one being written), and in memory up to four times for a moment while
/// it is checked (the running decoder's, what was read back, the second
/// decoder's, and what that one saves back to): 64 MiB on a 64-bit desktop,
/// 16 MiB on Android and in 32-bit builds.
pub(super) const MAX_DICT: u32 = crate::platform::SNAPSHOT_DICT_MAX;

/// The LZMA state besides the dictionary is under 30 KiB; this covers it
/// with room to spare in the space plan.
const STATE_MARGIN: u64 = 64 << 10;

/// How much output after a point a decoder restored from its snapshot must
/// decode the same as the running one before the point is journaled.
#[cfg_attr(not(lzma_snapshot), allow(dead_code))]
const NEXT: u64 = 1 << 20;

/// The dictionary a decoder inside `b` is made with, or why a point cannot
/// be taken inside it: the end of a sentence that starts "the archive's
/// whole tar is inside one xz block".
pub(super) fn usable(b: &Block, check: Check) -> Result<u32, String> {
    if !cfg!(lzma_snapshot) {
        return Err(String::new());
    }
    let dict = match b.filters.as_slice() {
        [Filter::Lzma2 { dict_size }] => dict_for(*dict_size, b),
        _ => return Err(" behind a BCJ or delta filter".to_owned()),
    };
    match check {
        Check::Crc32 | Check::Crc64 => {}
        // An unchecked stream is refused in place on its own account.
        Check::None => return Err(String::new()),
        Check::Sha256 | Check::Other { .. } => {
            return Err(" checked with SHA-256".to_owned());
        }
    }
    if dict > MAX_DICT {
        return Err(format!(
            " with a {} dictionary, which needs too much room to resume",
            crate::human(u64::from(dict))
        ));
    }
    Ok(dict)
}

/// The two snapshot files a stream with points inside a block of `dict`
/// keeps at most, for the space plan.
pub(super) fn side(dict: u32, b: &Block) -> u64 {
    2 * (u64::from(dict).min(b.uncomp_len) + STATE_MARGIN)
}

/// Where a block's compressed data ends and its check lies, from the
/// index alone: a resumed run whose point is inside the block may have
/// freed its header. The index records header plus data plus check
/// (`unpadded`); padding to a multiple of four comes before the check.
pub(super) fn data_end_and_check(b: &Block, check: Check) -> Option<(u64, u64)> {
    let before_check = b.unpadded.checked_sub(check.size())?;
    let data_end = b.header_off.checked_add(before_check)?;
    let check_off = b
        .header_off
        .checked_add(before_check.checked_next_multiple_of(4)?)?;
    Some((data_end, check_off))
}

#[cfg(lzma_snapshot)]
pub(super) use real::Inner;

#[cfg(not(lzma_snapshot))]
pub(super) use stub::Inner;

#[cfg(lzma_snapshot)]
mod real {
    use std::sync::Arc;

    use anyhow::{Context, Result, anyhow, bail};
    use lzma_rust2::Lzma2Reader;
    use sha2::{Digest, Sha256};

    use super::super::Bytes;
    use super::NEXT;
    use crate::archive::Keep;
    use crate::archive::storage::Storage;
    use crate::archive::targz::Inside;

    /// The decoder of a block with points inside it, and what the point
    /// being taken has gathered.
    pub struct Inner {
        reader: Lzma2Reader<Bytes>,
        dict: u32,
        storage: Arc<Storage>,
        /// The archive byte the block's compressed data ends at.
        end: u64,
        /// The block's output handed out so far.
        out: u64,
        /// Output decoded while a point was checked, handed out next.
        ahead: Vec<u8>,
        ahead_at: usize,
        /// A resumed decoder: how much of its first output is still to be
        /// compared with what the point recorded, and the hash so far.
        expect: Option<(u64, Sha256, Vec<u8>)>,
        /// The point [`Self::keep_state`] prepared, and the archive byte it
        /// is at.
        kept: Option<(u64, Inside)>,
        /// A saved state failed its check once: no point is taken inside
        /// the block any more, and the run goes on freeing nothing.
        failed: bool,
    }

    /// The decoder state the resume point names, from its snapshot file,
    /// checked against the length and SHA-256 the journal recorded. Without
    /// it nothing after the point can be decoded, and the archive bytes
    /// before the point may be gone, so a missing or changed file stops the
    /// walk here, before anything is touched.
    fn read_state(inside: &Inside) -> Result<Vec<u8>> {
        let path = inside
            .state_file
            .as_ref()
            .ok_or_else(|| anyhow!("the journal's resume point names no snapshot file"))?;
        let lost = |why: &str| {
            anyhow!(
                "{} {why}. It holds what the extraction needs to go on from where it stopped, \
                 and the archive before that point is already freed: put the file back to go \
                 on, as without it this extraction cannot be completed. The files extracted \
                 before that point are in the output folder; nothing was modified",
                path.display()
            )
        };
        let state = match std::fs::read(path) {
            Ok(state) => state,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(lost("is missing")),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if state.len() as u64 != inside.len || Sha256::digest(&state)[..] != inside.sha256[..] {
            return Err(lost("does not match the journal"));
        }
        Ok(state)
    }

    fn source(storage: &Arc<Storage>, from: u64, end: u64) -> Result<Bytes> {
        let mut reader = storage.reader(None);
        std::io::Seek::seek(&mut reader, std::io::SeekFrom::Start(from))
            .context("reading the block's compressed data")?;
        Ok(Bytes {
            reader,
            left: end.saturating_sub(from),
            stop: None,
        })
    }

    impl Inner {
        /// A decoder at the start of a block whose data is `from..end`.
        pub fn fresh(storage: &Arc<Storage>, from: u64, end: u64, dict: u32) -> Result<Self> {
            Ok(Self {
                reader: Lzma2Reader::new(source(storage, from, end)?, dict, None),
                dict,
                storage: storage.clone(),
                end,
                out: 0,
                ahead: Vec::new(),
                ahead_at: 0,
                expect: None,
                kept: None,
                failed: false,
            })
        }

        /// A decoder going on from a resume point at archive byte `from`,
        /// restored from the state the journal's snapshot file holds.
        pub fn resumed(
            storage: &Arc<Storage>,
            from: u64,
            end: u64,
            inside: &Inside,
        ) -> Result<Self> {
            let state = read_state(inside)?;
            let reader = Lzma2Reader::restore(source(storage, from, end)?, inside.dict, &state)
                .map_err(|e| {
                    anyhow!(
                        "the decoder state the journal names does not load ({e}); the \
                         archive will not be modified"
                    )
                })?;
            Ok(Self {
                reader,
                dict: inside.dict,
                storage: storage.clone(),
                end,
                out: inside.out,
                ahead: Vec::new(),
                ahead_at: 0,
                expect: Some((inside.next_len, Sha256::new(), inside.next_sha256.clone())),
                kept: None,
                failed: false,
            })
        }

        /// The archive byte the next chunk header is read from.
        pub fn at(&self) -> u64 {
            self.end - self.reader.inner().left
        }

        /// Up to `buf.len()` bytes, never past the end of an LZMA2 chunk,
        /// so every chunk boundary is seen. 0 only at the stream's end.
        pub fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
            let n = if self.ahead_at < self.ahead.len() {
                let n = buf.len().min(self.ahead.len() - self.ahead_at);
                buf[..n].copy_from_slice(&self.ahead[self.ahead_at..self.ahead_at + n]);
                self.ahead_at += n;
                if self.ahead_at == self.ahead.len() {
                    self.ahead = Vec::new();
                    self.ahead_at = 0;
                }
                n
            } else {
                let want = match self.reader.chunk_remaining() {
                    0 => 1,
                    left => left,
                }
                .min(buf.len());
                std::io::Read::read(&mut self.reader, &mut buf[..want])?
            };
            self.out += n as u64;
            if let Some((left, hash, want)) = &mut self.expect {
                let k = (*left).min(n as u64) as usize;
                hash.update(&buf[..k]);
                *left -= k as u64;
                if *left == 0 {
                    let got = std::mem::take(hash).finalize();
                    if got[..] != want[..] {
                        bail!(
                            "the decoder state the journal names does not decode as it did \
                             when it was saved; the archive will not be modified"
                        );
                    }
                    self.expect = None;
                }
            }
            Ok(n)
        }

        /// Between two chunks, with nothing decoded ahead left to hand out
        /// and any resumed snapshot's verification bytes already checked.
        pub fn restartable(&self) -> bool {
            self.ahead.is_empty() && self.expect.is_none() && self.reader.at_chunk_boundary()
        }

        /// Saves the decoder's state through `keep` and checks the copy
        /// `keep` read back: it is the same bytes, it restores, it saves to
        /// the same bytes again, and the decoder it restores to gives the
        /// same next `NEXT` bytes (at most `left`, the block's output still
        /// to come) as this one, which are handed out next. `check` is the
        /// block's running check over the output so far. Whether the point
        /// may be journaled: not without `keep`, and never again once a
        /// check has failed, as the run then goes on without freeing more
        /// rather than trust a state that did not decode as it should.
        pub fn keep_state(&mut self, keep: Keep<'_>, check: u64, left: u64) -> Result<bool> {
            self.kept = None;
            let Some(keep) = keep else {
                return Ok(false);
            };
            if self.failed {
                return Ok(false);
            }
            let at = self.at();
            let state = self
                .reader
                .snapshot()
                .ok_or_else(|| anyhow!("no decoder state can be saved here"))?;
            let (len, sha256) = (state.len() as u64, Sha256::digest(&state).to_vec());
            let kept = keep.keep(&state)?;
            let same = kept.read_back == state;
            drop(state);
            let next = NEXT.min(left) as usize;
            let mut mine = vec![0u8; next];
            std::io::Read::read_exact(&mut self.reader, &mut mine)
                .context("decoding the archive's block")?;
            let trusted = same && self.decodes_the_same(at, &kept.read_back, &mine);
            let next_sha256 = Sha256::digest(&mine).to_vec();
            self.ahead = mine;
            self.ahead_at = 0;
            if !trusted {
                self.failed = true;
                return Ok(false);
            }
            self.kept = Some((
                at,
                Inside {
                    out: self.out,
                    check,
                    dict: self.dict,
                    xxh64: Vec::new(),
                    slot: kept.slot,
                    len,
                    sha256,
                    next_len: next as u64,
                    next_sha256,
                    state_file: None,
                },
            ));
            Ok(true)
        }

        /// Whether a decoder restored from `state` at archive byte `at`
        /// saves back to `state` and decodes `next` first.
        fn decodes_the_same(&self, at: u64, state: &[u8], next: &[u8]) -> bool {
            let Ok(source) = source(&self.storage, at, self.end) else {
                return false;
            };
            let Ok(mut restored) = Lzma2Reader::restore(source, self.dict, state) else {
                return false;
            };
            if restored.snapshot().as_deref() != Some(state) {
                return false;
            }
            let mut theirs = vec![0u8; next.len()];
            std::io::Read::read_exact(&mut restored, &mut theirs).is_ok() && theirs == next
        }

        /// The point [`Self::keep_state`] prepared: the archive byte it is
        /// at and what the journal records of it.
        pub fn point(&self) -> Result<(u64, Inside)> {
            self.kept
                .clone()
                .ok_or_else(|| anyhow!("a point inside an xz block was taken without its state"))
        }
    }
}

#[cfg(not(lzma_snapshot))]
mod stub {
    use std::sync::Arc;

    use anyhow::Result;

    use crate::archive::Keep;
    use crate::archive::storage::Storage;
    use crate::archive::targz::Inside;

    /// Never made: [`super::usable`] refuses every block in this build.
    pub enum Inner {}

    impl Inner {
        pub fn fresh(_: &Arc<Storage>, _: u64, _: u64, _: u32) -> Result<Self> {
            anyhow::bail!("this build cannot resume inside an xz block")
        }

        pub fn resumed(_: &Arc<Storage>, _: u64, _: u64, _: &Inside) -> Result<Self> {
            anyhow::bail!(
                "the journal's resume point is inside an xz block, which this build cannot \
                 resume from; complete the extraction with the build that started it"
            )
        }

        pub fn at(&self) -> u64 {
            match *self {}
        }

        pub fn fill(&mut self, _: &mut [u8]) -> Result<usize> {
            match *self {}
        }

        pub fn restartable(&self) -> bool {
            match *self {}
        }

        pub fn keep_state(&mut self, _: Keep<'_>, _: u64, _: u64) -> Result<bool> {
            match *self {}
        }

        pub fn point(&self) -> Result<(u64, Inside)> {
            match *self {}
        }
    }
}
