//! Our own decode of a 7z block that is LZMA2, alone or behind one of the
//! filters in [`sevenz_filter`], as a [`SolidWalker`]: from the block's
//! start or from a chunk that resets the dictionary, the block's output
//! split into its files by the header's sizes, each file's CRC-32 checked
//! as it ends.
//!
//! sevenz-rust2's `BlockDecoder` can only begin at the start of a block, so
//! a block that restarts in the middle needs a chain of our own. This one
//! is small because only lzma-rust2's `Lzma2Reader::new` is used, which is
//! all a fresh decoder needs at a reset chunk: nothing from before it. A
//! filter after it needs its few bytes of state at the point, which the
//! point saves in its `window`.
//!
//! A BCJ2 block's LZMA2 stream is its MAIN stream (`sevenz_bcj2`): its
//! points are MAIN's, and BCJ2's other streams (RC, CALL, JUMP) are read on
//! from their starts, never freed until the block is, and read again on a
//! resume as far as the point says, which they must do as they did before.
//!
//! LZMA2's output reaches a point before the filter's does: the filter may
//! hold the last bytes before it back until it sees what follows. So with a
//! filter the packed bytes are checked, and the filter's state saved, when
//! LZMA2's output reaches the point, and the point is handed out when the
//! filter's output reaches it too.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use lzma_rust2::Lzma2Reader;

use lzma_rust2::LzmaReader;

use super::lzma2;
use super::sevenz_bcj2::{self, Bcj2};
use super::sevenz_filter::{self, Decoder};
use super::targz::{BUF, CodecKind, Event, Profile, StreamPoint, TarAt};
use super::{Item, Kind, SolidWalker, WrongChecksum};
use crate::fsutil;
use crate::journal::Resume;

/// The longest link target read. Paths do not run past this on any system
/// that has them, and the size comes from an archive nobody vouches for.
const LINK_MAX: u64 = 64 * 1024;

/// A file of the block, in the order its data comes.
#[derive(Clone)]
pub(super) struct File {
    pub item: Item,
    /// The CRC-32 the header records, if it records one.
    pub crc: Option<u32>,
}

/// Bytes of the archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub start: u64,
    pub len: u64,
}

/// An LZMA stream that feeds BCJ2: its packed bytes, what it decodes to,
/// and its coder's properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LzmaSide {
    pub span: Span,
    pub unpack: u64,
    pub props: u8,
    pub dict: u32,
}

/// The streams of a BCJ2 block besides MAIN, which is the block's LZMA2
/// stream (`Block::start` and `len`). Its restart points are MAIN's, and
/// offsets in MAIN are not offsets in the output: every target BCJ2 puts
/// back adds four bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bcj2Layout {
    /// What BCJ2 decodes to: the files' sizes added up.
    pub size: u64,
    /// What MAIN decodes to.
    pub main_output: u64,
    pub rc: Span,
    pub call: LzmaSide,
    pub jump: LzmaSide,
}

/// What the walk needs to know about a block.
#[derive(Clone)]
pub(super) struct Block {
    /// Where the LZMA2 stream begins in the archive, and its length.
    pub start: u64,
    pub len: u64,
    /// What the stream decodes to: the files' sizes added up.
    pub output: u64,
    /// The dictionary size the coder's property byte names.
    pub dict: u32,
    /// The filter LZMA2's output goes through, if any.
    pub filter: Option<sevenz_filter::Kind>,
    /// For a BCJ2 block, its other streams. `points` are then MAIN's.
    pub bcj2: Option<Bcj2Layout>,
    /// The stream's restart points, from [`lzma2::map`].
    pub points: Vec<lzma2::Point>,
    pub files: Vec<File>,
}

impl Block {
    /// What a walk from `from` (the start when `None`) would measure, as
    /// [`super::walk_scan`] measures a compressed tar, worked out from the
    /// header's sizes and the restart points alone: the output a 7z block
    /// decodes to is fixed by the header, and so is where every file of it
    /// begins. Points inside a link's target are passed over, as the walk
    /// reads a target whole. Packed bytes are counted from `from`, not from
    /// the archive's start.
    pub(super) fn profile(&self, from: Option<lzma2::Point>) -> Profile {
        let from = from.unwrap_or(lzma2::Point {
            packed: 0,
            output: 0,
        });
        let pad = |n: u64| n.next_multiple_of(4096) - n;
        let mut p = Profile::default();
        let (mut disk, mut last) = (0u64, 0u64);
        let mut take = |q: &lzma2::Point, disk: u64| {
            p.lead = p.lead.max(disk as i128 - (q.packed - from.packed) as i128);
            p.gap = p.gap.max(disk - last);
            last = disk;
        };
        let mut points = self
            .points
            .iter()
            .filter(|q| q.output > from.output)
            .peekable();
        let mut begins = 0u64;
        let mut links = 0u64;
        for f in &self.files {
            let (b, e) = (begins, begins + f.item.size);
            begins = e;
            // Done before the point: a walk from it starts with the file
            // the point is in, or with the first one that begins there.
            if b < from.output && e <= from.output {
                continue;
            }
            while points.next_if(|q| q.output < b).is_some() {}
            while let Some(q) = points.next_if(|q| q.output == b) {
                take(q, disk);
            }
            match f.item.kind {
                Kind::File => {
                    let mut at = b.max(from.output);
                    while let Some(q) = points.next_if(|q| q.output < e) {
                        disk += q.output - at;
                        at = q.output;
                        take(q, disk);
                    }
                    disk += e - at + pad(f.item.size);
                }
                // Made at the very end, at their target's size.
                _ => links += f.item.size + pad(f.item.size),
            }
        }
        p.gap = p.gap.max(disk - last);
        p.files = disk;
        p.links = links;
        p
    }
}

impl Block {
    /// What [`profile`](Self::profile) gives, for a BCJ2 block, as upper
    /// bounds worked out from the header alone: a point lies at an offset in
    /// MAIN, and its output is that plus the targets BCJ2 put back before
    /// it, which only decoding says exactly. Those are at least what they
    /// were at the point the walk starts from (`from`: MAIN's point and its
    /// output), and at most all of CALL and JUMP (`targets`). The files
    /// written up to a point are counted at the most they can be, and a gap
    /// from the least the point before can be to the most the next can be,
    /// so the space check never counts on more freeing than a walk would
    /// do. A point that could lie inside a link's target is left out of the
    /// gaps, as the walk passes such a point over.
    pub(super) fn profile_bound(&self, from: Option<(lzma2::Point, u64)>, targets: u64) -> Profile {
        let (start, from_out) = from.unwrap_or((
            lzma2::Point {
                packed: 0,
                output: 0,
            },
            0,
        ));
        let done = from_out.saturating_sub(start.output);
        let pad = |n: u64| n.next_multiple_of(4096) - n;
        // Each regular file's output range, and the targets of links.
        let mut spans = Vec::new();
        let mut inside_links = Vec::new();
        let (mut begins, mut links) = (0u64, 0u64);
        for f in &self.files {
            let (b, e) = (begins, begins + f.item.size);
            begins = e;
            // Done before the point the walk starts from, as for `profile`.
            if b < from_out && e <= from_out {
                continue;
            }
            match f.item.kind {
                Kind::File => spans.push((b, e, f.item.size)),
                _ => {
                    links += f.item.size + pad(f.item.size);
                    if e > b {
                        inside_links.push((b, e));
                    }
                }
            }
        }
        // What the files written up to output offset `o` take, counted from
        // where the walk starts.
        let disk = |o: u64| -> u64 {
            spans
                .iter()
                .map(|&(b, e, size)| {
                    let written = o.min(e).saturating_sub(b.max(from_out));
                    written + if o >= e { pad(size) } else { 0 }
                })
                .sum()
        };
        let total = self.output;
        let mut p = Profile {
            files: disk(total),
            links,
            ..Profile::default()
        };
        let mut prev_low = from_out;
        for q in self.points.iter().filter(|q| q.output > start.output) {
            let low = q.output.saturating_add(done).min(total);
            let high = q.output.saturating_add(targets).min(total).max(low);
            let consumed = q.packed - start.packed;
            p.lead = p.lead.max(disk(high) as i128 - consumed as i128);
            let maybe_passed = inside_links.iter().any(|&(b, e)| low < e && high > b);
            if !maybe_passed {
                p.gap = p.gap.max(disk(high).saturating_sub(disk(prev_low)));
                prev_low = low;
            }
        }
        p.gap = p.gap.max(p.files.saturating_sub(disk(prev_low)));
        p
    }
}

