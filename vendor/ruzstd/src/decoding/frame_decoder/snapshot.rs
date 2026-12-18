//! HatchZip: saving a frame decoder between two blocks and restoring it.
//!
//! Between two blocks, everything the rest of a frame needs is the frame
//! header, the window of output the next blocks may copy from, the three
//! repeat offsets, the Huffman table a treeless literals section reuses,
//! the three FSE tables (or RLE symbols) a repeat mode reuses, and the
//! counters. The literals, sequences and block buffers are filled afresh
//! by every block. A snapshot is taken only once everything past the
//! window has been read out, so the window held is exactly the output not
//! yet handed out, and a restored decoder hands it out first.
//!
//! `restore` checks everything it reads and returns an error, never
//! panics: the tables are rebuilt only from values the block decoder
//! itself could have left (see `FSETable::load` and `HuffmanTable::load`).

use super::{FrameDecoder, FrameDecoderState};
use crate::common::MAX_BLOCK_SIZE;
use crate::io::{Error, Read};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::convert::{TryFrom, TryInto};
use core::fmt;

const MAGIC: &[u8; 4] = b"HZS1";

/// Why a snapshot does not restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotError(&'static str);

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the zstd decoder snapshot {}", self.0)
    }
}

#[cfg(feature = "std")]
impl std::error::Error for SnapshotError {}

/// Keeps a copy of the bytes read through it: the frame header, which a
/// snapshot carries since the source's copy may be gone by then.
pub(super) struct Recording<R> {
    inner: R,
    pub(super) bytes: Vec<u8>,
}

impl<R> Recording<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            bytes: Vec::new(),
        }
    }
}

impl<R: Read> Read for Recording<R> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let n = self.inner.read(buf)?;
        self.bytes.extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

/// Reads a snapshot front to back; `None` once it runs out.
pub(crate) struct Source<'a>(&'a [u8]);

impl<'a> Source<'a> {
    pub(crate) fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
}

fn put_rle(out: &mut Vec<u8>, rle: Option<u8>) {
    match rle {
        None => out.extend_from_slice(&[0, 0]),
        Some(b) => out.extend_from_slice(&[1, b]),
    }
}

/// An RLE symbol, no greater than `max`, as the block decoder checks it.
fn get_rle(src: &mut Source<'_>, max: u8) -> Result<Option<u8>, SnapshotError> {
    let (tag, b) = (src.u8(), src.u8());
    match (tag, b) {
        (Some(0), Some(0)) => Ok(None),
        (Some(1), Some(b)) if b <= max => Ok(Some(b)),
        (None, _) | (_, None) => Err(SnapshotError("is cut short")),
        _ => Err(SnapshotError("names an RLE symbol out of range")),
    }
}

impl FrameDecoder {
    /// Whether [`Self::snapshot`] would save the decoder now: between two
    /// blocks of a frame not yet finished, decoded without a dictionary,
    /// with nothing past the window left to read out, and no read failed
    /// since the frame started.
    pub fn can_snapshot(&self) -> bool {
        match &self.state {
            Some(s) => {
                !self.failed
                    && !s.frame_finished
                    && s.using_dict.is_none()
                    && s.frame_header.dictionary_id().is_none()
                    && s.decoder_scratch
                        .buffer
                        .can_drain_to_window_size()
                        .is_none()
            }
            None => false,
        }
    }

