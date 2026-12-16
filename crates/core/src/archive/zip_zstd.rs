//! A block in a ZIP method 93 entry can refer to earlier output and reuse
//! entropy tables and repeat offsets. Try a fresh decoder at each cut with
//! a compact replay of sequence blocks and the last window of output.
//! Accept the plan only if every block agrees byte for byte with continuous
//! decoding and the original frame checksum (when present) and ZIP CRC pass.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Take};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zstd::stream::raw::{DParameter, Decoder, Operation};

use super::Stream;
use super::storage::Reader;

const BLOCK: usize = 128 * 1024;
const HISTORY: usize = 2 * 1024 * 1024;
pub(crate) const LIMIT: usize = 4096;
const MAGIC: u32 = 0xfd2fb528;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Cut {
    input: u64,
    output: u64,
    // None at a frame boundary. Otherwise the original trailer length.
    trailer: Option<u8>,
    digest: [u8; 32],
    seed_hash: [u8; 32],
    compressed: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    cuts: Vec<Cut>,
    seed: VecDeque<Vec<u8>>,
    seal: [u8; 32],
}

impl Plan {
    fn check(&self, s: &Stream, size: u64, written: u64, bit: u64) -> Result<usize> {
        ensure!(
            (2..=LIMIT).contains(&self.cuts.len()),
            "invalid checkpoint count"
        );
        let mut pos = s.data_start;
        let mut out = 0;
        let end = pos
            .checked_add(s.packed)
            .ok_or_else(|| anyhow::anyhow!("invalid ZIP extent"))?;
        let mut index = None;
        for (i, c) in self.cuts.iter().enumerate() {
            if written == out && pos.checked_mul(8) == Some(bit) {
                index = Some(i);
            }
            ensure!(
                c.input > pos
                    && c.input <= end
                    && c.output > out
                    && c.output <= size
                    && c.output - out <= crate::engine::stream_step() + BLOCK as u64
                    && c.trailer.is_none() == (i + 1 == self.cuts.len())
                    && matches!(c.trailer, None | Some(0 | 4)),
                "invalid Zstandard checkpoint"
            );
            pos = c.input;
            out = c.output;
        }
        ensure!(
            out == size
                && pos == end
                && self.cuts.last().unwrap().trailer.is_none()
                && self.seal == seal(s, &self.cuts)?,
            "damaged Zstandard recovery plan"
        );
        if let Some(i) = index {
            ensure!(
                self.seed.len() <= MAX_BLOCKS
                    && self.seed.iter().map(Vec::len).sum::<usize>() <= MAX_SEED
            );
            if i == 0 {
                ensure!(self.seed.is_empty());
            } else {
                ensure!(
                    seed_hash(&self.seed) == self.cuts[i - 1].seed_hash,
                    "damaged Zstandard seed"
                );
            }
        }
        index.ok_or_else(|| anyhow::anyhow!("inconsistent Zstandard resume position"))
    }

    pub(crate) fn cut_count(&self) -> usize {
        self.cuts.len()
    }

    // JSON needs at most four bytes per stored byte including the comma.
    // Include delimiters, the seal and the largest possible replay seed.
    pub(crate) fn journal_bytes(&self) -> u64 {
        (1024 + 512 * self.cut_count() + 4 * MAX_SEED + 3 * MAX_BLOCKS) as u64
    }

    pub(crate) fn validate(
        &self,
        stream: &Stream,
        size: u64,
        at: &crate::journal::Resume,
    ) -> Result<()> {
        ensure!(
            at.written > 0 && at.stream.is_none(),
            "invalid Zstandard position"
        );
        self.check(stream, size, at.written, at.bit)?;
        Ok(())
    }

    // Maximum additional output before each punch, less input actually
    // eligible at the previous point. Never use the average ratio.
    pub(crate) fn rise(&self, start: u64, done: u64, alloc: crate::fsutil::Alloc) -> u64 {
        let mut prev = start;
        let mut peak = 0;
        for cut in self.cuts.iter().filter(|c| c.input > start) {
            peak = peak.max(
                alloc
                    .file(cut.output)
                    .saturating_sub(done)
                    .saturating_sub(prev - start),
            );
            prev = cut.input;
        }
        peak
    }
}

fn seal(s: &Stream, cuts: &[Cut]) -> Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(&(s.data_start, s.packed, s.crc, cuts))?).into())
}

fn decoder() -> Result<Decoder<'static>> {
    let mut d = Decoder::new()?;
    d.set_parameter(DParameter::WindowLogMax(24))?;
    Ok(d)
}