/// The file being handed out.
struct Open {
    index: usize,
    left: u64,
    crc: crc32fast::Hasher,
}

/// The packed bytes the decoder reads, with a CRC-32 of those read since
/// the last restart point. lzma-rust2 reads each chunk's header and data
/// exactly, with nothing read ahead, so when the output reaches a point
/// the decoder has read up to the point's byte and not past it.
struct Tally<R> {
    inner: R,
    /// Archive offset of the next byte read from `inner`.
    pos: u64,
    crc: crc32fast::Hasher,
    /// A byte read from `inner` and counted, that the decoder has yet to be
    /// given: see [`peek`](Self::peek).
    peeked: Option<u8>,
    /// The chunk headers in what was read.
    chunks: Chunks,
}

/// The LZMA2 chunk headers among the bytes a walk reads, followed as they
/// pass, so where each chunk starts is known from this read of the archive
/// and not only from the chunk map, which read it separately. A chunk's
/// data is passed over by the sizes in its header.
struct Chunks {
    /// Archive offset of the next chunk header.
    next: u64,
    /// Offset in the block's output where that chunk's output begins: the
    /// unpacked sizes of the chunks before it added up.
    next_out: u64,
    /// The bytes of that header read so far.
    header: [u8; 6],
    have: usize,
}

impl Chunks {
    fn feed(&mut self, at: u64, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let pos = at + i as u64;
            if self.have == 0 && pos < self.next {
                i += (self.next - pos).min((bytes.len() - i) as u64) as usize;
                continue;
            }
            self.header[self.have] = bytes[i];
            self.have += 1;
            i += 1;
            if let Some((data, output)) = self.sizes() {
                self.next += self.have as u64 + data;
                self.next_out += output;
                self.have = 0;
            }
        }
    }

    /// How long the chunk's data is in the archive, and how much output it
    /// decodes to, once its header is complete. A control byte LZMA2 does
    /// not define ends the header there: the decoder fails on it anyway.
    fn sizes(&self) -> Option<(u64, u64)> {
        let h = &self.header;
        let size = |k: usize| ((u64::from(h[k]) << 8) | u64::from(h[k + 1])) + 1;
        match (h[0], self.have) {
            (0x01 | 0x02, 3) => Some((size(1), size(1))),
            (0x80..=0xBF, 5) | (0xC0..=0xFF, 6) => {
                Some((size(3), (u64::from(h[0] & 0x1F) << 16) + size(1)))
            }
            (0x01 | 0x02 | 0x80..=0xFF, _) => None,
            _ => Some((0, 0)),
        }
    }

    /// Whether the byte at `at`, just read, is the control byte of a chunk
    /// header by this parse, and that chunk's output begins at `output`.
    fn header_begins(&self, at: u64, output: u64) -> bool {
        self.have == 1 && self.next == at && self.next_out == output
    }
}

impl<R: Read> Tally<R> {
    /// The next byte, read once: the decoder is handed this same byte by
    /// its next read, so what is checked here is what it decodes.
    fn peek(&mut self) -> io::Result<u8> {
        if let Some(b) = self.peeked {
            return Ok(b);
        }
        let mut b = [0u8];
        self.inner.read_exact(&mut b)?;
        self.crc.update(&b);
        self.chunks.feed(self.pos, &b);
        self.pos += 1;
        self.peeked = Some(b[0]);
        Ok(b[0])
    }
}

impl<R: Read> Read for Tally<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let (Some(b), Some(first)) = (self.peeked, buf.first_mut()) {
            *first = b;
            self.peeked = None;
            return Ok(1);
        }
        let n = self.inner.read(buf)?;
        self.crc.update(&buf[..n]);
        self.chunks.feed(self.pos, &buf[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

/// The packed bytes between a walk's restart points as one walk read them:
/// for each point it passed, the point's archive byte and the CRC-32 of the
/// packed bytes from the point before (or where the walk began) up to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Sums {
    /// The archive byte the walk began at.
    pub from: u64,
    pub ranges: Vec<(u64, u32)>,
}

/// The extracting walk read other packed bytes before a restart point than
/// the walk that checked the block did. What it decoded from them is in the
/// files written since the last point, so the point is not taken and the
/// archive is not freed up to it.
#[derive(Debug)]
pub struct ReadChanged;

impl std::fmt::Display for ReadChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the archive read differently while it was extracted than when it was checked a \
             moment before: the disk or the system's cache returned other bytes. Nothing more \
             was released. Check the drive, then run the same command again",
        )
    }
}

impl std::error::Error for ReadChanged {}

/// The block decodes to less or more than its files hold: its data is
/// damaged, as a failed checksum says.
#[derive(Debug)]
pub struct WrongLength(&'static str);

impl std::fmt::Display for WrongLength {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for WrongLength {}

/// What a walk measures as it goes, as `walk_scan` counts it for a
/// compressed tar but with packed bytes counted from `began`, where the walk
/// started and the first punch would start: the files in 4 KiB blocks, the
/// links at their targets' size, and at every point it hands out, how far
/// the files run ahead of the packed bytes before it.
struct Meter {
    began: u64,
    p: Profile,
    out: u64,
    last: u64,
}

impl Meter {
    fn new(began: u64) -> Self {
        Self {
            began,
            p: Profile::default(),
            out: 0,
            last: 0,
        }
    }

    fn point(&mut self, byte: u64) {
        let consumed = byte.saturating_sub(self.began);
        self.p.lead = self.p.lead.max(self.out as i128 - consumed as i128);
        self.p.gap = self.p.gap.max(self.out - self.last);
        self.last = self.out;
    }

    fn finish(&self) -> Profile {
        let mut p = self.p.clone();
        p.gap = p.gap.max(self.out - self.last);
        p.files = self.out;
        p
    }
}

pub(super) struct Walker<R: Read> {
    decoder: Lzma2Reader<io::Take<Tally<R>>>,
    /// Where the walk began in the archive, and what it read up to each
    /// point it passed.
    sums: Sums,
    /// What the checking walk read: before each point is taken, the packed
    /// bytes up to it must be the same. Both walks pass the same points in
    /// the same order, so the next one to compare is at `expected`.
    expect: Option<Vec<(u64, u32)>>,
    expected: usize,
    /// Where a walk that expects nothing leaves what it read once it ends.
    store: Option<Arc<Mutex<Option<Sums>>>>,
    block: Block,
    /// Offset in the block's output where each file begins.
    starts: Vec<u64>,
    buf: Vec<u8>,
    /// Offset in the block's output of the next byte.
    out: u64,
    next_file: usize,
    /// A file a resumed run continues: how much of it is written and the
    /// CRC-32 of that, used when the file is started.
    resumed: Option<(u64, u32)>,
    open: Option<Open>,
    next_point: usize,
    /// The point the last `Point` event stood for, and the filter's state
    /// there (empty without a filter).
    at: Option<lzma2::Point>,
    state: Vec<u8>,
    ended: bool,
    filter: Option<Filter>,
    bcj2: Option<Bcj2Source<R>>,
    /// What the walk measures, and where it leaves that once it ends.
    meter: Option<(Meter, Arc<OnceLock<Profile>>)>,
}

/// A side stream of a BCJ2 block as BCJ2 reads it: how much of it, with a
/// CRC-32 of all of that and of what was read since the last point.
struct Counted<R> {
    inner: R,
    pos: u64,
    all: crc32fast::Hasher,
    since: crc32fast::Hasher,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        self.all.update(&buf[..n]);
        self.since.update(&buf[..n]);
        Ok(n)
    }
}

impl<R> Counted<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            pos: 0,
            all: crc32fast::Hasher::new(),
            since: crc32fast::Hasher::new(),
        }
    }

    /// Where it stands, and the CRC-32 of everything read: what a point
    /// saves, and what a resumed walk reads again and checks.
    fn mark(&self) -> (u64, u32) {
        (self.pos, self.all.clone().finalize())
    }
}

