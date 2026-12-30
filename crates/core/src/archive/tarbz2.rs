//! Bzip2 blocks feed the shared tar parser. Boundaries are accepted only
//! after a synthetic one-block stream decodes and verifies its CRC.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use super::accounted::{Accounted, Notes};
use super::storage::{Reader, Storage};
use super::targz::{BUF, CodecKind, Event, Feed, Profile, StreamPoint, TarAt};
use super::{Format, Item, Kind, Opened, Sink, SolidStream, SolidWalker, Unit, Worker};
use crate::journal::Resume;

pub const NAME: &str = "tar.bz2";

/// A `.bz2` that holds one file, not a tar: see [`super::raw`].
pub const RAW: &str = "bz2";
const BLOCK: u64 = 0x3141_5926_5359;
const END: u64 = 0x1772_4538_5090;
const MASK: u64 = (1 << 48) - 1;

static MAGIC_PAIRS: [u64; 1024] = magic_pairs();

const fn magic_pairs() -> [u64; 1024] {
    let mut table = [0; 1024];
    let magics = [BLOCK, END];
    let mut i = 0;
    while i < magics.len() {
        // Across all eight alignments, a whole-byte pair can start at
        // any of the first 33 bits of a magic.
        let mut shift = 0;
        while shift <= 32 {
            let pair = ((magics[i] >> shift) & 0xffff) as usize;
            table[pair / 64] |= 1 << (pair % 64);
            shift += 1;
        }
        i += 1;
    }
    table
}

/// Trial decodes allowed per block before it is refused as damaged.
const MAX_CANDIDATES: u32 = 64;

/// The next step for a damaged or truncated stream. The bzip2 tool writes
/// each block as soon as its CRC passes and tar extracts each entry as it
/// arrives, so from an untouched copy that pipe keeps the entries before
/// the damage. These errors don't say whether the archive was changed:
/// opening it checks the whole stream and says so, but the same decoder
/// also runs while it is extracted.
const DAMAGED_NEXT: &str = "copy or download the archive again. From a copy HatchZip has \
                            not extracted from, `bzip2 -dc ARCHIVE | tar -x` recovers the files \
                            before the damage";

/// An error about damage in the stream, with [`DAMAGED_NEXT`].
macro_rules! damaged {
    ($($arg:tt)*) => {
        anyhow::anyhow!("{}. To get the files, {}", format_args!($($arg)*), DAMAGED_NEXT)
    };
}

const NO_STREAM: &str = "the file does not start with a bzip2 stream; the archive is damaged";

fn find_magic(bytes: &[u8], base: u64, from_bit: u64) -> Option<(u64, u64)> {
    let base_bit = base.checked_mul(8)?;
    let mut next = from_bit.max(base_bit);
    if bytes.len() < 6 {
        return None;
    }
    let last = base
        .checked_add(bytes.len() as u64)?
        .checked_mul(8)?
        .checked_sub(48)?;
    if next > last {
        return None;
    }
    let mut pair = usize::try_from(next.div_ceil(16).checked_mul(2)?.checked_sub(base)?).ok()?;
    while pair + 1 < bytes.len() {
        let value = usize::from(u16::from_be_bytes([bytes[pair], bytes[pair + 1]]));
        if MAGIC_PAIRS[value / 64] & (1 << (value % 64)) != 0 {
            let bit = base.checked_add(pair as u64)?.checked_mul(8)?;
            // Five whole bytes guarantee an even-offset pair in every magic.
            // Its first such pair tests its start before any later match;
            // the cursor prevents overlapping pairs from testing starts twice.
            next = next.max(bit.saturating_sub(32));
            let stop = bit.min(last);
            while next <= stop {
                let candidate = next;
                next += 1;
                let byte = (candidate / 8 - base) as usize;
                let mut word = [0; 8];
                word[1..7].copy_from_slice(&bytes[byte..byte + 6]);
                word[7] = bytes.get(byte + 6).copied().unwrap_or(0);
                let magic = (u64::from_be_bytes(word) >> (8 - candidate % 8)) & MASK;
                if magic == BLOCK || magic == END {
                    return Some((candidate, magic));
                }
            }
        }
        pair += 2;
    }
    None
}

pub struct Solid {
    storage: Arc<Storage>,
    /// The point the scan began at: a resumed run's, or the start.
    from: Option<Resume>,
    profile: Profile,
    /// The one file a stream that is not a tar holds, `None` for a tar.
    raw: Option<super::raw::Raw>,
}

