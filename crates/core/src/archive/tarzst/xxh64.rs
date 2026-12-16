//! XXH64 over a zstd frame's output, as its checksum is made (the low 32
//! bits of the hash with seed 0), with a state a resume point can carry:
//! a point inside the frame records it, and a resumed run hashes on from
//! there. ruzstd's own hash, from twox-hash, has no state that can be
//! saved, so the frame decoder is built without it and this is the check.
//! A build without the patched ruzstd only loads a state, to check a
//! journal's point.
#![cfg_attr(not(zstd_snapshot), allow(dead_code))]

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

/// What [`Xxh64::save`] writes: four accumulators, the length so far, and
/// the bytes of an unfinished 32-byte stripe, always 32 of them.
pub const SAVED_LEN: usize = 4 * 8 + 8 + 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xxh64 {
    acc: [u64; 4],
    total: u64,
    /// The unfinished stripe: `total % 32` bytes of it are filled.
    stripe: [u8; 32],
}

fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(P2))
        .rotate_left(31)
        .wrapping_mul(P1)
}

fn merge(h: u64, acc: u64) -> u64 {
    (h ^ round(0, acc)).wrapping_mul(P1).wrapping_add(P4)
}

fn lane(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().expect("8 bytes"))
}

impl Default for Xxh64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Xxh64 {
    /// With seed 0, as zstd uses.
    pub fn new() -> Self {
        Self {
            acc: [P1.wrapping_add(P2), P2, 0, 0u64.wrapping_sub(P1)],
            total: 0,
            stripe: [0; 32],
        }
    }

    fn filled(&self) -> usize {
        (self.total % 32) as usize
    }

    fn stripe(acc: &mut [u64; 4], s: &[u8]) {
        for (i, a) in acc.iter_mut().enumerate() {
            *a = round(*a, lane(&s[8 * i..]));
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        let filled = self.filled();
        self.total += data.len() as u64;
        if filled > 0 {
            let take = (32 - filled).min(data.len());
            self.stripe[filled..filled + take].copy_from_slice(&data[..take]);
            data = &data[take..];
            if filled + take < 32 {
                return;
            }
            let stripe = self.stripe;
            Self::stripe(&mut self.acc, &stripe);
        }
        let mut chunks = data.chunks_exact(32);
        for s in &mut chunks {
            Self::stripe(&mut self.acc, s);
        }
        let rest = chunks.remainder();
        self.stripe[..rest.len()].copy_from_slice(rest);
    }

    pub fn digest(&self) -> u64 {
        let [a1, a2, a3, a4] = self.acc;
        let mut h = if self.total >= 32 {
            let h = a1
                .rotate_left(1)
                .wrapping_add(a2.rotate_left(7))
                .wrapping_add(a3.rotate_left(12))
                .wrapping_add(a4.rotate_left(18));
            merge(merge(merge(merge(h, a1), a2), a3), a4)
        } else {
            // With no full stripe, the third accumulator still holds the
            // seed.
            a3.wrapping_add(P5)
        };
        h = h.wrapping_add(self.total);
        let mut rest = &self.stripe[..self.filled()];
        while rest.len() >= 8 {
            h ^= round(0, lane(rest));
            h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
            rest = &rest[8..];
        }
        if rest.len() >= 4 {
            h ^= u64::from(u32::from_le_bytes(rest[..4].try_into().expect("4 bytes")))
                .wrapping_mul(P1);
            h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
            rest = &rest[4..];
        }
        for b in rest {
            h ^= u64::from(*b).wrapping_mul(P5);
            h = h.rotate_left(11).wrapping_mul(P1);
        }
        h ^= h >> 33;
        h = h.wrapping_mul(P2);
        h ^= h >> 29;
        h = h.wrapping_mul(P3);
        h ^ (h >> 32)
    }

    pub fn save(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SAVED_LEN);
        for a in self.acc {
            out.extend_from_slice(&a.to_le_bytes());
        }
        out.extend_from_slice(&self.total.to_le_bytes());
        out.extend_from_slice(&self.stripe);
        out
    }

    /// The state [`Self::save`] wrote, if `saved` is as long as one.
    pub fn load(saved: &[u8]) -> Option<Self> {
        if saved.len() != SAVED_LEN {
            return None;
        }
        let word = |i: usize| lane(&saved[8 * i..]);
        Some(Self {
            acc: [word(0), word(1), word(2), word(3)],
            total: word(4),
            stripe: saved[40..].try_into().ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference values from xxHash's own sanity checks.
    #[test]
    fn known_values() {
        assert_eq!(Xxh64::new().digest(), 0xEF46_DB37_51D8_E999);
        let mut h = Xxh64::new();
        h.update(b"abc");
        assert_eq!(h.digest(), 0x44BC_2CF5_AD77_0999);
    }

    /// zstd's frame checksum is this hash's low 32 bits: compared with the
    /// checksum libzstd writes, for lengths around every stripe and lane
    /// size, fed in pieces of every size and carried through save and load
    /// in the middle.
    #[test]
    fn matches_the_checksum_zstd_writes() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        for len in (0..100).chain([255, 256, 257, 1000, 4097, 5000]) {
            let data = &data[..len];
            let frame = zstd::bulk::Compressor::new(1)
                .and_then(|mut c| {
                    c.include_checksum(true)?;
                    c.compress(data)
                })
                .unwrap();
            let want = u32::from_le_bytes(frame[frame.len() - 4..].try_into().unwrap());
            for piece in [1, 3, 8, 31, 32, 33, 100, usize::MAX] {
                let mut h = Xxh64::new();
                for (i, p) in data.chunks(piece.min(len.max(1))).enumerate() {
                    if i % 2 == 1 {
                        h = Xxh64::load(&h.save()).unwrap();
                    }
                    h.update(p);
                }
                assert_eq!(h.digest() as u32, want, "length {len}, pieces of {piece}");
            }
        }
        assert!(Xxh64::load(&[0; SAVED_LEN - 1]).is_none());
    }
}