/// A BCJ2 block's decoder and its streams other than MAIN, which the walk's
/// LZMA2 decoder reads.
struct Bcj2Source<R: Read> {
    layout: Bcj2Layout,
    decoder: Bcj2,
    rc: Counted<io::Take<R>>,
    call: Counted<LzmaReader<io::Take<R>>>,
    jump: Counted<LzmaReader<io::Take<R>>>,
    /// Offset in MAIN of the next byte decoded.
    fed: u64,
    /// The next of the block's points (in MAIN) MAIN has to reach.
    next: usize,
    /// Points MAIN has reached, checked there, each with the output offset
    /// BCJ2 had reached and the state to save, waiting for the walk's
    /// output to reach them.
    reached: VecDeque<(lzma2::Point, u64, Vec<u8>)>,
    /// Output made and not yet handed out, from `taken` on.
    out: Vec<u8>,
    taken: usize,
    /// Output offset of `out[taken]`, and of the end of `out`.
    handed: u64,
    made: u64,
    input: Vec<u8>,
    ended: bool,
}

/// The first byte of a BCJ2 point's `window`.
const BCJ2_TAG: u8 = 0xB2;
const BCJ2_WINDOW: usize = 1 + 8 + 8 + sevenz_bcj2::STATE_LEN + 3 * 12;

/// A BCJ2 point's `window`: where it lies in MAIN and in the output, the
/// decoder's state, and where RC, CALL and JUMP stand with the CRC-32 of
/// what was read of each.
struct Bcj2Point {
    main: u64,
    output: u64,
    state: Vec<u8>,
    sides: [(u64, u32); 3],
}

impl Bcj2Point {
    fn encode(&self) -> Vec<u8> {
        let mut w = Vec::with_capacity(BCJ2_WINDOW);
        w.push(BCJ2_TAG);
        w.extend_from_slice(&self.main.to_le_bytes());
        w.extend_from_slice(&self.output.to_le_bytes());
        w.extend_from_slice(&self.state);
        for (pos, crc) in self.sides {
            w.extend_from_slice(&pos.to_le_bytes());
            w.extend_from_slice(&crc.to_le_bytes());
        }
        w
    }

    fn decode(w: &[u8]) -> Option<Self> {
        if w.len() != BCJ2_WINDOW || w[0] != BCJ2_TAG {
            return None;
        }
        let u64_at = |i: usize| u64::from_le_bytes(w[i..i + 8].try_into().expect("8 bytes"));
        let sides_at = 17 + sevenz_bcj2::STATE_LEN;
        let side = |k: usize| {
            let i = sides_at + 12 * k;
            (
                u64_at(i),
                u32::from_le_bytes(w[i + 8..i + 12].try_into().expect("4 bytes")),
            )
        };
        Some(Self {
            main: u64_at(1),
            output: u64_at(9),
            state: w[17..sides_at].to_vec(),
            sides: [side(0), side(1), side(2)],
        })
    }
}

/// RC, CALL and JUMP, as a BCJ2 block's decoder reads them.
type Sides<R> = (
    Counted<io::Take<R>>,
    Counted<LzmaReader<io::Take<R>>>,
    Counted<LzmaReader<io::Take<R>>>,
);

/// Opens a BCJ2 block's side streams from their starts and, for a resumed
/// walk, reads each as far as the point says, checking it reads as it did.
fn open_sides<R: Read + Seek>(
    sides: [R; 3],
    layout: &Bcj2Layout,
    point: Option<&Bcj2Point>,
) -> Result<Sides<R>> {
    let [mut rc, call, jump] = sides;
    rc.seek(SeekFrom::Start(layout.rc.start))
        .context("reading the 7z block")?;
    let mut rc = Counted::new(rc.take(layout.rc.len));
    // A resumed walk reads these streams a second time: one that no longer
    // decodes as far as the point says has changed since.
    let changed = |e: anyhow::Error| match point {
        Some(_) => anyhow::Error::new(ReadChanged),
        None => e,
    };
    let lzma = |mut r: R, side: &LzmaSide| -> Result<Counted<LzmaReader<io::Take<R>>>> {
        r.seek(SeekFrom::Start(side.span.start))
            .context("reading the 7z block")?;
        // An LZMA stream reaches back no further than it reaches forward.
        let dict = side
            .dict
            .min(u32::try_from(side.unpack.max(4096)).unwrap_or(u32::MAX));
        let reader =
            LzmaReader::new_with_props(r.take(side.span.len), side.unpack, side.props, dict, None)
                .context("decoding a 7z block")?;
        Ok(Counted::new(reader))
    };
    let mut call = lzma(call, &layout.call).map_err(changed)?;
    let mut jump = lzma(jump, &layout.jump).map_err(changed)?;
    if let Some(p) = point {
        let skip = |r: &mut dyn Read, n: u64| -> Result<()> {
            match io::copy(&mut r.take(n), &mut io::sink()) {
                Ok(copied) if copied == n => Ok(()),
                _ => Err(anyhow::Error::new(ReadChanged)),
            }
        };
        skip(&mut rc, p.sides[0].0)?;
        skip(&mut call, p.sides[1].0)?;
        skip(&mut jump, p.sides[2].0)?;
        if [rc.mark(), call.mark(), jump.mark()] != p.sides {
            return Err(anyhow::Error::new(ReadChanged));
        }
        rc.since = crc32fast::Hasher::new();
        call.since = crc32fast::Hasher::new();
        jump.since = crc32fast::Hasher::new();
    }
    Ok((rc, call, jump))
}

/// A block's filter, and where the LZMA2 output it is given stands.
struct Filter {
    decoder: Decoder,
    /// Offset in the block of the next byte LZMA2 hands the filter.
    fed: u64,
    /// The next of the block's points LZMA2's output has to reach.
    next: usize,
    /// Points LZMA2's output has reached, checked there, with the filter's
    /// state at each, waiting for the filter's output to reach them.
    reached: VecDeque<(lzma2::Point, Vec<u8>)>,
    input: Vec<u8>,
}

