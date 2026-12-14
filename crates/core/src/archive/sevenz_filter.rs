//! The filters 7-Zip puts in front of LZMA2: BCJ for x86, ARM, ARM Thumb,
//! ARM64, PowerPC, SPARC and IA-64 code, and Delta for tables of numbers,
//! decoded with their whole state in the open.
//!
//! A restart point inside a filtered block is an LZMA2 chunk that resets
//! the dictionary, as for LZMA2 alone, plus what the filter carries across
//! it, which is a few bytes: the input a BCJ filter has not converted yet
//! because an instruction may run on past the point (up to 15 bytes, for
//! IA-64), the x86 filter's mask of recent opcodes, and Delta's last
//! `distance` bytes of output. The position a BCJ filter adds or subtracts
//! follows from the point's offset in the block, so it is not saved.
//!
//! lzma-rust2 has these filters but keeps their state to itself, so the
//! conversions are ported from its 0.26 sources (Apache-2.0), which
//! sevenz-rust2 decodes every other filtered block with. They are unchanged
//! but for the position, a `u32` here: lzma-rust2's `usize` is cast to
//! `i32` before it is used, so only its low 32 bits ever count. A test holds
//! them to lzma-rust2's readers on the same data, fed in pieces of any size.

use anyhow::{Result, bail};

/// Delta's longest distance.
const MAX_DISTANCE: usize = 256;

/// A filter this decoder restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    X86,
    Arm,
    ArmThumb,
    Arm64,
    Ppc,
    Sparc,
    Ia64,
    /// Delta, with its distance in bytes: 1 to 256.
    Delta(usize),
}

impl Kind {
    /// The filter a 7z coder is, with the properties 7-Zip writes for it.
    /// A BCJ filter given a start offset (which sevenz-rust2 would ignore)
    /// and RISC-V are not restarted here.
    pub(super) fn of(id: &[u8], props: &[u8]) -> Option<Self> {
        use sevenz_rust2::EncoderMethod as M;
        if id == M::ID_DELTA {
            return match props {
                [d] => Some(Self::Delta(usize::from(*d) + 1)),
                _ => None,
            };
        }
        let kind = [
            (M::ID_BCJ_X86, Self::X86),
            (M::ID_BCJ_ARM, Self::Arm),
            (M::ID_BCJ_ARM_THUMB, Self::ArmThumb),
            (M::ID_BCJ_ARM64, Self::Arm64),
            (M::ID_BCJ_PPC, Self::Ppc),
            (M::ID_BCJ_SPARC, Self::Sparc),
            (M::ID_BCJ_IA64, Self::Ia64),
        ]
        .into_iter()
        .find(|(m, _)| *m == id)?
        .1;
        props.is_empty().then_some(kind)
    }

    /// The most input the filter holds back: an instruction that starts in
    /// it may end past what it has been given. The x86 filter looks 4 bytes
    /// past an opcode, the others at whole 4-byte words (ARM Thumb at 2-byte
    /// steps, still reading 4), IA-64 at 16-byte bundles.
    fn max_held(self) -> usize {
        match self {
            Self::X86 => 4,
            Self::Arm | Self::ArmThumb | Self::Arm64 | Self::Ppc | Self::Sparc => 3,
            Self::Ia64 => 15,
            Self::Delta(_) => 0,
        }
    }

    /// What lzma-rust2 starts each BCJ filter's position at, for a block
    /// whose first byte is at 0: the program counter as the instruction
    /// set counts it.
    fn origin(self) -> u32 {
        match self {
            Self::X86 => 5,
            Self::Arm => 8,
            Self::ArmThumb => 4,
            _ => 0,
        }
    }
}

