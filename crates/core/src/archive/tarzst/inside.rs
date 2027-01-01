//! Resume points inside a zstd frame, between two of its blocks.
//!
//! The `zstd` CLI writes one frame however many threads it uses, so without
//! these nothing of most `.tar.zst` files could be freed while they extract.
//! Between two blocks a frame decoder's whole state is the frame header,
//! the window of output the next blocks may copy from, the repeat offsets
//! and the entropy tables, which the patched ruzstd (vendor/ruzstd) saves
//! and restores. The engine writes the state to a snapshot file before it
//! journals the point (see `SolidWalker::keep_state`); docs/how-it-works.md,
//! "Inside one xz block or zstd frame", has the design and its measurements.
//!
//! ruzstd hands out a byte only once it has left the window, so at a point
//! the window is output not yet handed out: the snapshot holds it, and a
//! restored decoder hands it out first. The frame's XXH64 is computed here
//! over what is handed out ([`super::xxh64`]), and the point carries its
//! state.
//!
//! Only a run that frees the archive decodes with ruzstd, in both of its
//! passes: the one that checks the frame before anything is freed and the
//! one that extracts it, so the decoder that extracts is the one whose
//! checksum passed. Everything else (listing, checking, a run that keeps the
//! archive) decodes with libzstd, which is about twice as fast.
//!
//! Before a point is journaled, the state is read back from the disk, a
//! second decoder is restored from what was read and saved again to the
//! same bytes, and the output both give next, the window and [`NEXT`] bytes
//! decoded after the point, has to be the same. The journal records its
//! SHA-256, and a resumed run, whose decoder comes from the file, checks it
//! again before anything is touched.
//!
//! Without the patched crate (a build against crates.io's copy, as `cargo
//! install` makes), [`usable`] refuses every frame and [`Inner`] has no
//! values, so a one-frame stream is refused in place as before.

use super::Frame;

/// The largest window a point inside a frame is taken with. The state is
/// about this large, kept twice on the disk (the file in force and the one
/// being written), and in memory up to four times for a moment while it is
/// checked (the running decoder's window, what was read back, the second
/// decoder's, and what that one saves back to), with the output decoded
/// ahead for the check on top: 64 MiB on a 64-bit desktop, 16 MiB on
/// Android and in 32-bit builds.
pub(super) const MAX_WINDOW: u64 = crate::platform::SNAPSHOT_DICT_MAX as u64;

/// The frame header, the tables and the counters besides the window come
/// to under 2 KiB; this covers them with room to spare in the space plan.
const STATE_MARGIN: u64 = 64 << 10;

/// How much output decoded after a point a decoder restored from its
/// snapshot must give the same as the running one before the point is
/// journaled. The window held at the point comes before it.
const NEXT: u64 = 1 << 20;

/// Why a point cannot be taken inside the stream's one frame `f`: the end
/// of a sentence that starts "the archive's whole tar is inside one zstd
/// frame". Empty when there is nothing more to say than that.
pub(super) fn usable(f: &Frame) -> Result<(), String> {
    if !cfg!(zstd_snapshot) || f.dictionary.is_some() || !f.checksum {
        // A frame with no checksum, or one that needs a dictionary, is
        // refused in place on its own account.
        return Err(String::new());
    }
    if f.window > MAX_WINDOW {
        return Err(format!(
            " with a {} window (zstd --long), which needs too much room to resume",
            crate::human(f.window)
        ));
    }
    Ok(())
}

/// The two snapshot files a stream with points inside a frame whose window
/// is `window` keeps at most, for the space plan. The window held is never
/// more than the frame's output, when its header gives it.
pub(super) fn side(window: u64, content: Option<u64>) -> u64 {
    2 * (window.min(content.unwrap_or(u64::MAX)) + STATE_MARGIN)
}