/// Checks that `decoder` stands exactly at the point `p` of the block that
/// starts at `start`, before anything past it is read, and records the
/// packed bytes read since the last point in `sums`, held to `expect` if an
/// earlier walk said what they were.
fn reach<R: Read>(
    decoder: &mut Lzma2Reader<io::Take<Tally<R>>>,
    start: u64,
    p: lzma2::Point,
    sums: &mut Sums,
    expect: Option<&[(u64, u32)]>,
    expected: &mut usize,
) -> Result<()> {
    let at = start + p.packed;
    let tally = decoder.inner_mut().get_mut();
    if tally.pos != at {
        bail!(
            "the 7z block's decoder stopped at byte {} of the archive, not at the restart \
             point at byte {at}",
            tally.pos
        );
    }
    let sum = std::mem::take(&mut tally.crc).finalize();
    if let Some(ranges) = expect {
        if ranges.get(*expected) != Some(&(at, sum)) {
            return Err(anyhow::Error::new(ReadChanged));
        }
        *expected += 1;
    }
    // The chunk map says a chunk that resets the dictionary starts
    // here, but it read the archive separately. The decoder's own read
    // has to agree, or a resume from here would not decode.
    // It also has to be where a chunk starts by the walk's own parse of
    // the headers, in the archive and in the output: a byte inside a
    // stored chunk's data can be 0x01, and the decoder reads an LZMA
    // chunk whole before it hands out any of its output, so a map one
    // byte short in the output still finds the packed position right.
    // The walk's own output is at the point already.
    let control = tally.peek().context("reading the 7z block")?;
    if !tally.chunks.header_begins(at, p.output) || !(control == 0x01 || control >= 0xE0) {
        return Err(anyhow::Error::new(ReadChanged));
    }
    sums.ranges.push((at, sum));
    Ok(())
}

impl<R: Read + Seek> Walker<R> {
    /// Decodes `block` from its start, or from the point `from` names. A
    /// resume point that does not match the block is refused before
    /// anything is read.
    #[cfg(test)]
    pub(super) fn new(reader: R, block: Block, from: Option<&Resume>) -> Result<Self> {
        Self::with_sides(reader, None, block, from)
    }

    /// [`new`](Self::new) for any block, a BCJ2 one included, whose CALL,
    /// JUMP and RC streams `sides` reads: a reader each, as they are read
    /// side by side.
    pub(super) fn with_sides(
        mut reader: R,
        sides: Option<[R; 3]>,
        block: Block,
        from: Option<&Resume>,
    ) -> Result<Self> {
        let mut starts = Vec::with_capacity(block.files.len());
        let mut total = 0u64;
        for f in &block.files {
            starts.push(total);
            total = total
                .checked_add(f.item.size)
                .ok_or_else(|| anyhow!("this 7z archive's header is inconsistent"))?;
        }
        if total != block.output {
            bail!("this 7z archive's header is inconsistent");
        }

        let (mut packed, mut out, mut next_file) = (0, 0, 0);
        // Where the walk begins in the LZMA2 stream's output: the block's
        // output for any block but BCJ2's, whose LZMA2 stream is MAIN.
        let mut main = 0;
        let mut resumed = None;
        let bcj2_point = match (from, &block.bcj2) {
            (Some(r), Some(_)) => {
                let p = Bcj2Point::decode(&point_of(r)?.window).ok_or_else(mismatch)?;
                if p.output != point_of(r)?.tar_pos {
                    return Err(mismatch());
                }
                Some(p)
            }
            _ => None,
        };
        if let Some(r) = from {
            let s = point_of(r)?;
            main = bcj2_point.as_ref().map_or(s.tar_pos, |p| p.main);
            packed = (r.bit / 8).checked_sub(block.start).ok_or_else(mismatch)?;
            if r.bit % 8 != 0
                || !block
                    .points
                    .iter()
                    .any(|p| p.packed == packed && p.output == main)
            {
                return Err(mismatch());
            }
            out = s.tar_pos;
            next_file = first_left(block.files.iter().map(|f| &f.item), r)?;
            if matches!(s.at, TarAt::File { .. }) {
                resumed = Some((r.written, r.crc));
            }
        }
        let next_point = block.points.partition_point(|p| p.output <= main);
        let window = match from {
            Some(r) => &point_of(r)?.window[..],
            None => &[],
        };
        let bcj2 = match (&block.bcj2, sides) {
            (None, _) => None,
            (Some(_), None) => bail!("a BCJ2 block is walked with its other streams"),
            (Some(layout), Some(sides)) => {
                if block.filter.is_some() || layout.size != block.output {
                    bail!("this 7z archive's header is inconsistent");
                }
                let (rc, call, jump) = open_sides(sides, layout, bcj2_point.as_ref())?;
                let mut rc = rc;
                let decoder = match &bcj2_point {
                    Some(p) => {
                        let d = Bcj2::resume(&p.state).map_err(|_| mismatch())?;
                        if d.ip() != p.output as u32 {
                            return Err(mismatch());
                        }
                        d
                    }
                    None => Bcj2::new(&mut rc).context("decoding a 7z block")?,
                };
                Some(Bcj2Source {
                    layout: layout.clone(),
                    decoder,
                    rc,
                    call,
                    jump,
                    fed: main,
                    next: next_point,
                    reached: VecDeque::new(),
                    out: Vec::new(),
                    taken: 0,
                    handed: out,
                    made: out,
                    input: vec![0; BUF],
                    ended: false,
                })
            }
        };
        let filter = match block.filter {
            None if !window.is_empty() && bcj2.is_none() => return Err(mismatch()),
            None => None,
            Some(kind) => Some(Filter {
                decoder: match from {
                    Some(_) => Decoder::resume(kind, out, window).map_err(|_| mismatch())?,
                    None => Decoder::new(kind),
                },
                fed: out,
                next: next_point,
                reached: VecDeque::new(),
                input: vec![0; BUF],
            }),
        };

        let began = block
            .start
            .checked_add(packed)
            .ok_or_else(|| anyhow!("this 7z archive's header is inconsistent"))?;
        reader
            .seek(SeekFrom::Start(began))
            .context("reading the 7z block")?;
        let tally = Tally {
            inner: reader,
            pos: began,
            crc: crc32fast::Hasher::new(),
            peeked: None,
            // A walk begins at a chunk header: the block's start, or a
            // resume point, which the decoder then requires to reset the
            // dictionary.
            chunks: Chunks {
                next: began,
                next_out: main,
                header: [0; 6],
                have: 0,
            },
        };
        let decoder = Lzma2Reader::new(tally.take(block.len - packed), block.dict, None);
        Ok(Self {
            decoder,
            sums: Sums {
                from: began,
                ranges: Vec::new(),
            },
            expect: None,
            expected: 0,
            store: None,
            block,
            starts,
            buf: vec![0; BUF],
            out,
            next_file,
            resumed,
            open: None,
            next_point,
            at: None,
            state: Vec::new(),
            ended: false,
            filter,
            bcj2,
            meter: None,
        })
    }

    /// A walk that leaves what it read in `store` once it reaches the end,
    /// for a later walk from the same place to be checked against.
    pub(super) fn recording(mut self, store: Arc<Mutex<Option<Sums>>>) -> Self {
        self.store = Some(store);
        self
    }

    /// A walk that measures the profile of what it walks, with packed bytes
    /// counted from `began`, and leaves it in `sink` once it reaches the
    /// end: see [`Meter`].
    pub(super) fn measuring(mut self, sink: Arc<OnceLock<Profile>>, began: u64) -> Self {
        self.meter = Some((Meter::new(began), sink));
        self
    }