/// A filter's decoder, given its input in pieces of any size.
#[derive(Clone)]
pub(super) struct Decoder {
    kind: Kind,
    /// The input given and not yet handed out: converted up to `ready`, held
    /// back from there on.
    buf: Vec<u8>,
    ready: usize,
    /// How much of `buf[..ready]` is handed out.
    taken: usize,
    /// Output still to be dropped: a decoder resumed at a point converts
    /// again the input held back there, whose output was handed out before.
    skip: usize,
    /// Offset in the block of `buf[ready]`, the first byte not converted.
    at: u64,
    /// BCJ: the position as lzma-rust2 keeps it, `origin + at`.
    pos: u32,
    /// x86: which of the last few bytes were opcodes.
    prev_mask: u32,
    /// Delta: the last 256 bytes of output, newest at `history[hpos]`.
    history: [u8; MAX_DISTANCE],
    hpos: u8,
    ended: bool,
}

impl Decoder {
    pub(super) fn new(kind: Kind) -> Self {
        Self {
            kind,
            buf: Vec::new(),
            ready: 0,
            taken: 0,
            skip: 0,
            at: 0,
            pos: kind.origin(),
            prev_mask: 0,
            history: [0; MAX_DISTANCE],
            hpos: 0,
            ended: false,
        }
    }

    /// Takes the next `input`, converting all of it that can be.
    pub(super) fn feed(&mut self, input: &[u8]) {
        self.buf.drain(..self.taken);
        self.ready -= self.taken;
        self.taken = 0;
        self.buf.extend_from_slice(input);
        let held = &mut self.buf[self.ready..];
        let n = match self.kind {
            Kind::X86 => x86(&mut self.pos, &mut self.prev_mask, held),
            Kind::Arm => arm(&mut self.pos, held),
            Kind::ArmThumb => arm_thumb(&mut self.pos, held),
            Kind::Arm64 => arm64(&mut self.pos, held),
            Kind::Ppc => ppc(&mut self.pos, held),
            Kind::Sparc => sparc(&mut self.pos, held),
            Kind::Ia64 => ia64(&mut self.pos, held),
            Kind::Delta(distance) => {
                for b in held.iter_mut() {
                    let pos = usize::from(self.hpos);
                    *b = b.wrapping_add(self.history[(distance + pos) & (MAX_DISTANCE - 1)]);
                    self.history[pos] = *b;
                    self.hpos = self.hpos.wrapping_sub(1);
                }
                held.len()
            }
        };
        self.ready += n;
        self.at += n as u64;
    }

    /// The input is over: what is held back is output as it is, as
    /// lzma-rust2 does with the last bytes, which hold no whole instruction.
    pub(super) fn finish(&mut self) {
        self.at += (self.buf.len() - self.ready) as u64;
        self.ready = self.buf.len();
        self.ended = true;
    }

    /// Hands out converted bytes, as many as fit in `out` and are ready.
    pub(super) fn take(&mut self, out: &mut [u8]) -> usize {
        let dropped = self.skip.min(self.ready - self.taken);
        self.taken += dropped;
        self.skip -= dropped;
        let n = out.len().min(self.ready - self.taken);
        out[..n].copy_from_slice(&self.buf[self.taken..self.taken + n]);
        self.taken += n;
        n
    }

    /// What a restart at the input given so far has to carry: see the
    /// module's notes. BCJ: the opcode mask, then the input held back.
    /// Delta: its last `distance` bytes of output, oldest first.
    pub(super) fn state(&self) -> Vec<u8> {
        match self.kind {
            Kind::Delta(distance) => (1..=distance)
                .rev()
                .map(|k| self.history[(usize::from(self.hpos) + k) & (MAX_DISTANCE - 1)])
                .collect(),
            _ => {
                // Never more than 60: the mask is at most 15 and is shifted
                // by up to 2 when a call ends.
                let mut state = vec![self.prev_mask as u8];
                state.extend_from_slice(&self.buf[self.ready..]);
                state
            }
        }
    }

