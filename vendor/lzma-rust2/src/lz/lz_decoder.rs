use alloc::vec::Vec;

use crate::{Read, error_invalid_data, error_other, error_out_of_memory};

/// Everything a speculative decode pass may change about the dictionary, kept
/// so that the pass can be undone.
///
/// `start` is not in here: only draining output moves it, and no decode pass
/// drains.
#[must_use]
pub(crate) struct LzSpeculation {
    pos: usize,
    full: usize,
    limit: usize,
    pending_len: usize,
    pending_dist: usize,
    /// The stretch of dictionary the pass may write over, saved because it is
    /// still live history. Empty until the dictionary has wrapped: nothing
    /// reads the bytes from `pos` on until then.
    saved: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct LzDecoder {
    buf: Vec<u8>,
    buf_size: usize,
    start: usize,
    pos: usize,
    full: usize,
    limit: usize,
    pending_len: usize,
    pending_dist: usize,
    allocated: bool,
    /// While a speculative pass runs, the position it may not write past.
    spec_end: Option<usize>,
}

impl LzDecoder {
    pub(crate) fn new(dict_size: usize, preset_dict: Option<&[u8]>) -> Self {
        let mut pos = 0;
        let mut full = 0;
        let mut start = 0;
        let mut buf = Vec::new();
        if let Some(preset) = preset_dict {
            pos = preset.len().min(dict_size);
            full = pos;
            start = pos;
            let ps = preset.len() - pos;
            buf = preset[ps..].to_vec();
        }
        Self {
            buf,
            buf_size: dict_size,
            pos,
            full,
            start,
            allocated: false,
            ..Default::default()
        }
    }

    /// Grows the preset buffer to the dictionary size on first use.
    /// Returns an out of memory error if reservation fails.
    ///
    /// The window is not allocated up front: it grows with the decoded data (see
    /// [`Self::grow_to`]), so memory follows the output rather than the dictionary size
    /// declared in the stream header. Bytes never written read as zero either way.
    pub(crate) fn ensure_capacity(&mut self) -> crate::Result<()> {
        if self.allocated {
            return Ok(());
        }
        if self.buf_size > isize::MAX as usize {
            return Err(error_out_of_memory("dictionary allocation too large"));
        }
        self.allocated = true;
        Ok(())
    }

    /// Makes `buf[..len]` addressable, growing the window geometrically (zero-filled),
    /// never past `buf_size`.
    #[inline]
    fn grow_to(&mut self, len: usize) -> crate::Result<()> {
        if len <= self.buf.len() {
            return Ok(());
        }
        self.grow_slow(len)
    }

    #[cold]
    fn grow_slow(&mut self, len: usize) -> crate::Result<()> {
        const MIN_GROWTH: usize = 64 * 1024;
        let target = len
            .max(self.buf.len().saturating_mul(2))
            .max(MIN_GROWTH)
            .min(self.buf_size);
        debug_assert!(target >= len);
        self.buf
            .try_reserve_exact(target - self.buf.len())
            .map_err(|_| error_out_of_memory("dictionary allocation too large"))?;
        self.buf.resize(target, 0);
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        self.start = 0;
        self.pos = 0;
        self.full = 0;
        self.limit = 0;
        // `get_byte` at position 0 reads the last byte of the window. Bytes past
        // `buf.len()` were never written and already read as zero.
        if let Some(last) = self.buf.get_mut(self.buf_size - 1) {
            *last = 0;
        }
    }

    pub(crate) fn set_limit(&mut self, out_max: usize) -> crate::Result<()> {
        self.limit = (out_max + self.pos).min(self.buf_size);
        self.grow_to(self.limit)
    }

    pub(crate) fn has_space(&self) -> bool {
        self.pos < self.limit
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending_len > 0
    }

    pub(crate) fn get_pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn get_byte(&self, dist: usize) -> u8 {
        let offset = if dist >= self.pos {
            self.buf_size
                .saturating_add(self.pos)
                .saturating_sub(dist)
                .saturating_sub(1)
        } else {
            self.pos.saturating_sub(dist).saturating_sub(1)
        };

        self.buf.get(offset).copied().unwrap_or(0)
    }