    /// A walk that refuses a restart point unless the packed bytes up to it
    /// are the ones `ranges`, from an earlier walk, says.
    pub(super) fn expecting(mut self, ranges: Vec<(u64, u32)>) -> Self {
        self.expect = Some(ranges);
        self
    }

    /// Whether a restart point lies exactly here, and if so, takes it.
    fn point_here(&mut self) -> Result<bool> {
        // A BCJ2 point is where the output reached when MAIN reached it.
        if let Some(b) = &mut self.bcj2 {
            match b.reached.front() {
                Some((_, output, _)) if *output == self.out => {
                    let (p, _, state) = b.reached.pop_front().expect("checked above");
                    self.at = Some(p);
                    self.state = state;
                    return Ok(true);
                }
                _ => return Ok(false),
            }
        }
        while self
            .block
            .points
            .get(self.next_point)
            .is_some_and(|p| p.output < self.out)
        {
            self.next_point += 1;
        }
        let p = match self.block.points.get(self.next_point) {
            Some(p) if p.output == self.out => *p,
            _ => return Ok(false),
        };
        match &mut self.filter {
            // Points inside a link's target are reached and passed over.
            Some(f) => {
                while f.reached.front().is_some_and(|(q, _)| q.output < p.output) {
                    f.reached.pop_front();
                }
                match f.reached.pop_front() {
                    Some((q, state)) if q == p => self.state = state,
                    _ => bail!(
                        "the 7z block's filter reached a restart point its LZMA2 data did not"
                    ),
                }
            }
            None => reach(
                &mut self.decoder,
                self.block.start,
                p,
                &mut self.sums,
                self.expect.as_deref(),
                &mut self.expected,
            )?,
        }
        self.at = Some(p);
        self.next_point += 1;
        Ok(true)
    }

    /// The block's next bytes of output, as many as fit in `buf` and are
    /// ready: LZMA2's, through the filter if the block has one. Zero once
    /// the block ends.
    fn read_out(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.bcj2.is_some() {
            return self.read_bcj2(buf);
        }
        let Some(f) = self.filter.as_mut() else {
            return self.decoder.read(buf).context("decoding a 7z block");
        };
        loop {
            let n = f.decoder.take(buf);
            if n > 0 || buf.is_empty() || f.decoder.ended() {
                return Ok(n);
            }
            // LZMA2's output stops at each point, to be checked there.
            let want = match self.block.points.get(f.next) {
                Some(p) => clamp(p.output - f.fed).min(f.input.len()),
                None => f.input.len(),
            };
            let got = self
                .decoder
                .read(&mut f.input[..want])
                .context("decoding a 7z block")?;
            if got == 0 {
                f.decoder.finish();
                continue;
            }
            f.fed += got as u64;
            f.decoder.feed(&f.input[..got]);
            while let Some(&p) = self.block.points.get(f.next).filter(|p| p.output <= f.fed) {
                f.next += 1;
                if p.output < f.fed {
                    continue;
                }
                reach(
                    &mut self.decoder,
                    self.block.start,
                    p,
                    &mut self.sums,
                    self.expect.as_deref(),
                    &mut self.expected,
                )?;
                // A run resumed here starts its filter from this state, so
                // that one has to go on exactly as this one does, or the
                // point is not taken.
                let state = f.decoder.state();
                let resumed = Decoder::resume(f.decoder.kind(), p.output, &state)?;
                if !f.decoder.continues(&resumed) {
                    bail!(
                        "the state of the 7z block's filter at byte {} of its output could \
                         not be saved",
                        p.output
                    );
                }
                f.reached.push_back((p, state));
            }
        }
    }

    /// [`read_out`](Self::read_out) for a BCJ2 block: never past the next
    /// point MAIN has reached, so the walk can stop there.
    fn read_bcj2(&mut self, buf: &mut [u8]) -> Result<usize> {
        let b = self.bcj2.as_mut().expect("a BCJ2 block");
        loop {
            // Points the walk read past without stopping: inside a link's
            // target.
            while b.reached.front().is_some_and(|(_, o, _)| *o <= b.handed) {
                b.reached.pop_front();
            }
            let ready = b.out.len() - b.taken;
            let cap = b
                .reached
                .front()
                .map_or(usize::MAX, |(_, o, _)| clamp(o - b.handed));
            let n = buf.len().min(ready).min(cap);
            if n > 0 || buf.is_empty() {
                buf[..n].copy_from_slice(&b.out[b.taken..b.taken + n]);
                b.taken += n;
                b.handed += n as u64;
                return Ok(n);
            }
            if b.ended {
                return Ok(0);
            }
            b.out.drain(..b.taken);
            b.taken = 0;
            let want = match self.block.points.get(b.next) {
                Some(p) => clamp(p.output - b.fed).min(b.input.len()),
                None => b.input.len(),
            };
            let got = self
                .decoder
                .read(&mut b.input[..want])
                .context("decoding a 7z block")?;
            if got == 0 {
                // MAIN is over: so must the output be, and CALL and JUMP,
                // and the range coder must end where its encoder left it.
                if b.made != b.layout.size {
                    return Err(WrongLength("the 7z block ends before its files do").into());
                }
                if !b.decoder.ended_cleanly()
                    || b.fed != b.layout.main_output
                    || b.rc.pos != b.layout.rc.len
                    || b.call.pos != b.layout.call.unpack
                    || b.jump.pos != b.layout.jump.unpack
                {
                    return Err(anyhow!("the BCJ2 data is damaged")).context("decoding a 7z block");
                }
                b.ended = true;
                continue;
            }
            for &byte in &b.input[..got] {
                b.decoder
                    .byte(byte, &mut b.rc, &mut b.call, &mut b.jump, &mut b.out)
                    .context("decoding a 7z block")?;
            }
            b.made = b.handed + b.out.len() as u64;
            if b.made > b.layout.size {
                return Err(WrongLength("the 7z block holds more than its files").into());
            }
            b.fed += got as u64;
            while let Some(&p) = self.block.points.get(b.next).filter(|p| p.output <= b.fed) {
                b.next += 1;
                if p.output < b.fed {
                    continue;
                }
                // What was read of the other streams since the last point
                // is held to the checking walk with MAIN's packed bytes.
                let tally = self.decoder.inner_mut().get_mut();
                for side in [
                    std::mem::take(&mut b.rc.since),
                    std::mem::take(&mut b.call.since),
                    std::mem::take(&mut b.jump.since),
                ] {
                    tally.crc.update(&side.finalize().to_le_bytes());
                }
                reach(
                    &mut self.decoder,
                    self.block.start,
                    p,
                    &mut self.sums,
                    self.expect.as_deref(),
                    &mut self.expected,
                )?;
                let point = Bcj2Point {
                    main: p.output,
                    output: b.made,
                    state: b.decoder.state(),
                    sides: [b.rc.mark(), b.call.mark(), b.jump.mark()],
                };
                b.reached.push_back((p, b.made, point.encode()));
            }
        }
    }