    /// A decoder that goes on from offset `at` of the block, the input
    /// before it given, where [`state`](Self::state) said `state`. The
    /// output it hands out starts at `at` too. A state that does not fit
    /// the filter is refused.
    pub(super) fn resume(kind: Kind, at: u64, state: &[u8]) -> Result<Self> {
        let mut d = Self::new(kind);
        match kind {
            Kind::Delta(distance) => {
                if state.len() != distance {
                    bail!("the saved state does not fit the delta filter");
                }
                // The byte `k` back from `at` was written where `hpos` stood
                // then, `k` steps before the current one.
                d.hpos = 0u8.wrapping_sub(at as u8);
                for (k, b) in (1..=distance).rev().zip(state) {
                    d.history[(usize::from(d.hpos) + k) & (MAX_DISTANCE - 1)] = *b;
                }
                d.at = at;
            }
            _ => {
                let Some((&mask, held)) = state.split_first() else {
                    bail!("the saved state of the filter is empty");
                };
                if held.len() > kind.max_held()
                    || held.len() as u64 > at
                    || (mask != 0 && kind != Kind::X86)
                {
                    bail!("the saved state does not fit the filter");
                }
                d.prev_mask = u32::from(mask);
                d.buf = held.to_vec();
                d.skip = held.len();
                d.at = at - held.len() as u64;
                d.pos = kind.origin().wrapping_add(d.at as u32);
            }
        }
        Ok(d)
    }

    /// Whether `other` goes on exactly as this one does from the input both
    /// have been given: the same filter at the same place, the same input
    /// held back, the same mask and position, and the same output for Delta
    /// to reach back into.
    pub(super) fn continues(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.at == other.at
            && self.buf[self.ready..] == other.buf[other.ready..]
            && self.pos == other.pos
            && self.prev_mask == other.prev_mask
            && self.hpos == other.hpos
            && self.state() == other.state()
    }

    pub(super) fn kind(&self) -> Kind {
        self.kind
    }

    /// Whether the input is over.
    pub(super) fn ended(&self) -> bool {
        self.ended
    }

    /// Whether the input is over and everything is handed out.
    #[cfg(test)]
    pub(super) fn done(&self) -> bool {
        self.ended && self.taken == self.ready
    }
}

const MASK_TO_ALLOWED_STATUS: [bool; 8] = [true, true, true, false, true, false, false, false];
const MASK_TO_BIT_NUMBER: [u8; 8] = [0, 1, 2, 2, 3, 3, 3, 3];

fn test_86_ms_byte(b: u8) -> bool {
    b == 0x00 || b == 0xFF
}

fn x86(pos: &mut u32, mask: &mut u32, buf: &mut [u8]) -> usize {
    let len = buf.len();
    if len < 5 {
        return 0;
    }
    let end = len - 5;
    let mut prev_pos: isize = -1;
    let mut prev_mask = *mask;
    let mut i = 0;
    while i <= end {
        let b = buf[i];
        if b != 0xE9 && b != 0xE8 {
            i += 1;
            continue;
        }
        prev_pos = i as isize - prev_pos;
        if (prev_pos & !3) != 0 {
            prev_mask = 0;
        } else {
            prev_mask = (prev_mask << (prev_pos - 1)) & 7;
            if prev_mask != 0
                && (!MASK_TO_ALLOWED_STATUS[prev_mask as usize]
                    || test_86_ms_byte(
                        buf[i + 4 - MASK_TO_BIT_NUMBER[prev_mask as usize] as usize],
                    ))
            {
                prev_pos = i as isize;
                prev_mask = (prev_mask << 1) | 1;
                i += 1;
                continue;
            }
        }

        prev_pos = i as isize;
        if test_86_ms_byte(buf[i + 4]) {
            let mut src = buf[i + 1] as i32
                | ((buf[i + 2] as i32) << 8)
                | ((buf[i + 3] as i32) << 16)
                | ((buf[i + 4] as i32) << 24);
            let mut dest: i32;
            loop {
                dest = src.wrapping_sub(pos.wrapping_add(i as u32) as i32);
                if prev_mask == 0 {
                    break;
                }
                let index = MASK_TO_BIT_NUMBER[prev_mask as usize] * 8;
                if !test_86_ms_byte(((dest >> (24 - index)) & 0xFF) as u8) {
                    break;
                }
                src = dest ^ ((1 << (32 - index)) - 1);
            }
            buf[i + 1] = dest as u8;
            buf[i + 2] = (dest >> 8) as u8;
            buf[i + 3] = (dest >> 16) as u8;
            buf[i + 4] = (!(((dest >> 24) & 1) - 1)) as u8;
            i += 4;
        } else {
            prev_mask = (prev_mask << 1) | 1;
        }
        i += 1;
    }

    prev_pos = i as isize - prev_pos;
    prev_mask = if (prev_pos & !3) != 0 {
        0
    } else {
        prev_mask << (prev_pos - 1)
    };
    *mask = prev_mask;
    *pos = pos.wrapping_add(i as u32);
    i
}

