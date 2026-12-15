//! BCJ2, 7-Zip's filter for x86 code at its Ultra level, decoded one byte of
//! its MAIN stream at a time with its whole state in the open.
//!
//! BCJ2 takes four streams: MAIN, the code with the targets of CALL (E8),
//! JMP (E9) and conditional jumps (0F 80 to 0F 8F) taken out; CALL and JUMP,
//! those targets as absolute big-endian addresses; and RC, a range-coded bit
//! after every such opcode that says whether its target was taken out. In a
//! 7z block MAIN is LZMA2, CALL and JUMP are LZMA and RC is stored.
//!
//! A restart point is a MAIN restart point (an LZMA2 dictionary reset) plus
//! the state here once every byte of MAIN before it is decoded: where the
//! output stands (`ip`), the byte before (the context of the next decision),
//! the range coder and its 258 probabilities, and how far CALL, JUMP and RC
//! have been read. Each byte's decision is made as soon as the byte is read,
//! from RC, CALL and JUMP, never from MAIN bytes after it, so nothing is held
//! back between bytes.
//!
//! lzma-rust2's decoder (a port of 7-Zip's `Bcj2Dec.c`, which sevenz-rust2
//! decodes BCJ2 blocks with) keeps that state to itself and works on whole
//! buffers. This one does what it does a byte at a time, normalizing the
//! range coder after every decision as that one does at the top of its loop,
//! and a test holds the two to the same output.

use std::io::{self, Read};

use anyhow::{Result, bail};

const NUM_MODEL_BITS: u32 = 11;
const BIT_MODEL_TOTAL: u16 = 1 << NUM_MODEL_BITS;
const NUM_MOVE_BITS: u32 = 5;
const TOP: u32 = 1 << 24;
const PROBS: usize = 2 + 256;

/// The length of [`Bcj2::state`].
pub(super) const STATE_LEN: usize = 4 + 1 + 4 + 4 + 2 * PROBS;

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Bcj2 {
    /// The output offset of the next byte, as BCJ2 counts it: every MAIN
    /// byte and every target written adds to it, and a target is stored
    /// relative to it.
    ip: u32,
    /// The last byte written.
    prev: u8,
    range: u32,
    code: u32,
    /// Whether to convert after an E8, by the byte before it, after an E9,
    /// and after a conditional jump.
    probs: [u16; PROBS],
}

fn byte(r: &mut dyn Read) -> io::Result<u8> {
    let mut b = [0u8];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "the BCJ2 data is damaged")
}

impl Bcj2 {
    /// A decoder at the start of a block, which reads the range coder's
    /// first five bytes from `rc`.
    pub(super) fn new(rc: &mut dyn Read) -> io::Result<Self> {
        if byte(rc)? != 0 {
            return Err(bad());
        }
        let mut code = 0u32;
        for _ in 0..4 {
            code = (code << 8) | u32::from(byte(rc)?);
        }
        if code == u32::MAX {
            return Err(bad());
        }
        Ok(Self {
            ip: 0,
            prev: 0,
            range: u32::MAX,
            code,
            probs: [BIT_MODEL_TOTAL >> 1; PROBS],
        })
    }