/// The profile a walk with points inside the frame `f` would measure,
/// worked out from the one libzstd's walk measured (`scanned`, with no
/// point but the stream's start) and `tar`, the stream's decoded size.
/// What a point frees is the frame's bytes before it, and the output
/// handed out by then is a window behind what was decoded, so this assumes
/// the frame's bytes and the files on disk keep pace with the output across
/// the frame. Points come after every block, which holds at most 128 KiB,
/// once the window and [`NEXT`] bytes after the last point were checked:
/// between two of them the files grow by those, and after the last one by
/// the window handed out at the frame's end.
pub(super) fn estimate(scanned: &super::Profile, f: &Frame, tar: u64) -> super::Profile {
    let files = scanned.files as f64;
    let tar = tar.max(1) as f64;
    let comp = (f.end - f.start) as f64;
    let window = f.window as f64;
    let per_tar = files / tar;
    // The most the files exceed the frame bytes consumed, at the last point:
    // everything but the window written, the whole frame but its last
    // block consumed.
    let lead = files * (1.0 - window / tar).max(0.0) - comp;
    let gap = ((window + NEXT as f64 + f64::from(128u32 << 10)) * per_tar).ceil();
    super::Profile {
        lead: (lead.ceil() as i128).max(scanned.lead),
        gap: (gap as u64).min(scanned.files).max(scanned.gap.min(4096)),
        estimated: true,
        ..scanned.clone()
    }
}

#[cfg(zstd_snapshot)]
pub(super) use real::Inner;

#[cfg(not(zstd_snapshot))]
pub(super) use stub::Inner;

#[cfg(zstd_snapshot)]
mod real {
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::Arc;

    use anyhow::{Context, Result, anyhow, bail};
    use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
    use sha2::{Digest, Sha256};

    use super::super::Bytes;
    use super::super::xxh64::Xxh64;
    use super::{MAX_WINDOW, NEXT};
    use crate::archive::Keep;
    use crate::archive::storage::Storage;
    use crate::archive::targz::Inside;

    /// The decoder of a frame with points inside it, and what the point
    /// being taken has gathered.
    pub struct Inner {
        decoder: FrameDecoder,
        source: Bytes,
        storage: Arc<Storage>,
        /// The archive byte the frame ends at, its checksum included.
        end: u64,
        /// The frame's window, which a point records.
        window: u32,
        /// The frame's output handed out so far, and its XXH64.
        out: u64,
        hash: Xxh64,
        /// Whether the frame's checksum was compared, once all of its
        /// output was handed out.
        checked: bool,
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
        /// the frame any more, and the run goes on freeing nothing.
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
        reader
            .seek(SeekFrom::Start(from))
            .context("reading the zstd frame")?;
        Ok(Bytes {
            reader,
            left: end.saturating_sub(from),
        })
    }