    /// Exactly `buf.len()` bytes of the block's output.
    fn read_exact_out(&mut self, buf: &mut [u8]) -> Result<()> {
        if self.filter.is_none() && self.bcj2.is_none() {
            return self.decoder.read_exact(buf).context("decoding a 7z block");
        }
        let mut got = 0;
        while got < buf.len() {
            match self.read_out(&mut buf[got..])? {
                0 => {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof))
                        .context("decoding a 7z block");
                }
                n => got += n,
            }
        }
        Ok(())
    }

    pub(super) fn next(&mut self, max: usize) -> Result<Event<'_>> {
        if let Some(open) = &self.open {
            if open.left == 0 {
                let open = self.open.take().expect("checked above");
                let file = &self.block.files[open.index];
                if file.crc.is_some_and(|crc| crc != open.crc.finalize()) {
                    return Err(anyhow::Error::new(WrongChecksum))
                        .with_context(|| format!("checking '{}'", file.item.path.display()));
                }
                if let Some((m, _)) = &mut self.meter {
                    m.out += file.item.size.next_multiple_of(4096) - file.item.size;
                }
                return Ok(Event::FileEnd);
            }
            if self.point_here()? {
                self.meter_point();
                return Ok(Event::Point);
            }
            let open = self.open.as_mut().expect("checked above");
            let mut n = max.min(self.buf.len()).min(clamp(open.left));
            if let Some(p) = self.block.points.get(self.next_point)
                && self.bcj2.is_none()
            {
                n = n.min(clamp(p.output - self.out));
            }
            let mut buf = std::mem::take(&mut self.buf);
            let read = self.read_out(&mut buf[..n.max(1)]);
            self.buf = buf;
            let n = read?;
            let open = self.open.as_mut().expect("checked above");
            if n == 0 {
                return Err(WrongLength("the 7z block ends before its files do").into());
            }
            open.crc.update(&self.buf[..n]);
            open.left -= n as u64;
            self.out += n as u64;
            if let Some((m, _)) = &mut self.meter {
                m.out += n as u64;
            }
            return Ok(Event::Data(&self.buf[..n]));
        }

        if self.next_file == self.block.files.len() {
            if !self.ended {
                let mut more = [0u8; 1];
                if self.read_out(&mut more)? != 0 {
                    return Err(WrongLength("the 7z block holds more than its files").into());
                }
                self.ended = true;
                if let Some(store) = &self.store {
                    *store.lock().unwrap_or_else(|e| e.into_inner()) = Some(self.sums.clone());
                }
                if let Some((m, sink)) = &self.meter {
                    // Only the first walk to the end sets it; a later one
                    // from the same place measures the same.
                    let _ = sink.set(m.finish());
                }
            }
            return Ok(Event::End);
        }
        if self.point_here()? {
            self.meter_point();
            return Ok(Event::Point);
        }
        let index = self.next_file;
        self.next_file += 1;
        let item = self.block.files[index].item.clone();
        match item.kind {
            Kind::File => {
                let (done, crc) = self.resumed.take().unwrap_or((0, 0));
                self.open = Some(Open {
                    index,
                    left: item.size - done,
                    crc: crc32fast::Hasher::new_with_initial(crc),
                });
                Ok(Event::Entry {
                    item,
                    link: None,
                    done,
                })
            }
            Kind::Symlink => {
                if item.size > LINK_MAX {
                    bail!(
                        "the link '{}' has a target of {} bytes, which is too long",
                        item.path.display(),
                        item.size
                    );
                }
                let mut target = vec![0; item.size as usize];
                self.read_exact_out(&mut target)?;
                self.out += item.size;
                if let Some((m, _)) = &mut self.meter {
                    m.p.links += item.size.next_multiple_of(4096);
                }
                let crc = self.block.files[index].crc;
                if crc.is_some_and(|crc| crc != crc32fast::hash(&target)) {
                    return Err(anyhow::Error::new(WrongChecksum))
                        .with_context(|| format!("checking '{}'", item.path.display()));
                }
                Ok(Event::Entry {
                    item,
                    link: Some(target),
                    done: 0,
                })
            }
            Kind::Dir | Kind::HardLink(_) => {
                if item.size != 0 {
                    bail!("this 7z archive's header is inconsistent");
                }
                Ok(Event::Entry {
                    item,
                    link: None,
                    done: 0,
                })
            }
        }
    }

    /// Counts the point just taken in what the walk measures.
    fn meter_point(&mut self) {
        let byte = self.point_byte();
        if let (Some((m, _)), Some(byte)) = (&mut self.meter, byte) {
            m.point(byte);
        }
    }

    /// The resume point at the `Point` event just returned. Its `unit` is
    /// left for the engine to fill in.
    pub(super) fn point(&self) -> Result<Resume> {
        let p = self
            .at
            .ok_or_else(|| anyhow!("the 7z block cannot be resumed here"))?;
        let (written, crc, at) = match &self.open {
            Some(open) => {
                let item = &self.block.files[open.index].item;
                let data_start = self.starts[open.index];
                (
                    self.out - data_start,
                    open.crc.clone().finalize(),
                    TarAt::File {
                        path: item.path.clone(),
                        size: item.size,
                        mode: item.mode,
                        mtime: item.mtime.and_then(fsutil::epoch_secs),
                        // A resume takes the file from the 7z header.
                        mtime_nanos: 0,
                        data_start,
                    },
                )
            }
            None => (0, 0, TarAt::Boundary),
        };
        let bit = self
            .block
            .start
            .checked_add(p.packed)
            .and_then(|byte| byte.checked_mul(8))
            .ok_or_else(|| anyhow!("the 7z block lies past the end of any file"))?;
        Ok(Resume {
            member: None,
            unit: 0,
            written,
            bit,
            crc,
            stream: Some(Box::new(StreamPoint {
                kind: CodecKind::SevenZ,
                member_start: false,
                member_crc: 0,
                member_len: 0,
                window: self.state.clone(),
                block: 0,
                level: None,
                combined_crc: None,
                tar_pos: self.out,
                at,
                inside: None,
                rar: None,
            })),
        })
    }

    pub(super) fn point_byte(&self) -> Option<u64> {
        self.at.map(|p| self.block.start + p.packed)
    }
}

/// The 7z part of a resume point, refused if the point is any other
/// codec's.
pub(super) fn point_of(r: &Resume) -> Result<&StreamPoint> {
    r.stream
        .as_deref()
        .filter(|s| s.kind == CodecKind::SevenZ)
        .ok_or_else(|| anyhow!("the journal's resume point does not belong to a 7z block"))
}

fn mismatch() -> anyhow::Error {
    anyhow!("the journal's resume point does not match the 7z block")
}

/// Which of a block's files, `items` in the order their data comes, a walk
/// from `r` hands out first: the file the point lies inside, or the first
/// one that begins exactly at it. The files before it are done, and the
/// point claims them. Anything else about the point that does not agree
/// with these files refuses it.
pub(super) fn first_left<'a>(
    items: impl IntoIterator<Item = &'a Item>,
    r: &Resume,
) -> Result<usize> {
    let s = point_of(r)?;
    let out = s.tar_pos;
    let mut begins = 0u64;
    for (i, item) in items.into_iter().enumerate() {
        match &s.at {
            TarAt::Boundary if r.written == 0 && begins == out => return Ok(i),
            TarAt::File {
                path,
                size,
                data_start,
                ..
            } if begins == *data_start
                && item.path == *path
                && item.size == *size
                && item.kind == Kind::File =>
            {
                if out.checked_sub(*data_start) != Some(r.written) || r.written >= *size {
                    return Err(mismatch());
                }
                return Ok(i);
            }
            _ => {}
        }
        begins = begins.checked_add(item.size).ok_or_else(mismatch)?;
    }
    Err(mismatch())
}

