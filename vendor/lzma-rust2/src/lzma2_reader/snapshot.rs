//! Saving an LZMA2 decoder between two chunks and restoring it later.
//!
//! Every LZMA chunk of an LZMA2 stream starts its range coder afresh, so
//! between two chunks the decoder's whole state is the dictionary, the LZMA
//! state (probabilities, state machine, repeat distances) and whether the
//! next chunk must reset the dictionary or set new properties, plus the one
//! byte of the chunk buffer a damaged chunk can still read (see
//! `RangeDecoder::tail_byte`). A reader
//! restored from a snapshot decodes the rest of the stream exactly as the
//! reader the snapshot was taken from would have.
//!
//! The format is this crate's own and may change between versions; it
//! starts with a magic and a version and is refused when either differs.
//! A snapshot from an untrusted place is checked as it is read: anything
//! out of range is an error, never a panic.

use alloc::vec::Vec;

use super::{Lzma2Reader, decode_lzma2_props};
use crate::{
    BIT_MODEL_TOTAL, LengthCoder, LzmaCoder, Read, error_invalid_input,
    state::{STATES, State},
};

const MAGIC: &[u8; 4] = b"L2SN";
const VERSION: u8 = 1;

/// Little-endian writer for the snapshot.
pub(crate) struct Out<'a>(pub(crate) &'a mut Vec<u8>);

impl Out<'_> {
    pub(crate) fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn probs(&mut self, v: &[u16]) {
        for p in v {
            self.0.extend_from_slice(&p.to_le_bytes());
        }
    }

    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.0.extend_from_slice(v);
    }
}

/// Little-endian reader for the snapshot; `None` once anything is missing.
pub(crate) struct In<'a>(pub(crate) &'a [u8]);

impl<'a> In<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// Probabilities, each below `BIT_MODEL_TOTAL`: the range decoder
    /// subtracts a bound computed from one from its range, which a larger
    /// value would take below zero.
    pub(crate) fn probs(&mut self, v: &mut [u16]) -> Option<()> {
        let raw = self.take(v.len() * 2)?;
        for (p, b) in v.iter_mut().zip(raw.chunks_exact(2)) {
            let x = u16::from_le_bytes([b[0], b[1]]);
            if u32::from(x) >= BIT_MODEL_TOTAL {
                return None;
            }
            *p = x;
        }
        Some(())
    }
}

impl LzmaCoder {
    pub(crate) fn save(&self, out: &mut Out<'_>) {
        for r in self.reps {
            out.u32(r as u32);
        }
        out.u8(self.state.get());
        out.probs(self.is_match.as_flattened());
        out.probs(&self.is_rep);
        out.probs(&self.is_rep0);
        out.probs(&self.is_rep1);
        out.probs(&self.is_rep2);
        out.probs(self.is_rep0_long.as_flattened());
        out.probs(self.dist_slots.as_flattened());
        out.probs(&self.dist_special);
        out.probs(&self.dist_align);
    }

    pub(crate) fn load(&mut self, src: &mut In<'_>) -> Option<()> {
        for r in self.reps.iter_mut() {
            *r = src.u32()? as i32;
        }
        let state = src.u8()?;
        if usize::from(state) >= STATES {
            return None;
        }
        self.state = State::from_u8(state);
        src.probs(self.is_match.as_flattened_mut())?;
        src.probs(&mut self.is_rep)?;
        src.probs(&mut self.is_rep0)?;
        src.probs(&mut self.is_rep1)?;
        src.probs(&mut self.is_rep2)?;
        src.probs(self.is_rep0_long.as_flattened_mut())?;
        src.probs(self.dist_slots.as_flattened_mut())?;
        src.probs(&mut self.dist_special)?;
        src.probs(&mut self.dist_align)
    }
}

impl LengthCoder {
    pub(crate) fn save(&self, out: &mut Out<'_>) {
        out.probs(&self.choice);
        out.probs(self.low.as_flattened());
        out.probs(self.mid.as_flattened());
        out.probs(&self.high);
    }

    pub(crate) fn load(&mut self, src: &mut In<'_>) -> Option<()> {
        src.probs(&mut self.choice)?;
        src.probs(self.low.as_flattened_mut())?;
        src.probs(self.mid.as_flattened_mut())?;
        src.probs(&mut self.high)
    }
}

impl<R> Lzma2Reader<R> {
    /// Output left in the chunk being decoded; 0 between two chunks, where
    /// the next read starts by reading a chunk header.
    pub fn chunk_remaining(&self) -> usize {
        self.uncompressed_size
    }
}

impl<R: Read> Lzma2Reader<R> {
    /// Whether the reader stands between two chunks with every decoded byte
    /// handed out, the only place [`Self::snapshot`] can be taken. Reading
    /// at most [`Self::chunk_remaining`] bytes at a time stops at each such
    /// place. Never after a read failed: a chunk header read half way leaves
    /// the reader at no boundary at all.
    pub fn at_chunk_boundary(&self) -> bool {
        self.uncompressed_size == 0 && !self.end_reached && !self.failed && self.lz.drained()
    }

    /// The decoder's state at a chunk boundary, from which [`Self::restore`]
    /// goes on with the chunk header the inner reader would read next.
    /// `None` anywhere else. Its size is the bytes the dictionary holds
    /// (at most the dictionary size) plus about 5 to 28 KiB, depending on
    /// `lc + lp`.
    pub fn snapshot(&self) -> Option<Vec<u8>> {
        if !self.at_chunk_boundary() {
            return None;
        }
        let mut buf = Vec::new();
        let mut out = Out(&mut buf);
        out.bytes(MAGIC);
        out.u8(VERSION);
        out.u8(u8::from(self.need_dict_reset));
        out.u8(u8::from(self.need_props));
        out.u8(self.rc.tail_byte());
        match &self.lzma {
            None => out.u8(0xFF),
            Some(lzma) => {
                out.u8(lzma.props_byte());
                lzma.save(&mut out);
            }
        }
        self.lz.save(&mut out);
        Some(buf)
    }

    /// A reader that goes on from `snapshot`, reading the next chunk header
    /// from `inner`. `dict_size` must be the one the snapshot was taken
    /// with.
    pub fn restore(inner: R, dict_size: u32, snapshot: &[u8]) -> crate::Result<Self> {
        Self::restore_inner(inner, dict_size, snapshot)
            .ok_or_else(|| error_invalid_input("damaged or foreign LZMA2 snapshot"))
    }

    fn restore_inner(inner: R, dict_size: u32, snapshot: &[u8]) -> Option<Self> {
        let mut src = In(snapshot);
        if src.take(4)? != MAGIC || src.u8()? != VERSION {
            return None;
        }
        let mut reader = Self::new(inner, dict_size, None);
        reader.need_dict_reset = match src.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        reader.need_props = match src.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        reader.rc.set_tail_byte(src.u8()?);
        let props = src.u8()?;
        if props != 0xFF {
            let mut lzma = decode_lzma2_props(props).ok()?;
            lzma.load(&mut src)?;
            reader.lzma = Some(lzma);
        } else if !reader.need_props {
            // Only a reader that has seen no properties yet has no LZMA
            // state, and it must be waiting for them.
            return None;
        }
        reader.lz.load(&mut src)?;
        if !src.0.is_empty() {
            return None;
        }
        Some(reader)
    }
}