    pub(crate) fn put_byte(&mut self, b: u8) {
        self.buf[self.pos] = b;
        self.pos += 1;
        if self.full < self.pos {
            self.full = self.pos;
        }
    }

    pub(crate) fn repeat(&mut self, dist: usize, len: usize) -> crate::Result<()> {
        if dist >= self.full {
            return Err(error_other("dist overflow"));
        }
        let mut left = usize::min(self.limit - self.pos, len);
        self.pending_len = len - left;
        self.pending_dist = dist;

        let back = if self.pos < dist + 1 {
            // The distance wraps around to the end of the cyclic dictionary
            // buffer. We cannot get here if the dictionary isn't full.
            debug_assert_eq!(self.full, self.buf_size);
            let mut back = self.buf_size + self.pos - dist - 1;

            let copy_size = usize::min(self.buf_size - back, left);
            self.buf.copy_within(back..back + copy_size, self.pos);
            self.pos += copy_size;
            back = 0;
            left -= copy_size;

            if left == 0 {
                return Ok(());
            }

            back
        } else {
            self.pos - dist - 1
        };

        debug_assert!(back < self.pos);
        debug_assert!(left > 0);

        if dist >= left {
            // No overlap possible. We can copy directly.
            let (src_part, dst_part) = self.buf.split_at_mut(self.pos);
            dst_part[..left].copy_from_slice(&src_part[back..back + left]);
            self.pos += left;
        } else {
            loop {
                let copy_size = left.min(self.pos - back);
                self.buf.copy_within(back..back + copy_size, self.pos);
                self.pos += copy_size;
                left -= copy_size;
                if left == 0 {
                    break;
                }
            }
        }

        if self.full < self.pos {
            self.full = self.pos;
        }
        Ok(())
    }

    pub(crate) fn repeat_pending(&mut self) -> crate::Result<()> {
        if self.pending_len > 0 {
            self.repeat(self.pending_dist, self.pending_len)?;
        }
        Ok(())
    }

    pub(crate) fn copy_uncompressed<R: Read>(
        &mut self,
        mut in_data: R,
        len: usize,
    ) -> crate::Result<()> {
        let copy_size = (self.buf_size - self.pos).min(len);
        self.grow_to(self.pos + copy_size)?;
        let buf = &mut self.buf[self.pos..(self.pos + copy_size)];
        in_data.read_exact(buf)?;
        self.pos += copy_size;
        if self.full < self.pos {
            self.full = self.pos;
        }
        Ok(())
    }

    pub(crate) fn copy_uncompressed_from_slice(&mut self, data: &[u8]) -> crate::Result<()> {
        let copy_size = (self.buf_size - self.pos).min(data.len());
        self.grow_to(self.pos + copy_size)?;
        self.buf[self.pos..self.pos + copy_size].copy_from_slice(&data[..copy_size]);
        self.pos += copy_size;
        if self.full < self.pos {
            self.full = self.pos;
        }
        Ok(())
    }

    pub(crate) fn available_space(&self) -> usize {
        self.spec_end.unwrap_or(self.buf_size) - self.pos
    }

    /// Starts a speculative decode pass that may write at most `max_output`
    /// bytes.
    ///
    /// Undoing one means putting the dictionary bytes back, not only the
    /// positions. Once the dictionary has wrapped, the bytes from `pos` on are
    /// the oldest history still in the window, and a match at a large enough
    /// distance reads them back.
    ///
    /// Returns an out of memory error if reservation fails.
    pub(crate) fn begin_speculation(&mut self, max_output: usize) -> crate::Result<LzSpeculation> {
        debug_assert!(
            self.spec_end.is_none(),
            "a speculative pass is already open"
        );
        // What the saving below rests on: the bytes from `pos` on are either
        // history a match can still reach or ground no read has ever covered.
        debug_assert!(
            self.full == self.pos || self.full == self.buf_size,
            "the dictionary is neither still filling nor full"
        );
        let end = self.pos.saturating_add(max_output).min(self.buf_size);

        let mut saved = Vec::new();
        if self.full == self.buf_size {
            saved
                .try_reserve_exact(end - self.pos)
                .map_err(|_| error_out_of_memory("speculation backup too large"))?;
            saved.extend_from_slice(&self.buf[self.pos..end]);
        }

        self.spec_end = Some(end);

        Ok(LzSpeculation {
            pos: self.pos,
            full: self.full,
            limit: self.limit,
            pending_len: self.pending_len,
            pending_dist: self.pending_dist,
            saved,
        })
    }