/// What a walk measures to its end, as `walk_scan` counts it for a
/// compressed tar but with packed bytes counted from `began`, where the
/// walk started and the first punch would start, as a checking walk's
/// [`Meter`] measures it: for tests to check [`Block::profile`] and
/// [`Block::profile_bound`] against.
#[cfg(test)]
pub(super) fn profile_of(w: &mut dyn SolidWalker, began: u64) -> Result<Profile> {
    let mut m = Meter::new(began);
    let mut size = 0u64;
    loop {
        match w.next(BUF)? {
            Event::Entry { item, .. } if item.kind == Kind::File => size = item.size,
            Event::Entry { item, .. } => m.p.links += item.size.next_multiple_of(4096),
            Event::Data(d) => m.out += d.len() as u64,
            Event::FileEnd => m.out += size.next_multiple_of(4096) - size,
            Event::Point => {
                let byte = w
                    .point_byte()
                    .ok_or_else(|| anyhow!("the 7z block's walk stopped outside a point"))?;
                m.point(byte);
            }
            Event::End => return Ok(m.finish()),
        }
    }
}

/// [`profile_of`] as the tests compare it.
#[cfg(test)]
pub(super) fn measure<R: Read + Seek>(w: &mut Walker<R>, began: u64) -> (u64, u64, i128, u64) {
    profile_of(w, began).unwrap().key()
}

/// Where in a block's LZMA2 stream the resume point `r` lies: its output
/// offset, or for a BCJ2 block (`bcj2`), the offset in MAIN its `window`
/// records. `None` if a BCJ2 point's window does not read as one.
pub(super) fn lzma2_offset(r: &Resume, bcj2: bool) -> Option<u64> {
    let s = point_of(r).ok()?;
    if !bcj2 {
        return Some(s.tar_pos);
    }
    let p = Bcj2Point::decode(&s.window)?;
    (p.output == s.tar_pos && Bcj2::resume(&p.state).is_ok()).then_some(p.main)
}

#[cfg(test)]
impl Profile {
    pub(super) fn key(&self) -> (u64, u64, i128, u64) {
        (self.files, self.links, self.lead, self.gap)
    }
}