fn arm(pos: &mut u32, buf: &mut [u8]) -> usize {
    if buf.len() < 4 {
        return 0;
    }
    let end = buf.len() - 4;
    let mut i = 0;
    while i <= end {
        if buf[i + 3] == 0xEB {
            let src =
                (((buf[i + 2] as i32) << 16) | ((buf[i + 1] as i32) << 8) | buf[i] as i32) << 2;
            let dest = src.wrapping_sub(pos.wrapping_add(i as u32) as i32) >> 2;
            buf[i + 2] = ((dest >> 16) & 0xFF) as u8;
            buf[i + 1] = ((dest >> 8) & 0xFF) as u8;
            buf[i] = (dest & 0xFF) as u8;
        }
        i += 4;
    }
    *pos = pos.wrapping_add(i as u32);
    i
}

fn arm_thumb(pos: &mut u32, buf: &mut [u8]) -> usize {
    if buf.len() < 4 {
        return 0;
    }
    let end = buf.len() - 4;
    let mut i = 0;
    while i <= end {
        let b1 = buf[i + 1] as i32;
        let b3 = buf[i + 3] as i32;
        if (b3 & 0xF8) == 0xF8 && (b1 & 0xF8) == 0xF0 {
            let b2 = buf[i + 2] as i32;
            let b0 = buf[i] as i32;
            let src =
                (((b1 & 0x07) << 19) | ((b0 & 0xFF) << 11) | ((b3 & 0x07) << 8) | (b2 & 0xFF)) << 1;
            let dest = src.wrapping_sub(pos.wrapping_add(i as u32) as i32) >> 1;
            buf[i + 1] = (0xF0 | ((dest >> 19) & 0x07)) as u8;
            buf[i] = (dest >> 11) as u8;
            buf[i + 3] = (0xF8 | ((dest >> 8) & 0x07)) as u8;
            buf[i + 2] = (dest & 0xFF) as u8;
            i += 2;
        }
        i += 2;
    }
    *pos = pos.wrapping_add(i as u32);
    i
}

fn arm64(pos: &mut u32, buf: &mut [u8]) -> usize {
    if buf.len() < 4 {
        return 0;
    }
    let end = buf.len() - 4;
    let mut i = 0;
    while i <= end {
        let src = ((buf[i + 3] as i32) << 24)
            + ((buf[i + 2] as i32) << 16)
            + ((buf[i + 1] as i32) << 8)
            + buf[i] as i32;
        let p = pos.wrapping_add(i as u32) as i32;
        // BL
        if ((src >> 26) & 0x3F) == 0x25 {
            let dest = (src.wrapping_sub(p >> 2) & 0x03FF_FFFF) | (0x94 << 24);
            buf[i..i + 4].copy_from_slice(&dest.to_le_bytes());
        }
        // ADRP
        if ((src >> 24) & 0x9F) == 0x90 {
            let addr = ((src >> 29) & 3) | ((src >> 3) & 0x001F_FFFC);
            if 0 == (addr.wrapping_add(0x0002_0000) & 0x001C_0000) {
                let addr = addr.wrapping_sub(p >> 12);
                let dest = (0x90 << 24)
                    | (src & 0x1F)
                    | ((addr & 3) << 29)
                    | ((addr & 0x0003_FFFC) << 3)
                    | (0i32.wrapping_sub(addr & 0x0002_0000) & 0x00E0_0000);
                buf[i..i + 4].copy_from_slice(&dest.to_le_bytes());
            }
        }
        i += 4;
    }
    *pos = pos.wrapping_add(i as u32);
    i
}