impl Solid {
    /// Decodes from `from`, or from the start of the archive.
    pub fn walk(&self, from: Option<&Resume>) -> Result<Walker> {
        Walker::new(&self.storage, from, self.raw.as_ref())
    }
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub struct Walker {
    inner: super::raw::Body<Bzip2>,
}

impl Walker {
    fn new(
        storage: &Storage,
        from: Option<&Resume>,
        raw: Option<&super::raw::Raw>,
    ) -> Result<Self> {
        let reader = storage.reader(None);
        let end = storage.original_len();
        let bz = match from {
            None => Bzip2::new(reader, end, &BzPoint::start())?,
            Some(r) => {
                let s = r.stream.as_ref().ok_or_else(|| {
                    anyhow!("the journal's resume point does not belong to a compressed tar")
                })?;
                if s.kind != CodecKind::Bzip2 {
                    bail!(
                        "the journal's resume point belongs to {}, not this archive's \
                         compressed stream",
                        match s.kind {
                            CodecKind::Gzip => "a gzip member of",
                            CodecKind::Xz => "an xz block of",
                            CodecKind::Bzip2 => "a bzip2 block of",
                            CodecKind::Zstd => "a zstd frame of",
                            CodecKind::SevenZ => "a 7z block of",
                            CodecKind::Rar => "a solid RAR",
                        }
                    );
                }
                if !matches!(s.at, TarAt::File { .. }) && r.written != 0 {
                    bail!(
                        "the journal's resume point claims a file is open where none is; the archive will not be modified"
                    );
                }
                Bzip2::new(
                    reader,
                    end,
                    &BzPoint {
                        bit: r.bit,
                        stream_start: s.member_start,
                        crc: s.combined_crc.ok_or_else(|| anyhow!("the journal lacks the bzip2 combined CRC; restore the original journal before resuming"))?,
                        level: s.level.ok_or_else(|| anyhow!("the journal lacks the bzip2 level; restore the original journal before resuming"))?,
                    },
                )?
            }
        };
        Ok(Self {
            inner: super::raw::Body::new(bz, raw, from)?,
        })
    }

    fn next(&mut self, max: usize) -> Result<Event<'_>> {
        self.inner.next(max)
    }

    fn point(&self) -> Result<Resume> {
        self.inner.point()
    }

    fn point_byte(&self) -> Option<u64> {
        self.inner.point_byte()
    }
}

impl SolidWalker for Walker {
    fn next(&mut self, max: usize) -> Result<Event<'_>> {
        self.next(max)
    }

    fn limit(&mut self, budget: super::storage::Budget) {
        self.inner.limit(budget);
    }

    fn point(&self) -> Result<Resume> {
        self.point()
    }

    fn point_byte(&self) -> Option<u64> {
        self.point_byte()
    }

    fn notes(&self) -> Notes {
        self.inner.notes()
    }
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub fn open(storage: &Arc<Storage>, from: Option<&Resume>) -> Result<Opened> {
    open_as(storage, from, false)
}

/// [`open`] for a `.bz2` that holds one file instead of a tar.
pub fn open_raw(storage: &Arc<Storage>, from: Option<&Resume>) -> Result<Opened> {
    open_as(storage, from, true).map_err(super::raw::for_one_file)
}

/// Up to `max` bytes from the start of the decoded stream, every check met
/// on the way verified. What tells a tar from one compressed file; see
/// `super::sniff`.
pub(super) fn head(storage: &Storage, max: usize) -> Result<Vec<u8>> {
    let mut feed = Bzip2::new(
        storage.reader(None),
        storage.original_len(),
        &BzPoint::start(),
    )?;
    super::tarxz::fill_head(&mut feed, max)
}

/// The one file a stream that is not a tar holds. The bzip2 container
/// does not say how long it is, so a fresh run leaves the size to the scan,
/// which counts it as it decodes the stream with every check verified (see
/// [`super::raw::counted`]). A resumed run takes the size from its journal,
/// and the walk stops as damage if the stream ends anywhere else.
fn raw_of(storage: &Storage, from: Option<&Resume>) -> Result<super::raw::Raw> {
    match from {
        Some(r) => super::raw::resumed(r, None),
        None => Ok(super::raw::Raw {
            path: super::raw::output_name(storage.primary(), &[".bz2"]),
            size: None,
            mtime: storage.modified(),
        }),
    }
}