fn feed(d: &mut Decoder<'_>, bytes: &[u8], out: &mut [u8], last: bool) -> Result<usize> {
    let status = d.run_on_buffers(bytes, out)?;
    ensure!(
        status.bytes_read == bytes.len()
            && (status.remaining == 0) == last
            && status.bytes_written <= BLOCK,
        "incomplete Zstandard block"
    );
    Ok(status.bytes_written)
}

// Only the sequence codes and entropy state matter during warm-up. A raw
// literals section and an RLE one use the same size encoding. Replacing
// literal bytes by one repeated zero preserves lengths and offset updates.
// A decoder can reject this trial. The comparison in prove is mandatory.
const MAX_SEED: usize = 65536;
const MAX_BLOCKS: usize = 512;
fn seed_hash(seed: &VecDeque<Vec<u8>>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for block in seed {
        hash.update((block.len() as u64).to_le_bytes());
        hash.update(block);
    }
    hash.finalize().into()
}
#[derive(Default)]
struct History {
    window: VecDeque<u8>,
    seed: VecDeque<Vec<u8>>,
    bytes: usize,
}
impl History {
    fn restore(&mut self, plan: &Plan) {
        self.seed.clone_from(&plan.seed);
        self.bytes = self.seed.iter().map(Vec::len).sum();
    }
    fn remember(&mut self, b: &Blocks) {
        if b.trailer.is_none() {
            self.seed.clear();
            self.bytes = 0;
            return;
        }
        if b.data[0] & 7 != 4 || b.data.len() < 5 {
            return;
        }
        let src = &b.data;
        let mut compact;
        if src[3] & 3 == 0 {
            let n = match (src[3] >> 2) & 3 {
                0 | 2 => 1,
                1 => 2,
                _ => 3,
            };
            if src.len() < 3 + n {
                return;
            }
            let mut size = [0u8; 4];
            size[..n].copy_from_slice(&src[3..3 + n]);
            let len = (u32::from_le_bytes(size) >> if n == 1 { 3 } else { 4 }) as usize;
            if 3 + n + len > src.len() {
                return;
            }
            compact = src[..3 + n].to_vec();
            compact[3] |= 1;
            compact.push(0);
            compact.extend_from_slice(&src[3 + n + len..]);
            let h = (((compact.len() - 3) as u32) << 3) | 4;
            compact[..3].copy_from_slice(&h.to_le_bytes()[..3]);
        } else {
            compact = src.clone();
        }
        self.bytes += compact.len();
        self.seed.push_back(compact);
        while self.bytes > MAX_SEED || self.seed.len() > MAX_BLOCKS {
            self.bytes -= self.seed.pop_front().unwrap().len();
        }
    }
    fn push(&mut self, b: &[u8]) {
        let n = b.len().min(HISTORY);
        self.window
            .drain(..(self.window.len() + n).saturating_sub(HISTORY));
        self.window.extend(b[b.len() - n..].iter().copied());
    }

    fn restart(&mut self) -> Result<Decoder<'static>> {
        let mut d = decoder()?;
        let mut out = vec![0; BLOCK + 1];
        // An ordinary frame with an unknown content size, no checksum and
        // a 2 MiB window. Raw blocks supply the dictionary as output, never
        // as an untrusted formatted dictionary.
        ensure!(feed(&mut d, &[0x28, 0xb5, 0x2f, 0xfd, 0, 88], &mut out, false)? == 0);
        // Give warm-up matches a full addressable window, then replace
        // all their output with real history before reading live input.
        if !self.seed.is_empty() {
            for _ in 0..HISTORY / BLOCK {
                ensure!(feed(&mut d, &[2, 0, 16, 0], &mut out, false)? == BLOCK);
            }
            for block in &self.seed {
                ensure!(block.len() >= 4 && block[0] & 7 == 4);
                feed(&mut d, block, &mut out, false)?;
            }
        }
        let mut raw = Vec::with_capacity(BLOCK + 3);
        for bytes in self.window.make_contiguous().chunks(BLOCK) {
            raw.clear();
            raw.extend_from_slice(&((bytes.len() as u32) << 3).to_le_bytes()[..3]);
            raw.extend_from_slice(bytes);
            ensure!(feed(&mut d, &raw, &mut out, false)? == bytes.len());
        }
        Ok(d)
    }
}

struct Blocks {
    input: BufReader<Take<Reader>>,
    pos: u64,
    end: u64,
    data: Vec<u8>,
    original: Option<Decoder<'static>>,
    resumed: Option<Decoder<'static>>,
    trailer: Option<u8>,
    other: Vec<u8>,
    packed: crc32fast::Hasher,
}