fn ppc(pos: &mut u32, buf: &mut [u8]) -> usize {
    if buf.len() < 4 {
        return 0;
    }
    let end = buf.len() - 4;
    let mut i = 0;
    while i <= end {
        let b3 = buf[i + 3] as i32;
        let b0 = buf[i] as i32;
        if (b0 & 0xFC) == 0x48 && (b3 & 0x03) == 0x01 {
            let b2 = buf[i + 2] as i32;
            let b1 = buf[i + 1] as i32;
            let src = ((b0 & 0x03) << 24) | ((b1 & 0xFF) << 16) | ((b2 & 0xFF) << 8) | (b3 & 0xFC);
            let dest = src.wrapping_sub(pos.wrapping_add(i as u32) as i32);
            buf[i] = (0x48 | ((dest >> 24) & 0x03)) as u8;
            buf[i + 1] = (dest >> 16) as u8;
            buf[i + 2] = (dest >> 8) as u8;
            buf[i + 3] = ((b3 & 0x03) | dest) as u8;
        }
        i += 4;
    }
    *pos = pos.wrapping_add(i as u32);
    i
}

fn sparc(pos: &mut u32, buf: &mut [u8]) -> usize {
    if buf.len() < 4 {
        return 0;
    }
    let end = buf.len() - 4;
    let mut i = 0;
    while i <= end {
        let b0 = buf[i] as i32;
        let b1 = buf[i + 1] as i32;
        if (b0 == 0x40 && (b1 & 0xC0) == 0x00) || (b0 == 0x7F && (b1 & 0xC0) == 0xC0) {
            let b2 = buf[i + 2] as i32;
            let b3 = buf[i + 3] as i32;
            let src =
                (((b0 & 0xFF) << 24) | ((b1 & 0xFF) << 16) | ((b2 & 0xFF) << 8) | (b3 & 0xFF)) << 2;
            let dest = src.wrapping_sub(pos.wrapping_add(i as u32) as i32) >> 2;
            let dest =
                (((0 - ((dest >> 22) & 1)) << 22) & 0x3FFF_FFFF) | (dest & 0x3F_FFFF) | 0x4000_0000;
            buf[i..i + 4].copy_from_slice(&dest.to_be_bytes());
        }
        i += 4;
    }
    *pos = pos.wrapping_add(i as u32);
    i
}