fn open_as(storage: &Arc<Storage>, from: Option<&Resume>, is_raw: bool) -> Result<Opened> {
    let mut solid = Solid {
        storage: storage.clone(),
        from: from.cloned(),
        profile: Profile::default(),
        raw: None,
    };
    let name = storage
        .primary()
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    storage.expect_reads(
        storage
            .original_len()
            .saturating_sub(from.map_or(0, |r| r.bit / 8)),
    );
    let read = (|| -> Result<_> {
        if is_raw {
            solid.raw = Some(raw_of(storage, from)?);
        }
        let scanned = super::scan(storage, &solid, from)?;
        super::raw::counted(&mut solid.raw, &scanned.0)?;
        Ok(scanned)
    })();
    let (items, profile) = read
        .map_err(super::Damaged::unless_over_budget)
        .with_context(|| format!("checking {name} (nothing was changed)"))?;
    solid.profile = profile;
    Ok(Opened {
        name: if is_raw { RAW } else { NAME },
        format: Box::new(TarBz2 { solid }),
        // Even with no entries left there is one unit, so that a resume point
        // past the last entry still belongs to something.
        units: vec![Unit {
            start: 0,
            key: 0,
            items,
            encrypted: false,
        }],
        // Nothing is saved: the stream is never truncated from the end.
        tail_start: storage.original_len(),
    })
}

struct TarBz2 {
    solid: Solid,
}

impl Format for TarBz2 {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(TarBz2Worker { solid: &self.solid }))
    }

    fn solid(&self) -> Option<&dyn SolidStream> {
        Some(&self.solid)
    }

    fn accounted(&self, _units: &[Unit]) -> Result<Option<Accounted>> {
        let len = self.solid.storage.original_len();
        Ok(self.solid.profile.notes.of_stream(len))
    }
}

impl SolidStream for Solid {
    fn profile(&self) -> &Profile {
        &self.profile
    }

    fn walk(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
        Ok(Box::new(self.walk(from)?))
    }
}

/// Decodes the whole stream in one go, for `test` and `--verify-first`. The
/// extraction itself goes through the engine's streaming path instead.
struct TarBz2Worker<'a> {
    solid: &'a Solid,
}

impl Worker for TarBz2Worker<'_> {
    fn extract(&mut self, _unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        let mut w = self.solid.walk(self.solid.from.as_ref())?;
        loop {
            match w.next(BUF)? {
                Event::Entry { item, done, .. } if item.kind == Kind::File => {
                    // A resumed run's open file: only its rest is here.
                    let left = Item {
                        size: item.size - done,
                        ..item
                    };
                    let mut data = FileData {
                        walker: &mut w,
                        ended: false,
                    };
                    sink.item(&left, &mut data)?;
                    let mut rest = [0u8; 4096];
                    while data.read(&mut rest)? > 0 {}
                }
                Event::Entry { item, link, .. } => {
                    sink.item(&item, &mut Cursor::new(link.unwrap_or_default()))?;
                }
                Event::Data(_) | Event::FileEnd | Event::Point => {}
                Event::End => return Ok(()),
            }
        }
    }
}

/// One file's data, read through the walker.
struct FileData<'a> {
    walker: &'a mut Walker,
    ended: bool,
}

impl Read for FileData<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.ended && !buf.is_empty() {
            match self.walker.next(buf.len()) {
                Ok(Event::Data(d)) => {
                    buf[..d.len()].copy_from_slice(d);
                    return Ok(d.len());
                }
                Ok(Event::Point) => {}
                Ok(Event::FileEnd) => self.ended = true,
                Ok(_) => return Err(io::Error::other("the tar entry ended unexpectedly")),
                Err(e) => return Err(io::Error::other(format!("{e:#}"))),
            }
        }
        Ok(0)
    }
}