impl Blocks {
    fn new(
        mut reader: Reader,
        s: &Stream,
        prev: Option<&Cut>,
        history: &mut History,
    ) -> Result<Self> {
        let pos = prev.map_or(s.data_start, |c| c.input);
        let end = s
            .data_start
            .checked_add(s.packed)
            .ok_or_else(|| anyhow::anyhow!("invalid ZIP extent"))?;
        ensure!(pos <= end && end <= u64::MAX / 8);
        reader.seek(SeekFrom::Start(pos))?;
        let trailer = prev.and_then(|c| c.trailer);
        Ok(Self {
            input: BufReader::with_capacity(1024 * 1024, reader.take(end - pos)),
            pos,
            end,
            data: Vec::with_capacity(BLOCK + 7),
            original: None,
            resumed: if trailer.is_some() {
                Some(history.restart()?)
            } else {
                None
            },
            trailer,
            other: vec![0; BLOCK + 1],
            packed: crc32fast::Hasher::new(),
        })
    }

    fn take(&mut self, n: usize) -> Result<()> {
        let at = self.data.len();
        ensure!(
            self.end - self.pos >= n as u64,
            "truncated Zstandard stream"
        );
        self.data.resize(at + n, 0);
        self.input.read_exact(&mut self.data[at..])?;
        self.packed.update(&self.data[at..]);
        self.pos += n as u64;
        Ok(())
    }

    fn take_crc(&mut self) -> u32 {
        std::mem::replace(&mut self.packed, crc32fast::Hasher::new()).finalize()
    }

    // Exactly one block. A zero-length block is not EOF.
    fn block(&mut self, out: &mut [u8]) -> Result<usize> {
        self.data.clear();
        if self.trailer.is_none() {
            self.take(5)?;
            ensure!(
                self.data[..4] == MAGIC.to_le_bytes(),
                "expected a Zstandard frame"
            );
            let f = self.data[4];
            ensure!(f & 0x1b == 0, "dictionary or reserved flags");
            let single = f & 32 != 0;
            let extra = usize::from(!single) + [usize::from(single), 2, 4, 8][(f >> 6) as usize];
            self.take(extra)?;
            self.trailer = Some(if f & 4 == 0 { 0 } else { 4 });
            let mut d = decoder()?;
            ensure!(feed(&mut d, &self.data, out, false)? == 0);
            self.original = Some(d);
            self.data.clear();
        }
        self.take(3)?;
        let h = u32::from_le_bytes([self.data[0], self.data[1], self.data[2], 0]);
        let last = h & 1 != 0;
        let kind = (h >> 1) & 3;
        ensure!(kind != 3 && h >> 3 <= BLOCK as u32, "bad Zstandard block");
        self.take(if kind == 1 { 1 } else { (h >> 3) as usize })?;
        let payload = self.data.len();
        if last {
            self.take(self.trailer.unwrap() as usize)?;
        }
        let n = if let Some(d) = &mut self.original {
            let n = feed(d, &self.data, out, last)?;
            if let Some(r) = &mut self.resumed {
                let m = feed(r, &self.data[..payload], &mut self.other, last)?;
                ensure!(
                    n == m && out[..n] == self.other[..m],
                    "block depends on earlier decoder state"
                );
            }
            n
        } else {
            feed(
                self.resumed.as_mut().unwrap(),
                &self.data[..payload],
                out,
                last,
            )?
        };
        if last {
            self.original = None;
            self.resumed = None;
            self.trailer = None;
        }
        Ok(n)
    }
}

fn verify_cut(c: &Cut, b: &mut Blocks, h: &History) -> Result<()> {
    ensure!(
        c.compressed == b.take_crc() && c.seed_hash == seed_hash(&h.seed) && c.trailer == b.trailer,
        "compressed Zstandard segment changed"
    );
    Ok(())
}