fn ia64(pos: &mut u32, buf: &mut [u8]) -> usize {
    const BRANCH_TABLE: [u32; 32] = [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 6, 6, 0, 0, 7, 7, 4, 4, 0, 0, 4, 4,
        0, 0,
    ];
    if buf.len() < 16 {
        return 0;
    }
    let end = buf.len() - 16;
    let mut i = 0;
    while i <= end {
        let mask = BRANCH_TABLE[(buf[i] & 0x1F) as usize];
        for slot in 0..3 {
            if ((mask >> slot) & 1) == 0 {
                continue;
            }
            let bit_pos = 5 + slot * 41;
            let byte_pos = bit_pos >> 3;
            let bit_res = bit_pos & 7;
            let mut instr: u64 = 0;
            for j in 0..6 {
                if i + byte_pos + j < buf.len() {
                    instr |= (buf[i + byte_pos + j] as u64) << (8 * j);
                }
            }
            let instr_norm = instr >> bit_res;
            if ((instr_norm >> 37) & 0x0F) != 0x05 || ((instr_norm >> 9) & 0x07) != 0x00 {
                continue;
            }
            let mut src = ((instr_norm >> 13) & 0x0F_FFFF) as i32;
            src |= (((instr_norm >> 36) & 1) as i32) << 20;
            src <<= 4;
            let dest = src.wrapping_sub((*pos as i32).wrapping_add(i as i32));
            let dest = (dest as u32) >> 4;
            let mut instr_norm = instr_norm;
            instr_norm &= !(0x8F_FFFF_u64 << 13);
            instr_norm |= ((dest & 0x0F_FFFF) as u64) << 13;
            instr_norm |= ((dest & 0x10_0000) as u64) << (36 - 20);
            let mut instr = instr & ((1_u64 << bit_res) - 1);
            instr |= instr_norm << bit_res;
            for j in 0..6 {
                if i + byte_pos + j < buf.len() {
                    buf[i + byte_pos + j] = (instr >> (8 * j)) as u8;
                }
            }
        }
        i += 16;
    }
    *pos = pos.wrapping_add(i as u32);
    i
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use lzma_rust2::filter::bcj::BcjReader;
    use lzma_rust2::filter::delta::DeltaReader;

    use super::*;

    const ALL: [Kind; 10] = [
        Kind::X86,
        Kind::Arm,
        Kind::ArmThumb,
        Kind::Arm64,
        Kind::Ppc,
        Kind::Sparc,
        Kind::Ia64,
        Kind::Delta(1),
        Kind::Delta(4),
        Kind::Delta(256),
    ];

    /// Bytes every filter finds something to convert in: each one's opcode
    /// patterns at every alignment, with the bytes after them random.
    fn code(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        let mut next = || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as u8
        };
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            match next() % 16 {
                // x86 CALL and JMP with a near target.
                0 => out.extend([0xE8, next(), next(), 0x00, 0x00]),
                1 => out.extend([0xE9, next(), next(), 0xFF, 0xFF]),
                2 => out.extend([0xE8, 0xE8, next(), 0x00, 0xFF]),
                // ARM BL, Thumb BL, ARM64 BL and ADRP, PowerPC, SPARC.
                3 => out.extend([next(), next(), next(), 0xEB]),
                4 => out.extend([next(), 0xF0 | (next() & 7), next(), 0xF8 | (next() & 7)]),
                5 => out.extend([next(), next(), next(), 0x94 | (next() & 3)]),
                6 => out.extend([
                    0x90 | (next() & 0x1F),
                    next(),
                    next(),
                    0x90 | (next() & 0x60),
                ]),
                7 => out.extend([0x48 | (next() & 3), next(), next(), 0x01 | (next() & 0xFC)]),
                8 => out.extend([0x40, next() & 0x3F, next(), next()]),
                9 => out.extend([0x7F, 0xC0 | next(), next(), next()]),
                // An IA-64 bundle with a branch template.
                10 => {
                    out.push(0x10 | (next() & 0x0F));
                    out.extend((0..15).map(|_| next()));
                }
                _ => out.push(next()),
            }
        }
        out.truncate(len);
        out
    }

    fn reference(kind: Kind, data: &[u8]) -> Vec<u8> {
        let input = Cursor::new(data.to_vec());
        let mut reader: Box<dyn Read> = match kind {
            Kind::X86 => Box::new(BcjReader::new_x86(input, 0)),
            Kind::Arm => Box::new(BcjReader::new_arm(input, 0)),
            Kind::ArmThumb => Box::new(BcjReader::new_arm_thumb(input, 0)),
            Kind::Arm64 => Box::new(BcjReader::new_arm64(input, 0)),
            Kind::Ppc => Box::new(BcjReader::new_ppc(input, 0)),
            Kind::Sparc => Box::new(BcjReader::new_sparc(input, 0)),
            Kind::Ia64 => Box::new(BcjReader::new_ia64(input, 0)),
            Kind::Delta(d) => Box::new(DeltaReader::new(input, d)),
        };
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        out
    }

    /// Feeds `data` in pieces of the sizes `sizes` cycles through, draining
    /// the output after each, then ends the input.
    fn decode(mut d: Decoder, data: &[u8], sizes: &[usize]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 97];
        let mut drain = |d: &mut Decoder, out: &mut Vec<u8>| {
            loop {
                let n = d.take(&mut buf);
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
        };
        let (mut at, mut k) = (0, 0);
        while at < data.len() {
            let end = (at + sizes[k % sizes.len()]).min(data.len());
            d.feed(&data[at..end]);
            drain(&mut d, &mut out);
            (at, k) = (end, k + 1);
        }
        d.finish();
        drain(&mut d, &mut out);
        assert!(d.done());
        out
    }

    /// Whatever the pieces the input comes in, the output is what
    /// lzma-rust2's own readers give, which sevenz-rust2 decodes with.
    #[test]
    fn decodes_as_lzma_rust2_does() {
        let data = code(20_000, 7);
        for kind in ALL {
            let want = reference(kind, &data);
            assert_ne!(want, data, "{kind:?} converts nothing");
            for sizes in [&[1][..], &[3, 5, 7], &[4096], &[20_000], &[16, 1, 33, 2]] {
                assert_eq!(
                    decode(Decoder::new(kind), &data, sizes),
                    want,
                    "{kind:?} fed {sizes:?}"
                );
            }
        }
    }

    /// A decoder resumed from the state saved at any offset hands out the
    /// rest of what one that ran from the start hands out, and continues it
    /// exactly.
    #[test]
    fn resumes_at_every_offset() {
        let data = code(3_000, 11);
        for kind in ALL {
            let want = reference(kind, &data);
            for at in 1..data.len() {
                let mut live = Decoder::new(kind);
                live.feed(&data[..at]);
                let resumed = Decoder::resume(kind, at as u64, &live.state()).unwrap();
                assert!(live.continues(&resumed), "{kind:?} at {at}");
                assert_eq!(
                    decode(resumed, &data[at..], &[13]),
                    want[at..],
                    "{kind:?} at {at}"
                );
            }
        }
    }

    /// The x86 filter does hold input back across some offsets, and a
    /// state that cannot be a filter's is refused.
    #[test]
    fn held_input_is_carried_and_bad_states_are_refused() {
        let data = code(3_000, 11);
        let held = (1..data.len())
            .filter(|&at| {
                let mut d = Decoder::new(Kind::X86);
                d.feed(&data[..at]);
                d.state().len() > 1
            })
            .count();
        assert!(held > 100, "{held}");

        assert!(Decoder::resume(Kind::X86, 10, &[]).is_err());
        assert!(Decoder::resume(Kind::X86, 2, &[0, 1, 2, 3]).is_err());
        assert!(Decoder::resume(Kind::X86, 100, &[0; 17]).is_err());
        // Each filter's own limit: the mask byte, then what it holds back.
        assert!(Decoder::resume(Kind::X86, 100, &[0; 5]).is_ok());
        assert!(Decoder::resume(Kind::X86, 100, &[0; 6]).is_err());
        assert!(Decoder::resume(Kind::Arm, 100, &[0; 4]).is_ok());
        assert!(Decoder::resume(Kind::Arm, 100, &[0; 5]).is_err());
        assert!(Decoder::resume(Kind::ArmThumb, 100, &[0; 5]).is_err());
        assert!(Decoder::resume(Kind::Ia64, 100, &[0; 16]).is_ok());
        assert!(Decoder::resume(Kind::Ia64, 100, &[0; 17]).is_err());
        assert!(Decoder::resume(Kind::Arm, 100, &[1]).is_err());
        assert!(Decoder::resume(Kind::Delta(4), 100, &[0; 3]).is_err());
        assert!(Decoder::resume(Kind::Delta(4), 100, &[0; 4]).is_ok());
    }

    #[test]
    fn kinds_are_read_from_coders() {
        use sevenz_rust2::EncoderMethod as M;
        assert_eq!(Kind::of(M::ID_BCJ_X86, &[]), Some(Kind::X86));
        assert_eq!(Kind::of(M::ID_BCJ_ARM64, &[]), Some(Kind::Arm64));
        assert_eq!(Kind::of(M::ID_BCJ_ARM64, &[0, 0, 0, 1]), None);
        assert_eq!(Kind::of(M::ID_DELTA, &[3]), Some(Kind::Delta(4)));
        assert_eq!(Kind::of(M::ID_DELTA, &[255]), Some(Kind::Delta(256)));
        assert_eq!(Kind::of(M::ID_DELTA, &[]), None);
        assert_eq!(Kind::of(M::ID_BCJ_RISCV, &[]), None);
        assert_eq!(Kind::of(M::ID_LZMA2, &[]), None);
    }
}