    /// Everything `d` lets go of now, added to `out`.
    fn read_out(d: &mut FrameDecoder, out: &mut Vec<u8>) -> Result<()> {
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match d.read(&mut buf)? {
                0 => return Ok(()),
                n => out.extend_from_slice(&buf[..n]),
            }
        }
    }

    impl Inner {
        /// A decoder at the start of the frame `start..end`.
        pub fn fresh(storage: &Arc<Storage>, start: u64, end: u64, window: u64) -> Result<Self> {
            let mut source = source(storage, start, end)?;
            let mut decoder = FrameDecoder::new();
            decoder.set_max_window_size(MAX_WINDOW);
            decoder
                .reset(&mut source)
                .map_err(|e| anyhow!("reading the zstd frame's header: {e}"))?;
            Ok(Self::with(
                decoder,
                source,
                storage,
                end,
                window,
                0,
                Xxh64::new(),
            ))
        }

        fn with(
            decoder: FrameDecoder,
            source: Bytes,
            storage: &Arc<Storage>,
            end: u64,
            window: u64,
            out: u64,
            hash: Xxh64,
        ) -> Self {
            Self {
                decoder,
                source,
                storage: storage.clone(),
                end,
                window: u32::try_from(window).unwrap_or(u32::MAX),
                out,
                hash,
                checked: false,
                ahead: Vec::new(),
                ahead_at: 0,
                expect: None,
                kept: None,
                failed: false,
            }
        }

        /// A decoder going on from a resume point at archive byte `from`,
        /// restored from the state the journal's snapshot file holds.
        pub fn resumed(
            storage: &Arc<Storage>,
            from: u64,
            end: u64,
            inside: &Inside,
        ) -> Result<Self> {
            let inconsistent = || {
                anyhow!(
                    "the journal's resume point is inconsistent; the archive will not be modified"
                )
            };
            let hash = Xxh64::load(&inside.xxh64).ok_or_else(inconsistent)?;
            let state = read_state(inside)?;
            let decoder = FrameDecoder::restore(&state, MAX_WINDOW).map_err(|e| {
                anyhow!(
                    "the decoder state the journal names does not load ({e}); the archive \
                     will not be modified"
                )
            })?;
            let mut inner = Self::with(
                decoder,
                source(storage, from, end)?,
                storage,
                end,
                u64::from(inside.dict),
                inside.out,
                hash,
            );
            inner.expect = Some((inside.next_len, Sha256::new(), inside.next_sha256.clone()));
            Ok(inner)
        }

        /// The archive byte the next block header is read from.
        pub fn at(&self) -> u64 {
            self.end - self.source.left
        }

        /// Up to `buf.len()` bytes of output. 0 only at the frame's end,
        /// once its checksum has passed: the bytes that complete the frame
        /// are handed out only after it did.
        pub fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
            loop {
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
                    self.decoder.read(buf)?
                };
                if n > 0 {
                    self.hand_out(&buf[..n])?;
                    return Ok(n);
                }
                if self.decoder.is_finished() {
                    self.finish()?;
                    return Ok(0);
                }
                self.decoder
                    .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(|e| anyhow!("{e}"))?;
            }
        }

        /// Counts and hashes output as it is handed out, compares a resumed
        /// decoder's first output with what its point recorded, and checks
        /// the frame once its last byte is out.
        fn hand_out(&mut self, out: &[u8]) -> Result<()> {
            self.out += out.len() as u64;
            self.hash.update(out);
            if let Some((left, hash, want)) = &mut self.expect {
                let k = (*left).min(out.len() as u64) as usize;
                hash.update(&out[..k]);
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
            if self.ahead.is_empty()
                && self.decoder.is_finished()
                && self.decoder.can_collect() == 0
            {
                self.finish()?;
            }
            Ok(())
        }

        /// The frame's checksum against the XXH64 of everything handed out,
        /// and the frame's end where the container says it is.
        fn finish(&mut self) -> Result<()> {
            if self.checked {
                return Ok(());
            }
            if self.expect.is_some() {
                bail!(
                    "the zstd frame ends before the output the journal's resume point recorded; \
                     the archive will not be modified"
                );
            }
            let stored = self
                .decoder
                .get_checksum_from_data()
                .ok_or_else(|| anyhow!("the zstd frame has no checksum"))?;
            if stored != self.hash.digest() as u32 {
                return Err(anyhow::Error::new(crate::archive::WrongChecksum)
                    .context("the archive's zstd frame fails its checksum; it is damaged"));
            }
            if self.source.left != 0 {
                bail!(
                    "the zstd frame ends {} bytes before its container says; it is damaged",
                    self.source.left
                );
            }
            self.checked = true;
            Ok(())
        }

        /// Between two blocks, with nothing decoded ahead or past the window
        /// left to hand out, and, for a resumed decoder, its first output
        /// already matched against what its point recorded.
        pub fn restartable(&self) -> bool {
            self.ahead.is_empty() && self.expect.is_none() && self.decoder.can_snapshot()
        }

        /// Saves the decoder's state through `keep` and checks the copy
        /// `keep` read back: it is the same bytes, it restores, it saves to
        /// the same bytes again, and the decoder it restores to gives the
        /// same output as this one over the window and [`NEXT`] bytes after
        /// (or to the frame's end), which are handed out next. Whether the
        /// point may be journaled: not without `keep`, and never again once
        /// a check has failed, as the run then goes on without freeing more
        /// rather than trust a state that did not decode as it should.
        pub fn keep_state(&mut self, keep: Keep<'_>) -> Result<bool> {
            self.kept = None;
            let Some(keep) = keep else {
                return Ok(false);
            };
            if self.failed {
                return Ok(false);
            }
            let at = self.at();
            let state = self
                .decoder
                .snapshot()
                .ok_or_else(|| anyhow!("no decoder state can be saved here"))?;
            let (len, sha256) = (state.len() as u64, Sha256::digest(&state).to_vec());
            let kept = keep.keep(&state)?;
            let same = kept.read_back == state;
            drop(state);
            let restored = self.restored(at, kept.read_back);
            // This decoder's output from the point: the window it holds,
            // then at least NEXT bytes more.
            let want = u64::from(self.window).saturating_add(NEXT) as usize;
            let mut mine = Vec::new();
            while mine.len() < want && !self.decoder.is_finished() {
                self.decoder
                    .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(|e| anyhow!("{e}"))
                    .context("decoding the zstd frame")?;
                read_out(&mut self.decoder, &mut mine)?;
            }
            read_out(&mut self.decoder, &mut mine)?;
            let trusted = same
                && restored.is_some_and(|(mut d, mut src)| {
                    let ended = self.decoder.is_finished();
                    decodes_the_same(&mut d, &mut src, &mine, &self.decoder, ended)
                });
            let next_sha256 = Sha256::digest(&mine).to_vec();
            let next_len = mine.len() as u64;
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
                    check: 0,
                    dict: self.window,
                    xxh64: self.hash.save(),
                    slot: kept.slot,
                    len,
                    sha256,
                    next_len,
                    next_sha256,
                    state_file: None,
                },
            ));
            Ok(true)
        }

        /// A decoder restored from `state` at archive byte `at`, if it
        /// restores and saves back to `state`, and the frame from there.
        fn restored(&self, at: u64, state: Vec<u8>) -> Option<(FrameDecoder, Bytes)> {
            let d = FrameDecoder::restore(&state, MAX_WINDOW).ok()?;
            if d.snapshot().as_deref() != Some(&state[..]) {
                return None;
            }
            drop(state);
            Some((d, source(&self.storage, at, self.end).ok()?))
        }

        /// The point [`Self::keep_state`] prepared: the archive byte it is
        /// at and what the journal records of it.
        pub fn point(&self) -> Result<(u64, Inside)> {
            self.kept
                .clone()
                .ok_or_else(|| anyhow!("a point inside a zstd frame was taken without its state"))
        }
    }

    /// Whether `d` hands out `next` first and nothing else on the way, and,
    /// when `ended` (the running decoder reached the frame's end), ends
    /// right there with the same stored checksum as `mine`.
    fn decodes_the_same(
        d: &mut FrameDecoder,
        src: &mut Bytes,
        next: &[u8],
        mine: &FrameDecoder,
        ended: bool,
    ) -> bool {
        let mut buf = vec![0u8; 64 << 10];
        let mut at = 0;
        loop {
            match d.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    if next.get(at..at + n) != Some(&buf[..n]) {
                        return false;
                    }
                    at += n;
                    continue;
                }
                Err(_) => return false,
            }
            if at == next.len() && (!ended || d.is_finished()) {
                break;
            }
            if d.is_finished()
                || d.decode_blocks(&mut *src, BlockDecodingStrategy::UptoBlocks(1))
                    .is_err()
            {
                return false;
            }
        }
        d.is_finished() == ended
            && (!ended || d.get_checksum_from_data() == mine.get_checksum_from_data())
    }
}

#[cfg(not(zstd_snapshot))]
mod stub {
    use std::sync::Arc;

    use anyhow::Result;

    use crate::archive::Keep;
    use crate::archive::storage::Storage;
    use crate::archive::targz::Inside;

    /// Never made: [`super::usable`] refuses every frame in this build.
    pub enum Inner {}

    impl Inner {
        pub fn fresh(_: &Arc<Storage>, _: u64, _: u64, _: u64) -> Result<Self> {
            anyhow::bail!("this build cannot resume inside a zstd frame")
        }

        pub fn resumed(_: &Arc<Storage>, _: u64, _: u64, _: &Inside) -> Result<Self> {
            anyhow::bail!(
                "the journal's resume point is inside a zstd frame, which this build cannot \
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

        pub fn keep_state(&mut self, _: Keep<'_>) -> Result<bool> {
            match *self {}
        }

        pub fn point(&self) -> Result<(u64, Inside)> {
            match *self {}
        }
    }
}