fn clamp(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

impl<R: Read + Seek> SolidWalker for Walker<R> {
    fn next(&mut self, max: usize) -> Result<Event<'_>> {
        self.next(max)
    }

    fn point(&self) -> Result<Resume> {
        self.point()
    }

    fn point_byte(&self) -> Option<u64> {
        self.point_byte()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::PathBuf;

    use super::*;

    /// An uncompressed chunk; `reset` makes it a restart point.
    fn stored(reset: bool, data: &[u8]) -> Vec<u8> {
        let mut chunk = vec![if reset { 0x01 } else { 0x02 }];
        chunk.extend(((data.len() - 1) as u16).to_be_bytes());
        chunk.extend(data);
        chunk
    }

    fn item(name: &str, size: usize, kind: Kind) -> File {
        File {
            item: Item {
                path: PathBuf::from(name),
                size: size as u64,
                kind,
                mode: None,
                mtime: None,
            },
            crc: None,
        }
    }

    /// A block of stored chunks cut at `cuts`, each a dictionary reset, that
    /// holds a file, a link and a file.
    fn sample() -> (Vec<u8>, Vec<u8>, Block) {
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let cuts = [0, 400, 1005, 1100, 1900, 3000];
        let mut stream = Vec::new();
        let mut points = Vec::new();
        for w in cuts.windows(2) {
            if w[0] > 0 {
                points.push(lzma2::Point {
                    packed: stream.len() as u64,
                    output: w[0] as u64,
                });
            }
            stream.extend(stored(true, &data[w[0]..w[1]]));
        }
        stream.push(0x00);
        let mut files = vec![
            item("a", 1000, Kind::File),
            item("link", 10, Kind::Symlink),
            item("b", 1990, Kind::File),
        ];
        files[0].crc = Some(crc32fast::hash(&data[..1000]));
        files[1].crc = Some(crc32fast::hash(&data[1000..1010]));
        files[2].crc = Some(crc32fast::hash(&data[1010..]));
        let mut padded = vec![0xAA; 7];
        padded.extend(&stream);
        let block = Block {
            start: 7,
            len: stream.len() as u64,
            output: 3000,
            dict: 4096,
            filter: None,
            bcj2: None,
            points,
            files,
        };
        (padded, data, block)
    }

    /// Everything the walk says: file bytes, links and the resume points.
    fn run<R: Read + Seek>(walker: &mut Walker<R>) -> Result<(Vec<u8>, Vec<Resume>)> {
        let (mut bytes, mut points) = (Vec::new(), Vec::new());
        loop {
            match walker.next(333)? {
                Event::Data(d) => bytes.extend(d),
                Event::Entry {
                    link: Some(target), ..
                } => bytes.extend(target),
                Event::Point => points.push(walker.point()?),
                Event::End => return Ok((bytes, points)),
                Event::Entry { .. } | Event::FileEnd => {}
            }
        }
    }

    #[test]
    fn splits_files_and_links_and_resumes_at_each_point() {
        let (file, data, block) = sample();
        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        let (bytes, points) = run(&mut walker).unwrap();
        assert_eq!(bytes, data);
        // The cut at 1005 lies inside the link's target and is passed over.
        assert_eq!(points.len(), 3);
        let at: Vec<u64> = points.iter().map(|p| p.written).collect();
        assert_eq!(at, [400, 90, 890]);
        assert_eq!(points[0].crc, crc32fast::hash(&data[..400]));

        for p in &points {
            let from = p.stream.as_ref().unwrap().tar_pos as usize;
            let (_, _, block) = sample();
            let mut walker = Walker::new(Cursor::new(&file), block, Some(p)).unwrap();
            let (rest, _) = run(&mut walker).unwrap();
            assert_eq!(rest, data[from..]);
        }
    }

    /// The profile worked out from the header and the points is what the
    /// walk itself measures, from the start and from every point, with the
    /// point inside the link's target passed over as the walk passes it.
    #[test]
    fn the_profile_is_what_the_walk_measures() {
        let (file, _, block) = sample();
        let mut walker = Walker::new(Cursor::new(&file), block.clone(), None).unwrap();
        let measured = measure(&mut walker, block.start);
        assert_eq!(block.profile(None).key(), measured);
        // Two files, each padded to 4 KiB, and the link at its target's size.
        assert_eq!(measured.0, 2 * 4096);
        assert_eq!(measured.1, 4096);

        let (_, points) =
            run(&mut Walker::new(Cursor::new(&file), block.clone(), None).unwrap()).unwrap();
        for p in &points {
            let at = block
                .points
                .iter()
                .find(|q| block.start + q.packed == p.bit / 8)
                .copied();
            let mut walker = Walker::new(Cursor::new(&file), block.clone(), Some(p)).unwrap();
            assert_eq!(
                block.profile(at).key(),
                measure(&mut walker, p.bit / 8),
                "from {:?}",
                at
            );
        }
    }

    /// A walk held to an earlier one refuses a restart point when the packed
    /// bytes before it read differently, even inside a file whose CRC-32
    /// would only fail at its end, after the point.
    #[test]
    fn a_point_is_refused_when_the_bytes_before_it_read_differently() {
        let (file, _, block) = sample();
        let store = Arc::default();
        let mut walker = Walker::new(Cursor::new(&file), block.clone(), None)
            .unwrap()
            .recording(Arc::clone(&store));
        let (_, points) = run(&mut walker).unwrap();
        let sums = store.lock().unwrap().take().unwrap();
        assert_eq!(sums.from, block.start);
        assert_eq!(sums.ranges.len(), points.len());

        // The same bytes pass, point after point.
        let mut same = Walker::new(Cursor::new(&file), block.clone(), None)
            .unwrap()
            .expecting(sums.ranges.clone());
        assert_eq!(run(&mut same).unwrap().1.len(), points.len());

        // One byte of "a" changed before its first point, at 400. Data in a
        // stored chunk decodes without a fault, so only the hash says so.
        let mut changed = file.clone();
        changed[block.start as usize + 3 + 50] ^= 0x01;
        let mut unchecked = Walker::new(Cursor::new(&changed), block.clone(), None).unwrap();
        let first = loop {
            match unchecked.next(333).unwrap() {
                Event::Point => break true,
                Event::FileEnd | Event::End => break false,
                _ => {}
            }
        };
        assert!(first, "without the earlier walk the point is handed out");

        let mut held = Walker::new(Cursor::new(&changed), block, None)
            .unwrap()
            .expecting(sums.ranges);
        let err = loop {
            match held.next(333) {
                Ok(Event::Point) => panic!("the point was handed out"),
                Ok(Event::End) => panic!("the walk ended"),
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert!(err.is::<ReadChanged>(), "{err:#}");
    }

    /// A point the chunk map lists is refused when the control byte the
    /// decoder itself reads there does not reset the dictionary: a resume
    /// from it would not decode.
    #[test]
    fn a_point_is_refused_unless_the_decoder_reads_a_reset_there() {
        let (file, data, block) = sample();
        let first = block.points[0];
        let mut changed = file.clone();
        let at = (block.start + first.packed) as usize;
        assert_eq!(changed[at], 0x01);
        // A stored chunk that keeps the dictionary decodes to the same bytes.
        changed[at] = 0x02;
        let mut walker = Walker::new(Cursor::new(&changed), block, None).unwrap();
        let mut out: Vec<u8> = Vec::new();
        let err = loop {
            match walker.next(333) {
                Ok(Event::Point) => panic!("the point was handed out"),
                Ok(Event::End) => panic!("the walk ended"),
                Ok(Event::Data(d)) => out.extend(d),
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert!(err.is::<ReadChanged>(), "{err:#}");
        assert_eq!(out, data[..first.output as usize]);
    }

    /// A point a stale or misread map puts inside a stored chunk's data,
    /// on a byte that happens to be 0x01, with packed and output offsets
    /// that agree with each other, is no chunk boundary by the walk's own
    /// parse of the headers, and is refused. The points before it are
    /// handed out as usual.
    #[test]
    fn a_point_inside_a_chunk_is_refused() {
        let (file, data, mut block) = sample();
        let starts: Vec<lzma2::Point> = std::iter::once(lzma2::Point {
            packed: 0,
            output: 0,
        })
        .chain(block.points.iter().copied())
        .collect();
        // Inside a file's data (the link is 1000..1010), not at a boundary,
        // and a 0x01 byte.
        let o = (1..data.len())
            .find(|&o| {
                data[o] == 0x01
                    && !(1000..=1010).contains(&o)
                    && starts.iter().all(|s| s.output != o as u64)
            })
            .expect("the sample holds a 0x01 byte");
        let chunk = starts
            .iter()
            .rev()
            .find(|s| s.output < o as u64)
            .copied()
            .unwrap();
        // A stored chunk's header is 3 bytes.
        let bogus = lzma2::Point {
            packed: chunk.packed + 3 + (o as u64 - chunk.output),
            output: o as u64,
        };
        assert_eq!(file[(block.start + bogus.packed) as usize], 0x01);
        block.points.push(bogus);
        block.points.sort_by_key(|p| p.output);
        let before = block
            .points
            .iter()
            .filter(|p| p.output < bogus.output)
            .count();

        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        let mut handed = 0;
        let err = loop {
            match walker.next(333) {
                Ok(Event::Point) => handed += 1,
                Ok(Event::End) => panic!("the walk ended"),
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert!(err.is::<ReadChanged>(), "{err:#}");
        // The link's 1005 is passed over, as always.
        let skipped = usize::from(bogus.output > 1005);
        assert_eq!(handed, before - skipped);
    }

    /// A block that decodes to less than its files hold is damaged, and
    /// says so with a type a run can tell from other failures.
    #[test]
    fn a_short_block_is_damage() {
        let (file, _, mut block) = sample();
        block.files[2].item.size += 10;
        block.files[2].crc = None;
        block.output += 10;
        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        let err = loop {
            match walker.next(333) {
                Ok(Event::End) => panic!("the walk ended"),
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert!(err.is::<WrongLength>(), "{err:#}");
    }

    /// Where a resumed walk begins: in the file the point lies inside, or
    /// at the first file that begins where the point is.
    #[test]
    fn a_point_continues_the_file_it_lies_in() {
        let (file, _, block) = sample();
        let (_, points) =
            run(&mut Walker::new(Cursor::new(&file), block.clone(), None).unwrap()).unwrap();
        let items: Vec<&Item> = block.files.iter().map(|f| &f.item).collect();
        let firsts: Vec<usize> = points
            .iter()
            .map(|p| first_left(items.iter().copied(), p).unwrap())
            .collect();
        // At 400 inside "a", at 1100 and 1900 inside "b".
        assert_eq!(firsts, [0, 2, 2]);

        let mut wrong = points[0].clone();
        wrong.written += 1;
        assert!(first_left(items.iter().copied(), &wrong).is_err());
    }

    #[test]
    fn a_wrong_checksum_and_a_wrong_point_are_refused() {
        let (mut file, _, mut block) = sample();
        block.files[2].crc = Some(1);
        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        let err = run(&mut walker).unwrap_err();
        assert!(err.downcast_ref::<WrongChecksum>().is_some(), "{err:#}");

        let (_, _, block) = sample();
        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        let (_, points) = run(&mut walker).unwrap();
        let again = |r: &Resume| {
            let (_, _, block) = sample();
            Walker::new(Cursor::new(&file[..]), block, Some(r)).map(|_| ())
        };
        let mut bad = points[0].clone();
        bad.bit += 8;
        assert!(again(&bad).is_err());
        let mut bad = points[0].clone();
        bad.written += 1;
        assert!(again(&bad).is_err());
        let mut bad = points[0].clone();
        bad.stream.as_mut().unwrap().kind = CodecKind::Xz;
        assert!(again(&bad).is_err());
        assert!(again(&points[2]).is_ok());
        // A file that starts after the point is refused, not an overflow.
        let mut bad = points[0].clone();
        bad.stream.as_mut().unwrap().at = points[2].stream.as_ref().unwrap().at.clone();
        assert!(again(&bad).is_err());

        // A stream that holds more or less than the files say.
        let (_, _, mut block) = sample();
        block.files[2].item.size -= 1;
        block.output -= 1;
        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        assert!(run(&mut walker).is_err());
        let cut = file.len() - 10;
        file.truncate(cut);
        let (_, _, block) = sample();
        let mut walker = Walker::new(Cursor::new(&file), block, None).unwrap();
        assert!(run(&mut walker).is_err());
    }

    #[test]
    fn profile_bound_saturates_large_target_sizes() {
        let (_, _, block) = sample();
        let profile = block.profile_bound(None, u64::MAX);
        assert_eq!(profile.files, block.profile_bound(None, 0).files);
        assert_eq!(profile.gap, profile.files);
    }
}