    /// Takes the saved state so that a pass cannot end without saying whether
    /// what it did is kept.
    pub(crate) fn commit_speculation(&mut self, _spec: LzSpeculation) {
        self.spec_end = None;
    }

    pub(crate) fn rollback_speculation(&mut self, spec: LzSpeculation) {
        self.pos = spec.pos;
        self.full = spec.full;
        self.limit = spec.limit;
        self.pending_len = spec.pending_len;
        self.pending_dist = spec.pending_dist;
        self.buf[spec.pos..spec.pos + spec.saved.len()].copy_from_slice(&spec.saved);
        self.spec_end = None;
    }

    pub(crate) fn has_output(&self) -> bool {
        self.pos > self.start
    }

    pub(crate) fn flush_partial(&mut self, out: &mut [u8]) -> usize {
        let available = self.pos.saturating_sub(self.start);
        let copy_size = available.min(out.len());
        if copy_size > 0 {
            out[..copy_size].copy_from_slice(&self.buf[self.start..self.start + copy_size]);
            self.start += copy_size;
        }
        if self.start == self.pos && self.pos == self.buf_size {
            self.pos = 0;
            self.start = 0;
        }
        copy_size
    }

    pub(crate) fn flush(&mut self, out: &mut [u8], out_off: usize) -> crate::Result<usize> {
        let copy_size = self.pos.saturating_sub(self.start);

        if self.pos == self.buf_size {
            self.pos = 0;
        }

        let src = self
            .buf
            .get(self.start..(self.start + copy_size))
            .ok_or(error_invalid_data("invalid source range"))?;

        let dst = out
            .get_mut(out_off..(out_off + copy_size))
            .ok_or(error_invalid_data("invalid destination range"))?;

        dst.copy_from_slice(src);

        self.start = self.pos;

        Ok(copy_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_capacity_rejects_impossible_size() {
        let mut lz = LzDecoder::new(usize::MAX, None);
        assert!(lz.ensure_capacity().is_err());
    }
}

impl LzDecoder {
    /// Every decoded byte has been handed out and no match is left over.
    pub(crate) fn drained(&self) -> bool {
        self.start == self.pos && self.pending_len == 0
    }

    /// The ring as it stands, `buf[..full]` with `pos`: the position is kept
    /// rather than the bytes laid out afresh, since the literal and position
    /// contexts read its low bits. A ring standing at its very end, which
    /// only a preset dictionary of the full size leaves before the first
    /// read, is saved at 0: the next `flush` would wrap it there, `buf_size`
    /// is a multiple of 16 so the low bits agree, and `get_byte` reads the
    /// same bytes from either.
    pub(crate) fn save(&self, out: &mut crate::lzma2_reader::snapshot::Out<'_>) {
        out.u64(self.buf_size as u64);
        let pos = if self.pos == self.buf_size { 0 } else { self.pos };
        out.u64(pos as u64);
        out.u64(self.full as u64);
        out.bytes(&self.buf[..self.full]);
    }

    /// Loads what [`Self::save`] wrote into a decoder of the same dictionary
    /// size.
    pub(crate) fn load(&mut self, src: &mut crate::lzma2_reader::snapshot::In<'_>) -> Option<()> {
        let size = usize::try_from(src.u64()?).ok()?;
        let pos = usize::try_from(src.u64()?).ok()?;
        let full = usize::try_from(src.u64()?).ok()?;
        // A ring is never saved at its end (see `save`). Until it has
        // wrapped once, `pos` is where it is full to.
        if size != self.buf_size || full > size || pos >= size || (full < size && pos != full) {
            return None;
        }
        let bytes = src.take(full)?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(full).ok()?;
        buf.extend_from_slice(bytes);
        self.buf = buf;
        self.pos = pos;
        self.start = pos;
        self.full = full;
        self.limit = pos;
        self.pending_len = 0;
        self.pending_dist = 0;
        self.allocated = true;
        self.spec_end = None;
        Some(())
    }
}