    /// Everything the rest of the frame needs, for [`Self::restore`], or
    /// `None` where [`Self::can_snapshot`] says no. The source then stands
    /// at the next block header, which is where a restored decoder reads on
    /// from.
    pub fn snapshot(&self) -> Option<Vec<u8>> {
        if !self.can_snapshot() {
            return None;
        }
        let s = self.state.as_ref()?;
        let sc = &s.decoder_scratch;
        let (a, b) = sc.buffer.held();
        let mut out = Vec::with_capacity(256 + s.header.len() + a.len() + b.len());
        out.extend_from_slice(MAGIC);
        out.push(u8::try_from(s.header.len()).ok()?);
        out.extend_from_slice(&s.header);
        out.extend_from_slice(&(s.block_counter as u64).to_le_bytes());
        out.extend_from_slice(&s.bytes_read_counter.to_le_bytes());
        out.extend_from_slice(&sc.buffer.total_output().to_le_bytes());
        for o in sc.offset_hist {
            out.extend_from_slice(&o.to_le_bytes());
        }
        sc.huf.table.save(&mut out);
        sc.fse.literal_lengths.save(&mut out);
        put_rle(&mut out, sc.fse.ll_rle);
        sc.fse.match_lengths.save(&mut out);
        put_rle(&mut out, sc.fse.ml_rle);
        sc.fse.offsets.save(&mut out);
        put_rle(&mut out, sc.fse.of_rle);
        out.extend_from_slice(&((a.len() + b.len()) as u64).to_le_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        Some(out)
    }

    /// A decoder that goes on from `snapshot`, reading the next block
    /// header from the source it is given next, and that refuses a window
    /// over `max_window_size` as [`Self::set_max_window_size`] does.
    pub fn restore(snapshot: &[u8], max_window_size: u64) -> Result<FrameDecoder, SnapshotError> {
        use crate::blocks::sequence_section::{
            MAX_LITERAL_LENGTH_CODE, MAX_MATCH_LENGTH_CODE, MAX_OFFSET_CODE,
        };
        use crate::decoding::sequence_section_decoder::{LL_MAX_LOG, ML_MAX_LOG, OF_MAX_LOG};
        const SHORT: SnapshotError = SnapshotError("is cut short");
        let bad = SnapshotError;

        let mut src = Source(snapshot);
        if src.bytes(4) != Some(&MAGIC[..]) {
            return Err(bad("is not one"));
        }
        let header_len = usize::from(src.u8().ok_or(SHORT)?);
        let header = src.bytes(header_len).ok_or(SHORT)?;
        let max_window_size = max_window_size.min(crate::common::MAX_WINDOW_SIZE);
        let mut header_source = header;
        let mut state = FrameDecoderState::new(&mut header_source, max_window_size)
            .map_err(|_| bad("holds a frame header that does not load"))?;
        if !header_source.is_empty() || state.header.len() != header_len {
            return Err(bad("holds more than a frame header"));
        }
        if state.frame_header.dictionary_id().is_some() {
            return Err(bad("is of a frame that needs a dictionary"));
        }
        let window = state.decoder_scratch.buffer.window_size as u64;

        let blocks = src.u64().ok_or(SHORT)?;
        let bytes_read = src.u64().ok_or(SHORT)?;
        let total = src.u64().ok_or(SHORT)?;
        // The snapshot is read from a file that may be damaged or planted,
        // and the decoder adds to these counters with plain `+=`: each is
        // held to what the blocks before the point could have made, and the
        // blocks to far fewer than would let any of them overflow (2^40
        // blocks are 128 PiB of output), so a restored decoder fails on bad
        // data instead of panicking or wrapping.
        //
        // What every block adds: a 3-byte header and at most a full block of
        // input (a raw block's bytes, or a compressed block's), and at most
        // a full block of output.
        let max_blocks = (1u64 << 40).min(usize::MAX as u64 / 2);
        let block_in = 3 + u64::from(MAX_BLOCK_SIZE);
        let consistent = blocks <= max_blocks
            && bytes_read >= blocks * 3 + header_len as u64
            && bytes_read <= blocks * block_in + header_len as u64
            && total <= blocks * u64::from(MAX_BLOCK_SIZE);
        if !consistent {
            return Err(bad("holds counters that do not fit together"));
        }
        // Nor more output than the header says the frame holds, when it says.
        let fcs_named = state
            .frame_header
            .descriptor
            .frame_content_size_bytes()
            .is_ok_and(|n| n > 0);
        if fcs_named && total > state.frame_header.frame_content_size() {
            return Err(bad("holds more output than its frame header allows"));
        }
        state.block_counter = blocks as usize;
        state.bytes_read_counter = bytes_read;

        let sc = &mut state.decoder_scratch;
        for o in sc.offset_hist.iter_mut() {
            *o = src.u32().ok_or(SHORT)?;
            // Offsets are never 0: a sequence that makes one fails. Nor
            // past the window, which the format forbids (the starting 1, 4
            // and 8 aside, for a frame with a window smaller than 8).
            if *o == 0 {
                return Err(bad("holds a repeat offset of 0"));
            }
            if u64::from(*o) > window.max(8) {
                return Err(bad("holds a repeat offset past its window"));
            }
        }
        sc.huf
            .table
            .load(&mut src)
            .map_err(|_| bad("holds a Huffman table that does not build"))?;
        let fse = |e: Option<()>| e.ok_or(bad("holds an FSE table that does not build"));
        fse(sc.fse.literal_lengths.load(&mut src, LL_MAX_LOG))?;
        sc.fse.ll_rle = get_rle(&mut src, MAX_LITERAL_LENGTH_CODE)?;
        fse(sc.fse.match_lengths.load(&mut src, ML_MAX_LOG))?;
        sc.fse.ml_rle = get_rle(&mut src, MAX_MATCH_LENGTH_CODE)?;
        fse(sc.fse.offsets.load(&mut src, OF_MAX_LOG))?;
        sc.fse.of_rle = get_rle(&mut src, MAX_OFFSET_CODE)?;

        // A snapshot is only taken with nothing past the window left. (The
        // output counter leaves out raw and RLE blocks, so it says nothing
        // about how much is held; it is carried as it was.)
        let held = src.u64().ok_or(SHORT)?;
        if held > window {
            return Err(bad("holds more than its window"));
        }
        let held = src.bytes(held as usize).ok_or(SHORT)?;
        if !src.0.is_empty() {
            return Err(bad("has bytes after its end"));
        }
        sc.buffer.restore_held(held, total);
        Ok(FrameDecoder {
            state: Some(state),
            dicts: BTreeMap::new(),
            max_window_size,
            failed: false,
        })
    }
}