impl Feed for Bzip2 {
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.read(buf)
    }
    fn restartable(&self) -> bool {
        self.restart_point().is_some()
    }
    fn point(&self, tar_pos: u64, at: TarAt, written: u64) -> Result<Resume> {
        let p = self
            .restart_point()
            .ok_or_else(|| anyhow!("the bzip2 stream cannot be resumed here"))?;
        Ok(Resume {
            member: None,
            unit: 0,
            written,
            bit: p.bit,
            crc: 0,
            stream: Some(Box::new(StreamPoint {
                kind: CodecKind::Bzip2,
                member_start: p.stream_start,
                member_crc: 0,
                member_len: 0,
                level: Some(p.level),
                combined_crc: Some(p.crc),
                window: Vec::new(),
                block: 0,
                tar_pos,
                at,
                inside: None,
                rar: None,
            })),
        })
    }
    fn point_byte(&self) -> Option<u64> {
        self.restart_point().map(|p| p.bit / 8)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BzPoint {
    pub(crate) bit: u64,
    pub(crate) stream_start: bool,
    pub(crate) level: u8,
    pub(crate) crc: u32,
}

impl BzPoint {
    pub(crate) fn start() -> Self {
        Self {
            bit: 0,
            stream_start: true,
            level: 9,
            crc: 0,
        }
    }
}

/// Each candidate boundary is tried as the end of a synthetic one-block
/// stream. Only a successful decode, including its CRC, accepts it.
pub(crate) struct Bzip2<R = Reader> {
    input: Bits<R>,
    point: BzPoint,
    output: Vec<u8>,
    pos: usize,
    done: bool,
}

impl<R: Read + Seek> Bzip2<R> {
    pub(crate) fn new(reader: R, end: u64, at: &BzPoint) -> Result<Self> {
        let end_bit = end.checked_mul(8).ok_or_else(|| {
            anyhow!("the archive length overflows bzip2 bit indexing; the archive was not changed")
        })?;
        if at.bit > end_bit
            || !(1..=9).contains(&at.level)
            || (at.stream_start && !at.bit.is_multiple_of(8))
            || (at.stream_start && at.crc != 0)
        {
            bail!(
                "the journal's bzip2 resume point is inconsistent; the archive was not changed. Restore the original journal before resuming"
            );
        }
        Ok(Self {
            input: Bits::new(reader, end, at.bit)?,
            point: at.clone(),
            output: Vec::new(),
            pos: 0,
            done: false,
        })
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos == self.output.len() {
            if self.done {
                return Ok(0);
            }
            self.block()?;
        }
        let n = buf.len().min(self.output.len() - self.pos);
        buf[..n].copy_from_slice(&self.output[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }

    pub(crate) fn restart_point(&self) -> Option<BzPoint> {
        (!self.done && self.pos == self.output.len()).then(|| self.point.clone())
    }

    fn header(&mut self) -> Result<bool> {
        // The end of the file or zero padding only ends an archive after a
        // stream, or an empty or zeroed file would pass as an empty archive.
        let none_yet = self.input.bit == 0;
        if self.input.bit == self.input.end_bit {
            if none_yet {
                return Err(damaged!("{NO_STREAM}"));
            }
            return Ok(false);
        }
        let at = self.input.bit / 8;
        // Nothing before a stream header is needed again, and concatenated
        // empty streams would otherwise pile up in the buffer.
        self.input.discard_before(at);
        let first = self.input.take(8)?;
        if first == 0 {
            if none_yet {
                return Err(damaged!("{NO_STREAM}"));
            }
            // Check zero padding a chunk at a time and drop each one, so a
            // long padded tail costs no more memory than one chunk.
            while self.input.bit < self.input.end_bit {
                let byte = self.input.bit / 8;
                self.input.ensure(byte)?;
                self.input.discard_before(byte);
                self.input.bit = self
                    .input
                    .base
                    .checked_add(self.input.bytes.len() as u64)
                    .and_then(|b| b.checked_mul(8))
                    .ok_or_else(|| {
                        anyhow!("the bzip2 stream offset overflows; the archive was not changed")
                    })?;
                if self.input.bytes.iter().any(|&b| b != 0) {
                    return Err(damaged!(
                        "unexpected data follows the compressed data at byte {at}; the archive is damaged"
                    ));
                }
            }
            return Ok(false);
        }
        if first != u64::from(b'B') || self.input.take(16)? != 0x5a68 {
            if none_yet {
                return Err(damaged!("{NO_STREAM}"));
            }
            return Err(damaged!(
                "unexpected data follows the compressed data at byte {at}; the archive is damaged"
            ));
        }
        let level = self.input.take(8)? as u8;
        if !(b'1'..=b'9').contains(&level) {
            return Err(damaged!(
                "the bzip2 stream at byte {at} has an invalid level; the archive is damaged"
            ));
        }
        self.point.level = level - b'0';
        self.point.crc = 0;
        self.point.stream_start = false;
        self.point.bit = self.input.bit;
        Ok(true)
    }

    fn trailer(&mut self) -> Result<()> {
        if self.input.take(32)? as u32 != self.point.crc {
            return Err(damaged!(
                "the bzip2 stream is damaged (combined CRC mismatch); the archive is damaged"
            ));
        }
        let pad = (8 - self.input.bit % 8) % 8;
        if self.input.take(pad as usize)? != 0 {
            return Err(damaged!(
                "the bzip2 stream has nonzero padding; the archive is damaged"
            ));
        }
        self.point.bit = self.input.bit;
        self.point.stream_start = true;
        self.point.crc = 0;
        Ok(())
    }

    fn block(&mut self) -> Result<()> {
        self.output.clear();
        self.pos = 0;
        if self.point.stream_start && !self.header()? {
            self.done = true;
            return Ok(());
        }
        match self.input.take(48)? {
            END => return self.trailer(),
            BLOCK => {}
            _ => {
                return Err(damaged!(
                    "the bzip2 block at bit {} has a damaged header; the archive is damaged",
                    self.point.bit
                ));
            }
        }
        let crc = self.input.take(32)? as u32;
        let start = self.point.bit;
        // Keep the source bytes intact. A candidate is aligned only once,
        // when the decoder can prove that the preceding block ends there.
        self.input.discard_before(start / 8);
        let mut byte = self.input.bit / 8;
        let mut next = start + 80;
        // At most 20 bits per symbol, plus room for the tables and selectors,
        // covers every block a real compressor writes. The format itself has
        // no such bound (table code lengths can be padded with deltas that
        // cancel out), but without one a damaged archive would be buffered
        // whole while looking for a boundary.
        let limit = start / 8 + u64::from(self.point.level) * 400_000 + 65_536;
        // A false signature turns up about once in 2^47 bits, so a block with
        // many was planted to make every one of them a trial decode.
        let mut tries = 0;
        loop {
            self.input.ensure(byte)?;
            let stop = self.input.base + self.input.bytes.len() as u64;
            // A candidate must finish before the byte that trips the limit.
            let scan_stop = stop.min(limit);
            while let Some((candidate, magic)) = find_magic(
                &self.input.bytes[..(scan_stop - self.input.base) as usize],
                self.input.base,
                next,
            ) {
                next = candidate + 1;
                tries += 1;
                if tries > MAX_CANDIDATES {
                    return Err(damaged!(
                        "the bzip2 block at bit {start} holds more than {MAX_CANDIDATES} false block signatures; the archive is damaged"
                    ));
                }
                let offset = (start / 8 - self.input.base) as usize;
                if decode_block(
                    &self.input.bytes[offset..],
                    (start % 8) as usize,
                    (candidate - start) as usize,
                    self.point.level,
                    crc,
                    &mut self.output,
                )
                .is_some()
                {
                    self.point.crc = self.point.crc.rotate_left(1) ^ crc;
                    self.input.bit = candidate;
                    self.point.bit = candidate;
                    if magic == END {
                        self.input.take(48)?;
                        self.trailer()?;
                    }
                    return Ok(());
                }
            }
            byte = stop;
            if byte > limit {
                return Err(damaged!(
                    "the bzip2 block is damaged, or larger than any bzip2 compressor writes (no \
                     CRC-checked boundary). If it is not damaged, recompress it with bzip2"
                ));
            }
            // A signature in the final 47 bits may finish in the next chunk.
            let tail = stop
                .checked_mul(8)
                .ok_or_else(|| {
                    anyhow!("the bzip2 stream offset overflows; the archive was not changed")
                })?
                .saturating_sub(47);
            next = next.max(tail);
        }
    }
}

/// Shift whole words rather than rebuilding a block bit by bit. The final
/// byte is masked because its unused bits belong to the following block.
/// The block is decoded into `out`, the decoder's own buffer, so a highly
/// compressible block is never held twice; `out` is left empty on failure.
fn decode_block(
    bytes: &[u8],
    shift: usize,
    bits: usize,
    level: u8,
    crc: u32,
    out: &mut Vec<u8>,
) -> Option<()> {
    out.clear();
    let len = bits.div_ceil(8);
    let mut data = vec![0; 4 + (bits + 80).div_ceil(8)];
    data[..4].copy_from_slice(&[b'B', b'Z', b'h', b'0' + level]);
    let dest = &mut data[4..4 + len];
    if shift == 0 {
        dest.copy_from_slice(&bytes[..len]);
    } else {
        let mut pos = 0;
        while pos + 8 <= len {
            let word = u64::from_be_bytes(bytes[pos..pos + 8].try_into().ok()?);
            let next = u64::from(bytes.get(pos + 8).copied().unwrap_or(0));
            dest[pos..pos + 8]
                .copy_from_slice(&((word << shift) | (next >> (8 - shift))).to_be_bytes());
            pos += 8;
        }
        while pos < len {
            dest[pos] =
                (bytes[pos] << shift) | (bytes.get(pos + 1).copied().unwrap_or(0) >> (8 - shift));
            pos += 1;
        }
    }
    if !bits.is_multiple_of(8) {
        *dest.last_mut()? &= 0xff << (8 - bits % 8);
    }
    let trailer = [0x17, 0x72, 0x45, 0x38, 0x50, 0x90];
    let offset = bits / 8 + 4;
    let shift = bits % 8;
    for (i, byte) in trailer.into_iter().chain(crc.to_be_bytes()).enumerate() {
        data[offset + i] |= byte >> shift;
        if shift != 0 {
            data[offset + i + 1] |= byte << (8 - shift);
        }
    }
    let mut decoder = bzip2::read::BzDecoder::new(data.as_slice());
    // The level caps a block's size before its first RLE stage is undone,
    // not its output: that stage expands five encoded bytes to 259 bytes.
    let limit = u64::from(level) * 100_000 * 52;
    let read = (&mut decoder).take(limit + 1).read_to_end(out);
    if read.is_ok() && out.len() as u64 <= limit && decoder.total_in() == data.len() as u64 {
        Some(())
    } else {
        out.clear();
        None
    }
}

/// Large reads serve both header fields and the byte scanner. `base` never
/// precedes the durable point's byte, even when that point is unaligned.
struct Bits<R> {
    reader: R,
    bytes: Vec<u8>,
    base: u64,
    bit: u64,
    end: u64,
    end_bit: u64,
}

impl<R: Read + Seek> Bits<R> {
    fn new(mut reader: R, end: u64, bit: u64) -> Result<Self> {
        let end_bit = end.checked_mul(8).ok_or_else(|| {
            anyhow!("the archive length overflows bzip2 bit indexing; the archive was not changed")
        })?;
        reader
            .seek(SeekFrom::Start(bit / 8))
            .context("seeking to the bzip2 resume point")?;
        Ok(Self {
            reader,
            bytes: Vec::new(),
            base: bit / 8,
            bit,
            end,
            end_bit,
        })
    }

    fn discard_before(&mut self, byte: u64) {
        let n = (byte - self.base) as usize;
        self.bytes.drain(..n);
        self.base = byte;
    }

    fn ensure(&mut self, byte: u64) -> Result<()> {
        while byte >= self.base + self.bytes.len() as u64 {
            let offset = self.base + self.bytes.len() as u64;
            let n = (self.end.saturating_sub(offset)).min(1 << 20) as usize;
            if n == 0 {
                return Err(damaged!(
                    "the bzip2 data ends early or is damaged (no CRC-checked boundary)"
                ));
            }
            let start = self.bytes.len();
            self.bytes.resize(start + n, 0);
            self.reader
                .read_exact(&mut self.bytes[start..])
                .context("reading the bzip2 archive; check that all volumes are available")?;
        }
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<u64> {
        if n as u64 > self.end_bit.saturating_sub(self.bit) {
            return Err(damaged!(
                "the bzip2 data ends early or is damaged (no CRC-checked boundary)"
            ));
        }
        let mut value = 0;
        let mut left = n;
        while left > 0 {
            let byte = self.bit / 8;
            self.ensure(byte)?;
            let skip = (self.bit % 8) as usize;
            let count = left.min(8 - skip);
            value = (value << count)
                | u64::from(
                    (self.bytes[(byte - self.base) as usize] >> (8 - skip - count))
                        & (0xff >> (8 - count)),
                );
            self.bit += count as u64;
            left -= count;
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    fn naive_magic(bytes: &[u8], base: u64, from_bit: u64) -> Option<(u64, u64)> {
        let from = from_bit.max(base * 8);
        let mut rolling = 0;
        for bit in from..(base + bytes.len() as u64) * 8 {
            let byte = bytes[(bit / 8 - base) as usize];
            rolling = ((rolling << 1) | u64::from((byte >> (7 - bit % 8)) & 1)) & MASK;
            if bit - from >= 47 && (rolling == BLOCK || rolling == END) {
                return Some((bit + 1 - 48, rolling));
            }
        }
        None
    }

    fn plant(bytes: &mut [u8], at: usize, magic: u64) {
        for i in 0..48 {
            let bit = at + i;
            let mask = 1 << (7 - bit % 8);
            bytes[bit / 8] =
                (bytes[bit / 8] & !mask) | (((magic >> (47 - i)) as u8 & 1) << (7 - bit % 8));
        }
    }

    fn compare_searches(bytes: &[u8]) {
        for base in [0, 1, 4096, 4097] {
            for from in base * 8..=(base + bytes.len() as u64) * 8 + 8 {
                assert_eq!(
                    find_magic(bytes, base, from),
                    naive_magic(bytes, base, from),
                    "base {base}, from {from}, bytes {bytes:02x?}"
                );
            }
            let mut next = base * 8;
            let mut expected_from = next;
            for stop in 0..=bytes.len() {
                while let Some(found) = find_magic(&bytes[..stop], base, next) {
                    assert_eq!(Some(found), naive_magic(bytes, base, expected_from));
                    next = found.0 + 1;
                    expected_from = next;
                }
                next = next.max(((base + stop as u64) * 8).saturating_sub(47));
            }
            assert_eq!(naive_magic(bytes, base, expected_from), None);
        }
    }

    #[test]
    fn pair_search_matches_bit_by_bit_search() {
        let mut seed = 0x7138_b549_2ef0_6acdu64;
        let mut random = |len| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect()
        };
        for len in 0..=64 {
            compare_searches(&random(len));
        }
        for alignment in 0..8 {
            for first in [BLOCK, END] {
                for len in [6, 7, 16, 33] {
                    if alignment > len * 8 - 48 {
                        continue;
                    }
                    for at in [alignment, len * 8 - 48 - alignment] {
                        let mut bytes = random(len);
                        plant(&mut bytes, at, first);
                        compare_searches(&bytes);
                    }
                }
                for second in [BLOCK, END] {
                    for distance in [1, 7, 15, 16, 31, 32, 47, 48, 49, 55] {
                        let mut bytes = random(24);
                        plant(&mut bytes, alignment, first);
                        plant(&mut bytes, alignment + distance, second);
                        compare_searches(&bytes);
                    }
                }
            }
        }
    }

    struct Guard {
        data: Cursor<Vec<u8>>,
        first: u64,
    }

    impl Read for Guard {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(
                self.data.position() >= self.first,
                "read before the durable point"
            );
            self.data.read(buf)
        }
    }

    impl Seek for Guard {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.data.seek(pos)
        }
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../cli/tests/fixtures/tarbz2")
                .join(name),
        )
        .unwrap()
    }

    fn decoder(bytes: &[u8], point: &BzPoint) -> Bzip2<Guard> {
        Bzip2::new(
            Guard {
                data: Cursor::new(bytes.to_vec()),
                first: point.bit / 8,
            },
            bytes.len() as u64,
            point,
        )
        .unwrap()
    }

    fn decode(bz: &mut Bzip2<Guard>, size: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = vec![0; size];
        loop {
            let n = bz.read(&mut buf)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    #[test]
    fn every_block_and_stream_start_resumes_without_reading_its_prefix() {
        for name in ["level1.tar.bz2", "level9.tar.bz2", "multi.tar.bz2"] {
            let bytes = fixture(name);
            let mut bz = decoder(&bytes, &BzPoint::start());
            let mut out = Vec::new();
            let mut points = Vec::new();
            let mut buf = [0; 7777];
            loop {
                let n = bz.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
                if let Some(p) = bz.restart_point() {
                    points.push((p, out.len()));
                }
            }
            assert!(points.iter().any(|(p, _)| !p.bit.is_multiple_of(8)));
            if name == "multi.tar.bz2" {
                assert!(points.iter().filter(|(p, _)| p.stream_start).count() > 1);
            }
            for (point, at) in points {
                for size in [1, 65536] {
                    let mut bz = decoder(&bytes, &point);
                    assert_eq!(
                        decode(&mut bz, size).unwrap(),
                        out[at..],
                        "{name}: {point:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn zero_padding_longer_than_a_chunk_is_accepted_and_anything_else_refused() {
        let bytes = fixture("level1.tar.bz2");
        let out = decode(&mut decoder(&bytes, &BzPoint::start()), 65536).unwrap();
        let mut padded = bytes.clone();
        padded.resize(bytes.len() + 3 * (1 << 20) + 5, 0);
        let mut bz = decoder(&padded, &BzPoint::start());
        assert_eq!(decode(&mut bz, 65536).unwrap(), out);
        assert!(bz.input.bytes.len() <= 1 << 20);
        *padded.last_mut().unwrap() = 1;
        let err = decode(&mut decoder(&padded, &BzPoint::start()), 65536).unwrap_err();
        assert!(format!("{err:#}").contains("unexpected data follows"));
    }

    #[test]
    fn a_block_decodes_to_far_more_than_its_level_size() {
        let zeros = vec![0; 4_000_000];
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::new(1));
        std::io::Write::write_all(&mut enc, &zeros).unwrap();
        let bytes = enc.finish().unwrap();
        let mut bz = decoder(&bytes, &BzPoint::start());
        let mut buf = vec![0; 1 << 20];
        bz.read(&mut buf).unwrap();
        assert!(bz.output.len() > 100_000 * 30, "{}", bz.output.len());
        assert_eq!(
            decode(&mut decoder(&bytes, &BzPoint::start()), 65536).unwrap(),
            zeros
        );
    }

    /// A block has no length, so one damaged block in a large archive fails
    /// its CRC at its real end and at every later boundary, and the scan
    /// runs on to the size limit. Hitting the limit is therefore damage in
    /// practice, not a valid block this build can't read.
    #[test]
    fn a_damaged_block_in_a_large_archive_reaches_the_size_limit() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let noise: Vec<u8> = (0..600_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::new(1));
        std::io::Write::write_all(&mut enc, &noise).unwrap();
        let mut bytes = enc.finish().unwrap();
        bytes[2000] ^= 0xff;
        let err = decode(&mut decoder(&bytes, &BzPoint::start()), 65536).unwrap_err();
        assert!(
            format!("{err:#}").contains("larger than any bzip2 compressor writes"),
            "{err:#}"
        );
    }

    #[test]
    fn a_file_without_a_first_stream_is_refused() {
        for bytes in [&[][..], &[0; 32][..], &b"PK\x03\x04 not bzip2"[..]] {
            let err = decode(&mut decoder(bytes, &BzPoint::start()), 65536).unwrap_err();
            assert!(
                format!("{err:#}").contains("does not start with a bzip2 stream"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn a_block_full_of_planted_signatures_is_refused() {
        let mut bytes = b"BZh1".to_vec();
        bytes.extend_from_slice(&BLOCK.to_be_bytes()[2..]);
        bytes.extend_from_slice(&[0; 4]);
        for _ in 0..=MAX_CANDIDATES {
            bytes.extend_from_slice(&[0xff; 4]);
            bytes.extend_from_slice(&BLOCK.to_be_bytes()[2..]);
        }
        bytes.resize(bytes.len() + 64, 0xff);
        let err = decode(&mut decoder(&bytes, &BzPoint::start()), 65536).unwrap_err();
        assert!(
            format!("{err:#}").contains("false block signatures"),
            "{err:#}"
        );
    }

    #[test]
    fn a_resumed_stream_still_checks_its_combined_crc() {
        let bytes = fixture("level1.tar.bz2");
        let mut bz = decoder(&bytes, &BzPoint::start());
        let mut buf = vec![0; 50_000_000];
        bz.read(&mut buf).unwrap();
        let mut point = bz.restart_point().unwrap();
        assert!(!point.stream_start);
        point.crc ^= 1;
        let err = decode(&mut decoder(&bytes, &point), 65536).unwrap_err();
        assert!(format!("{err:#}").contains("combined CRC mismatch"));
    }

    #[test]
    fn damage_names_the_bzip2_pipe_as_the_next_step() {
        let mut bytes = fixture("level1.tar.bz2");
        bytes.truncate(bytes.len() / 2);
        let err = format!(
            "{:#}",
            decode(&mut decoder(&bytes, &BzPoint::start()), 65536).unwrap_err()
        );
        assert!(err.contains("ends early"), "got: {err}");
        assert!(
            err.contains("copy or download the archive again"),
            "got: {err}"
        );
        assert!(err.contains("`bzip2 -dc ARCHIVE | tar -x`"), "got: {err}");
        assert!(!err.contains("Download it again"), "got: {err}");
    }

    /// A bzip2 file that is not a tar opens as the one file it holds.
    #[test]
    fn a_bare_bzip2_file_opens_as_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notar.bz2");
        let bytes = fixture("not-tar.bz2");
        std::fs::write(&path, &bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let o = super::super::open(&storage, None, None, None).unwrap();
        assert_eq!(o.name, RAW);
        let [item] = o.units[0].items.as_slice() else {
            panic!("one item");
        };
        assert_eq!(item.path, std::path::Path::new("notar"));
        assert_eq!(item.kind, Kind::File);
        drop(o);
        drop(storage);
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "the file was changed");
    }

    #[test]
    fn bzip2_rejects_overflowing_archive_length_and_bit() {
        for end in [1u64 << 61, u64::MAX] {
            let err = Bzip2::new(Cursor::new(Vec::<u8>::new()), end, &BzPoint::start())
                .err()
                .unwrap();
            assert!(
                format!("{err:#}").contains("overflows bzip2 bit indexing"),
                "{end}: {err:#}"
            );
        }
        let past_end = BzPoint {
            bit: 801,
            stream_start: false,
            crc: 0,
            level: 1,
        };
        assert!(Bzip2::new(Cursor::new(vec![0u8; 100]), 100, &past_end).is_err());
        assert_eq!(find_magic(&[0u8; 16], 1u64 << 61, 0), None);
    }
}