    /// Decodes the MAIN byte `b`, appending what it stands for to `out`:
    /// itself, and the target it was taken from when RC says so.
    pub(super) fn byte(
        &mut self,
        b: u8,
        rc: &mut dyn Read,
        call: &mut dyn Read,
        jump: &mut dyn Read,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        out.push(b);
        self.ip = self.ip.wrapping_add(1);
        let prev = std::mem::replace(&mut self.prev, b);
        let at = match b {
            0xE8 => 2 + usize::from(prev),
            0xE9 => 1,
            _ if prev == 0x0F && b & 0xF0 == 0x80 => 0,
            _ => return Ok(()),
        };
        let p = self.probs[at];
        let bound = (self.range >> NUM_MODEL_BITS) * u32::from(p);
        if self.code < bound {
            self.range = bound;
            self.probs[at] = p + ((BIT_MODEL_TOTAL - p) >> NUM_MOVE_BITS);
        } else {
            self.range -= bound;
            self.code -= bound;
            self.probs[at] = p - (p >> NUM_MOVE_BITS);
            let mut target = [0u8; 4];
            if b == 0xE8 {
                call.read_exact(&mut target)?;
            } else {
                jump.read_exact(&mut target)?;
            }
            self.ip = self.ip.wrapping_add(4);
            let val = u32::from_be_bytes(target).wrapping_sub(self.ip);
            out.extend_from_slice(&val.to_le_bytes());
            self.prev = (val >> 24) as u8;
        }
        if self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(byte(rc)?);
        }
        Ok(())
    }

    /// Whether the range coder ended where its encoder flushed it, as
    /// lzma-rust2 requires once the output is complete.
    pub(super) fn ended_cleanly(&self) -> bool {
        self.code == 0
    }

    /// The output offset of the next byte, modulo 2^32.
    pub(super) fn ip(&self) -> u32 {
        self.ip
    }

    /// Everything a decoder resumed here needs from this one, besides where
    /// MAIN, CALL, JUMP and RC stand: [`STATE_LEN`] bytes.
    pub(super) fn state(&self) -> Vec<u8> {
        let mut s = Vec::with_capacity(STATE_LEN);
        s.extend_from_slice(&self.ip.to_le_bytes());
        s.push(self.prev);
        s.extend_from_slice(&self.range.to_le_bytes());
        s.extend_from_slice(&self.code.to_le_bytes());
        for p in &self.probs {
            s.extend_from_slice(&p.to_le_bytes());
        }
        s
    }

    /// The decoder [`state`](Self::state) said `s` of. A state no decoder
    /// can be in is refused.
    pub(super) fn resume(s: &[u8]) -> Result<Self> {
        if s.len() != STATE_LEN {
            bail!("the saved BCJ2 state has the wrong length");
        }
        let u32_at = |i: usize| u32::from_le_bytes(s[i..i + 4].try_into().expect("4 bytes"));
        let mut probs = [0u16; PROBS];
        for (i, p) in probs.iter_mut().enumerate() {
            let at = 13 + 2 * i;
            *p = u16::from_le_bytes([s[at], s[at + 1]]);
            // Updates keep a probability strictly between 0 and the total.
            if *p == 0 || *p >= BIT_MODEL_TOTAL {
                bail!("the saved BCJ2 state is not one a decoder can be in");
            }
        }
        let d = Self {
            ip: u32_at(0),
            prev: s[4],
            range: u32_at(5),
            code: u32_at(9),
            probs,
        };
        // Normalized after every decision, and the code always below the
        // range.
        if d.range < TOP || d.code >= d.range {
            bail!("the saved BCJ2 state is not one a decoder can be in");
        }
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use lzma_rust2::filter::bcj2::{Bcj2Options, Bcj2Reader, Bcj2Writer};

    use super::*;

    /// x86-like code with CALL, JMP and conditional jumps to a few targets,
    /// and runs of bytes that look like opcodes but are not.
    pub(in super::super) fn code(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        let mut out = Vec::with_capacity(len + 6);
        while out.len() < len {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let target = 4096 * (1 + (x >> 8) % 40);
            match (x >> 16) % 10 {
                0 | 1 => {
                    out.push(0xE8);
                    out.extend(target.wrapping_sub(out.len() as u32 + 4).to_le_bytes());
                }
                2 => {
                    out.push(0xE9);
                    out.extend(target.wrapping_sub(out.len() as u32 + 4).to_le_bytes());
                }
                3 => {
                    out.extend([0x0F, 0x80 | ((x >> 4) & 0x0F) as u8]);
                    out.extend(target.wrapping_sub(out.len() as u32 + 4).to_le_bytes());
                }
                4 => out.extend([0xE8, (x >> 3) as u8, 0x0F, 0xE9, 0x0F, 0x0F, 0x85]),
                _ => out.extend([0x48, 0x89, (x >> 20) as u8 & 0x0F]),
            }
        }
        out.truncate(len);
        out
    }

    /// The four streams lzma-rust2's encoder makes of `data`.
    fn encode(data: &[u8]) -> [Vec<u8>; 4] {
        let mut w = Bcj2Writer::new(
            [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            &Bcj2Options::default(),
        )
        .unwrap();
        std::io::Write::write_all(&mut w, data).unwrap();
        w.finish().unwrap()
    }

    fn reference(streams: &[Vec<u8>; 4], size: usize) -> Vec<u8> {
        let inputs = streams.iter().map(|s| Cursor::new(s.clone())).collect();
        let mut out = Vec::new();
        Bcj2Reader::new(inputs, size as u64)
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    struct Streams {
        rc: Cursor<Vec<u8>>,
        call: Cursor<Vec<u8>>,
        jump: Cursor<Vec<u8>>,
    }

    fn streams(s: &[Vec<u8>; 4]) -> Streams {
        Streams {
            call: Cursor::new(s[1].clone()),
            jump: Cursor::new(s[2].clone()),
            rc: Cursor::new(s[3].clone()),
        }
    }

    /// The same output as lzma-rust2's reader, and at every MAIN byte a
    /// decoder resumed from the saved state and the streams' positions
    /// gives the rest of it.
    #[test]
    fn decodes_and_resumes_as_lzma_rust2_does() {
        for (len, seed) in [(0, 1), (1, 2), (7, 3), (3_000, 4), (40_000, 5)] {
            let data = code(len, seed);
            let enc = encode(&data);
            let want = reference(&enc, data.len());
            assert_eq!(want, data);

            let mut s = streams(&enc);
            let mut d = Bcj2::new(&mut s.rc).unwrap();
            let mut out = Vec::new();
            let mut saved = Vec::new();
            for (i, &b) in enc[0].iter().enumerate() {
                if i % 97 == 0 || i < 64 {
                    saved.push((
                        i,
                        out.len(),
                        d.state(),
                        s.rc.position(),
                        s.call.position(),
                        s.jump.position(),
                    ));
                }
                d.byte(b, &mut s.rc, &mut s.call, &mut s.jump, &mut out)
                    .unwrap();
            }
            assert_eq!(out, want, "{len}");
            assert!(d.ended_cleanly());

            for (i, made, state, rc, call, jump) in saved {
                let mut r = Bcj2::resume(&state).unwrap();
                assert_eq!(r.state(), state);
                assert_eq!(r.ip(), made as u32);
                let mut s = streams(&enc);
                s.rc.set_position(rc);
                s.call.set_position(call);
                s.jump.set_position(jump);
                let mut rest = Vec::new();
                for &b in &enc[0][i..] {
                    r.byte(b, &mut s.rc, &mut s.call, &mut s.jump, &mut rest)
                        .unwrap();
                }
                assert!(rest == want[made..], "{len} from MAIN byte {i}");
                assert!(r.ended_cleanly());
            }
        }
    }

    #[test]
    fn states_no_decoder_is_in_are_refused() {
        let enc = encode(&code(1000, 9));
        let mut s = streams(&enc);
        let good = Bcj2::new(&mut s.rc).unwrap().state();
        assert!(Bcj2::resume(&good).is_ok());
        assert!(Bcj2::resume(&good[1..]).is_err());
        let mut bad = good.clone();
        bad[5..9].copy_from_slice(&1u32.to_le_bytes());
        assert!(Bcj2::resume(&bad).is_err());
        let mut bad = good.clone();
        bad[13..15].copy_from_slice(&0u16.to_le_bytes());
        assert!(Bcj2::resume(&bad).is_err());
        // An RC stream that does not start as an encoder starts it.
        assert!(Bcj2::new(&mut Cursor::new(vec![1, 0, 0, 0, 0])).is_err());
    }
}