pub(crate) fn prove(reader: Reader, s: &Stream, size: u64, step: u64) -> Result<Plan> {
    ensure!(step > 0 && size.div_ceil(step + BLOCK as u64) <= LIMIT as u64);
    let mut history = History::default();
    let mut b = Blocks::new(reader, s, None, &mut history)?;
    let mut buf = vec![0; BLOCK + 1];
    let mut crc = crc32fast::Hasher::new();
    let mut hash = Sha256::new();
    let mut cuts = Vec::new();

    let (mut written, mut base) = (0u64, 0u64);
    while b.pos < b.end {
        let n = b.block(&mut buf)?;
        // Keep this path to single frames.
        ensure!(b.trailer.is_some() || b.pos == b.end);
        history.remember(&b);
        written = written
            .checked_add(n as u64)
            .filter(|v| *v <= size)
            .ok_or_else(|| anyhow::anyhow!("bad ZIP length"))?;
        let bytes = &buf[..n];
        hash.update(bytes);
        crc.update(bytes);
        history.push(bytes);
        if (written - base >= step && written < size) || b.pos == b.end {
            ensure!(cuts.len() < LIMIT && written > base);
            cuts.push(Cut {
                input: b.pos,
                output: written,
                trailer: b.trailer,
                digest: hash.finalize_reset().into(),
                seed_hash: seed_hash(&history.seed),
                compressed: b.take_crc(),
            });
            base = written;
            if b.trailer.is_some() && b.pos != b.end {
                b.resumed = Some(history.restart()?);
            }
        }
    }
    ensure!(
        b.trailer.is_none() && written == size && Some(crc.finalize()) == s.crc && cuts.len() > 1,
        "incomplete or damaged Zstandard entry"
    );
    Ok(Plan {
        seal: seal(s, &cuts)?,
        seed: VecDeque::new(),
        cuts,
    })
}

fn matches(c: &Cut, hash: Sha256) -> Result<()> {
    ensure!(
        <[u8; 32]>::from(hash.finalize()) == c.digest,
        "Zstandard checkpoint SHA-256 mismatch"
    );
    Ok(())
}

// On a fresh run the original decoder can continue through the whole
// frame. After a resume, restart at every cut: each replay was compared
// with the original only as far as the next cut.
pub(super) struct Verified {
    plan: Plan,
    next: usize,
    blocks: Blocks,
    history: History,
    written: u64,
    hash: Sha256,
}

impl Verified {
    pub(super) fn open(
        reader: Reader,
        s: &Stream,
        size: u64,
        at: &crate::journal::Resume,
        plan: &Plan,
        file: &mut File,
        stop: &AtomicBool,
    ) -> Result<Self> {
        let next = plan.check(s, size, at.written, at.bit)?;
        let mut history = History::default();
        if next > 0 {
            // Never seed a decoder from a changed part file. Check every
            // completed segment, retaining only the last window in memory.
            file.seek(SeekFrom::Start(0))?;
            let mut buf = vec![0; BLOCK];
            let mut pos = 0;
            for c in &plan.cuts[..next] {
                let mut hash = Sha256::new();
                while pos < c.output {
                    if stop.load(Ordering::Relaxed) {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                    }
                    let n = (c.output - pos).min(BLOCK as u64) as usize;
                    file.read_exact(&mut buf[..n])?;
                    hash.update(&buf[..n]);
                    history.push(&buf[..n]);
                    pos += n as u64;
                }
                matches(c, hash)?;
            }
            history.restore(plan);
        }
        let prev = next.checked_sub(1).map(|i| &plan.cuts[i]);
        let blocks = Blocks::new(reader, s, prev, &mut history)?;
        Ok(Self {
            plan: plan.clone(),
            next,
            blocks,
            history,
            written: at.written,
            hash: Sha256::new(),
        })
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        // Return several whole blocks per write. Never cross a cut: the
        // caller must flush exactly the output described by that point.
        let mut filled = 0;
        while let Some(c) = self.plan.cuts.get(self.next) {
            let n = self.blocks.block(&mut buf[filled..])?;
            self.history.remember(&self.blocks);
            let bytes = &buf[filled..filled + n];
            if self.blocks.original.is_none() {
                self.history.push(bytes);
            }
            self.hash.update(bytes);
            filled += n;
            self.written += n as u64;
            ensure!(
                self.blocks.pos <= c.input && self.written <= c.output,
                "Zstandard segment changed"
            );
            if self.blocks.pos == c.input {
                ensure!(
                    self.written == c.output,
                    "incorrect Zstandard segment length"
                );
                matches(c, std::mem::take(&mut self.hash))?;
                verify_cut(c, &mut self.blocks, &self.history)?;
                self.next += 1;
                if c.trailer.is_some() {
                    if self.blocks.original.is_none() {
                        self.blocks.resumed = Some(self.history.restart()?);
                    }
                    self.plan.seed.clone_from(&self.history.seed);
                }
                break;
            }
            if buf.len() - filled < BLOCK + 1 {
                break;
            }
        }
        Ok(filled)
    }

    pub(super) fn point(&self) -> Option<u64> {
        let cut = self.plan.cuts.get(self.next.checked_sub(1)?)?;
        (cut.input == self.blocks.pos && cut.trailer.is_some()).then_some(cut.input * 8)
    }

    pub(super) fn next_output(&self) -> Option<u64> {
        self.plan.cuts.get(self.next).map(|cut| cut.output)
    }

    pub(super) fn plan(&self) -> &Plan {
        &self.plan
    }
}
