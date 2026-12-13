//! A `.xz`-compressed tar holds its whole tar in one stream, and like gzip
//! a stream is decodable only from the front. Unlike gzip, that stream is a
//! sequence of blocks that share nothing: every block decodes entirely from
//! its own bytes. So the walk reads one block at a time, and a point
//! between two blocks is a resume point that needs nothing from the output
//! before it. The engine frees the blocks behind the decoder by punching
//! them away at those points (see `Run::stream_solid` in the engine).
//!
//! [`crate::archive::xz`] parses the container: every block's header, where
//! its data and check lie, and the filters it declares. The walk builds the
//! filter chain each header names over a source bounded to the block's own
//! compressed bytes, verifies every block's check as it completes, and
//! refuses a block that does not decode before a file claims more of it. A
//! resumed run starts at its resume point's block: the blocks before it
//! were freed, and the container is parsed again without revalidating the
//! headers those freed blocks write on, which no longer exist.
//!
//! A stream has to hold more than one block for any of that to matter: a
//! single-threaded run of xz (`xz -T1`, or writing on one core) puts the
//! whole archive in one block. Nothing can be freed while one block is
//! being decoded, so such an archive is refused for in-place extraction,
//! with `--keep-archive` still working: it decodes as usual, and the
//! archive is left whole anyway. The tar parser itself is the one both
//! compressed tars share, see `targz`.

use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};
use lzma_rust2::Lzma2Reader;
use lzma_rust2::filter::{bcj::BcjReader, delta::DeltaReader};
use sha2::{Digest, Sha256};

use super::raw::{self, Body, Raw};
use super::storage::Storage;
use super::targz::{self, CodecKind, Event, Feed, Profile, StreamPoint, TarAt};
use super::xz::{Block, Check, Filter, Xz};
use super::{
    Format, Item, Kind, Opened, Sink, SolidStream, SolidWalker, Unit, Unsupported, Worker,
};
use crate::journal::Resume;

pub const NAME: &str = "tar.xz";

/// A `.xz` that holds one file, not a tar: see [`super::raw`].
pub const RAW: &str = "xz";

/// Decoded output is handed out in pieces of at most this much, as targz
/// does.
const BUF: usize = targz::BUF;

/// The largest LZMA2 dictionary a block may name. It is allocated whole,
/// and xz's presets top out at 256 MiB, so this only refuses archives
/// built to exhaust the extractor's memory.
const MAX_DICT: u32 = 1 << 30;

/// Blocks are decoded ahead on other threads while the walk hands out the
/// one before them ([`Ahead`]). At most this many decoded bytes wait in
/// blocks not yet reached, besides the block being handed out.
const AHEAD_BYTES: u64 = 128 << 20;

/// A block larger than this is decoded on the walk's own thread, as it
/// comes, rather than held whole in memory.
const AHEAD_ONE: u64 = 64 << 20;

/// The most blocks decoded at once.
const AHEAD_THREADS: usize = 8;

/// The next step for a cut-off archive. xz writes what it decodes as it
/// goes and tar extracts each entry as it arrives, so from an untouched
/// copy that pipe keeps the entries before the cut.
const CUT_NEXT: &str = "To get the files, copy or download the archive again. From a copy \
                        HatchZip has not extracted from, `xz -dc ARCHIVE | tar -x` recovers \
                        the files before the damage";

const CRC64_POLY: u64 = 0xC96C_5795_D787_0F42;

/// `[0]` is the usual byte table; `[k]` carries a byte's CRC through `k`
/// more zero bytes, so sixteen bytes fold in with sixteen independent
/// lookups ("slice-by-16"). A byte at a time, the check took about as long
/// as decoding the block.
const fn make_crc64_tables() -> [[u64; 256]; 16] {
    let mut t = [[0; 256]; 16];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u64;
        let mut j = 0;
        while j < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC64_POLY
            } else {
                crc >> 1
            };
            j += 1;
        }
        t[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 16 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

static CRC64_TABLES: [[u64; 256]; 16] = make_crc64_tables();

/// CRC-64/XZ, what most xz archives check their blocks with. lzma-rust2
/// keeps its own private.
#[derive(Clone, Copy)]
struct Crc64 {
    state: u64,
}

impl Crc64 {
    fn new() -> Self {
        Self { state: u64::MAX }
    }

    fn update(&mut self, data: &[u8]) {
        let t = &CRC64_TABLES;
        let at = |k: usize, v: u64, byte: u32| t[k][((v >> (8 * byte)) & 0xFF) as usize];
        let mut crc = self.state;
        let mut chunks = data.chunks_exact(16);
        for c in &mut chunks {
            let a = crc ^ u64::from_le_bytes(c[..8].try_into().expect("16 bytes"));
            let b = u64::from_le_bytes(c[8..].try_into().expect("16 bytes"));
            crc = at(15, a, 0)
                ^ at(14, a, 1)
                ^ at(13, a, 2)
                ^ at(12, a, 3)
                ^ at(11, a, 4)
                ^ at(10, a, 5)
                ^ at(9, a, 6)
                ^ at(8, a, 7)
                ^ at(7, b, 0)
                ^ at(6, b, 1)
                ^ at(5, b, 2)
                ^ at(4, b, 3)
                ^ at(3, b, 4)
                ^ at(2, b, 5)
                ^ at(1, b, 6)
                ^ at(0, b, 7);
        }
        for &byte in chunks.remainder() {
            crc = (crc >> 8) ^ t[0][((crc ^ u64::from(byte)) & 0xFF) as usize];
        }
        self.state = crc;
    }

    fn finalize(self) -> u64 {
        self.state ^ u64::MAX
    }
}

/// The check a block runs against, as bytes little-endian, which is how
/// the container stores them (spec 2.1.1.2).
enum Running {
    Crc32(crc32fast::Hasher),
    Crc64(Crc64),
    Sha256(Sha256),
    None,
}

impl Running {
    fn new(check: Check) -> Self {
        match check {
            Check::Crc32 => Running::Crc32(crc32fast::Hasher::new()),
            Check::Crc64 => Running::Crc64(Crc64::new()),
            Check::Sha256 => Running::Sha256(Sha256::new()),
            Check::None | Check::Other { .. } => Running::None,
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Running::Crc32(h) => h.update(data),
            Running::Crc64(h) => h.update(data),
            Running::Sha256(h) => h.update(data),
            Running::None => {}
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Running::Crc32(h) => h.finalize().to_le_bytes().to_vec(),
            Running::Crc64(h) => h.finalize().to_le_bytes().to_vec(),
            // A hash, not a number: stored as it comes out.
            Running::Sha256(h) => h.finalize().to_vec(),
            Running::None => Vec::new(),
        }
    }
}

/// What refuses a multi-stream, unchecked or otherwise unsupported xz
/// archive before anything is touched, except a single-block stream and a
/// stream whose blocks carry no check: both decode fine, and are refused
/// only for in-place extraction (see [`TarXz`]'s `Format` impl).
fn policy(xz: &Xz) -> Result<()> {
    let [stream] = xz.streams.as_slice() else {
        bail!(
            "the archive holds {} xz streams one after another, which is not supported. \
             Extract them as separate archives",
            xz.streams.len()
        );
    };
    match stream.check {
        Check::None | Check::Crc32 | Check::Crc64 | Check::Sha256 => {}
        Check::Other { .. } => bail!(
            "the archive checks its xz blocks with a check of an unknown kind, which \
             is not supported"
        ),
    }
    for b in &stream.blocks {
        for f in &b.filters {
            match *f {
                Filter::Unknown { id } => {
                    bail!(
                        "a block of the archive uses the xz filter {id:#x}, which is not \
                         supported"
                    );
                }
                Filter::Lzma2 { dict_size } if dict_size > MAX_DICT => bail!(
                    "a block of the archive names an LZMA2 dictionary beyond 1 GiB, \
                     which is not supported"
                ),
                _ => {}
            }
        }
    }
    Ok(())
}

/// The container with what the format refuses about it, and a resumed
/// run's walk.
pub struct Solid {
    storage: Arc<Storage>,
    xz: Xz,
    /// The point the scan began at: a resumed run's, whose earlier blocks
    /// were freed, or `None`.
    from: Option<Resume>,
    profile: Profile,
    /// The one file a `.xz` that is not a tar holds, `None` for a tar.
    raw: Option<Raw>,
}

impl Solid {
    fn new(storage: Arc<Storage>, from: Option<&Resume>) -> Result<Self> {
        let from_byte = from.map_or(0, |r| r.bit / 8);
        let xz = {
            let mut reader = storage.reader(None);
            Xz::parse_resumed(&mut reader, storage.original_len(), from_byte)
                .map_err(|e| {
                    if super::xz::is_ends_early(&e) {
                        io::Error::new(io::ErrorKind::InvalidData, format!("{e}. {CUT_NEXT}"))
                    } else {
                        e
                    }
                })
                .context("reading the xz stream's structure")?
        };
        // A resume reads the same container, so it meets the same refusals;
        // a journal that names a check or filter this build cannot verify
        // fails here rather than halfway into a block.
        policy(&xz).map_err(|e| anyhow::Error::new(super::Unsupported(e)))?;
        Ok(Self {
            storage,
            xz,
            from: from.cloned(),
            profile: Profile::default(),
            raw: None,
        })
    }

    /// The same container read as one file. The index records every
    /// block's uncompressed size, the freed ones' too, so the file's size
    /// is exact before anything is decoded, and a resumed run's journal has
    /// to agree with it.
    fn new_raw(storage: Arc<Storage>, from: Option<&Resume>) -> Result<Self> {
        let mut solid = Self::new(storage, from)?;
        let size = solid.xz.streams.first().map_or(0, |s| s.total_uncomp);
        solid.raw = Some(match from {
            Some(r) => {
                // The point is at a block header, so what is written is
                // exactly the blocks before it.
                let block = r.stream.as_ref().map_or(0, |s| s.block) as usize;
                let before = solid.xz.streams.first().map_or(0, |s| {
                    s.blocks.iter().take(block).map(|b| b.uncomp_len).sum()
                });
                if before != r.written {
                    bail!(
                        "the journal's resume point is inconsistent; the archive will not be \
                         modified"
                    );
                }
                raw::resumed(r, Some(size))?
            }
            None => Raw {
                path: raw::output_name(solid.storage.primary(), &[".xz"]),
                size: Some(size),
            },
        });
        Ok(solid)
    }

    /// Walks the whole of what `from` leaves, or the whole archive.
    pub fn walk(&self, from: Option<&Resume>) -> Result<Walker> {
        Walker::new(self, from)
    }
}

/// Up to `max` bytes from the start of the decoded stream, each block's
/// check verified as it completes. What tells a tar from one compressed
/// file; see `super::sniff`.
pub(super) fn head(storage: &Arc<Storage>, max: usize) -> Result<Vec<u8>> {
    let solid = Solid::new(storage.clone(), None)?;
    let stream = solid
        .xz
        .streams
        .first()
        .ok_or_else(|| anyhow!("the archive holds no xz stream"))?;
    let mut feed = XzFeed::new(storage.clone(), stream.check, stream.blocks.clone(), 0);
    fill_head(&mut feed, max)
}

/// Reads `feed` until `max` bytes or its end.
pub(super) fn fill_head(feed: &mut impl Feed, max: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; max];
    let mut n = 0;
    while n < max {
        match feed.fill(&mut out[n..])? {
            0 => break,
            k => n += k,
        }
    }
    out.truncate(n);
    Ok(out)
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub fn open(storage: &Arc<Storage>, from: Option<&Resume>) -> Result<Opened> {
    open_as(storage, from, false)
}

/// [`open`] for a `.xz` that holds one file instead of a tar.
pub fn open_raw(storage: &Arc<Storage>, from: Option<&Resume>) -> Result<Opened> {
    open_as(storage, from, true).map_err(super::raw::for_one_file)
}

fn open_as(storage: &Arc<Storage>, from: Option<&Resume>, is_raw: bool) -> Result<Opened> {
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
    let read = (|| -> Result<(Solid, Vec<Item>, Profile)> {
        let solid = if is_raw {
            Solid::new_raw(storage.clone(), from)?
        } else {
            Solid::new(storage.clone(), from)?
        };
        let (items, profile) = super::scan(storage, &solid, from)?;
        Ok((solid, items, profile))
    })();
    // Unsupported is not damage: the archive is valid, this build just does
    // not extract it. A parse error that says so (an oversized index) keeps
    // the same class; everything else that stops the read is damage.
    let (mut solid, items, profile) = read
        .map_err(|e| {
            if e.is::<Unsupported>()
                || e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == io::ErrorKind::Unsupported)
            {
                e
            } else {
                anyhow::Error::new(super::Damaged(e))
            }
        })
        .with_context(|| format!("checking {name} (nothing was changed)"))?;
    solid.profile = profile;
    let empty = items.iter().all(|i| i.size == 0);
    Ok(Opened {
        name: if is_raw { RAW } else { NAME },
        format: Box::new(TarXz { solid, empty }),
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

struct TarXz {
    solid: Solid,
    /// No entry carries data, only folders and 0-byte files, so a single
    /// block frees nothing because there is nothing to free.
    empty: bool,
}

impl Format for TarXz {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(TarXzWorker { solid: &self.solid }))
    }

    fn solid(&self) -> Option<&dyn SolidStream> {
        Some(&self.solid)
    }

    fn refuses_in_place(&self) -> Option<String> {
        let stream = self.solid.xz.streams.first()?;
        let whole = stream.blocks.len() < 2;
        let unchecked = stream.check == Check::None;
        let what = if self.solid.raw.is_some() {
            "file"
        } else {
            "tar"
        };
        Some(match (whole, unchecked) {
            (true, false) if self.empty => return None,
            (true, true) => format!(
                "the archive's whole {what} is inside one xz block and its blocks carry no \
                 check, so nothing of it can be freed as it is extracted"
            ),
            (true, false) => format!(
                "the archive's whole {what} is inside one xz block, so nothing of the archive \
                 can be freed as it is extracted"
            ),
            (false, true) => String::from(
                "the archive's xz blocks carry no check, so damage inside them could not be \
                 detected before the bytes behind are freed",
            ),
            (false, false) => return None,
        })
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

/// The compressed bytes of one block and nothing else: a decoder that lies
/// about how much of the block it has decoded cannot read past them into
/// the blocks that follow.
struct Bytes {
    reader: super::storage::Reader,
    left: u64,
    /// Set when a block decoded ahead is no longer wanted.
    stop: Option<Arc<AtomicBool>>,
}

impl Read for Bytes {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self
            .stop
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Relaxed))
        {
            return Err(io::Error::other("no longer needed"));
        }
        let cap = self.left.min(buf.len() as u64) as usize;
        if cap == 0 {
            return Ok(0);
        }
        let n = self.reader.read(&mut buf[..cap])?;
        if n == 0 && self.left > 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive is shorter than its blocks say",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The filter chain of one block, over its bounded source. The chain ends
/// in LZMA2 (the container guarantees it), so the build goes backwards from
/// the header's list: the LZMA2 decoder sits on the source and every size
/// preserving filter the header names wraps it, until the last one,
/// which is the first the writer applied.
struct Stage(Box<dyn Read>);

impl Stage {
    fn build(b: &Block, storage: &Arc<Storage>, stop: Option<Arc<AtomicBool>>) -> Result<Stage> {
        let mut r = storage.reader(None);
        // The reader starts at the file; the block owns its own slice of it.
        r.seek(SeekFrom::Start(b.data_off))
            .with_context(|| "reading the block's compressed data")?;
        Stage::over(
            Bytes {
                reader: r,
                left: b.comp_len,
                stop,
            },
            b,
        )
    }

    /// The chain over any source holding exactly the block's compressed
    /// bytes. Tests decode a fixture's block from memory through it.
    fn over(source: impl Read + 'static, b: &Block) -> Result<Stage> {
        let mut chain: Box<dyn Read> = Box::new(source);
        for f in b.filters.iter().rev() {
            chain = match *f {
                Filter::Lzma2 { dict_size } => {
                    if dict_size > MAX_DICT {
                        bail!(
                            "a block of the archive names an LZMA2 dictionary beyond 1 GiB, \
                             which is not supported"
                        );
                    }
                    // No block borrows from the blocks before it, so no back
                    // reference reaches past its own output: the declared
                    // dictionary is an upper bound, and a block of a few KiB
                    // does not need (or deserve) a gigabyte of it.
                    let dict =
                        dict_size.min(b.uncomp_len.clamp(4 * 1024, u64::from(u32::MAX)) as u32);
                    Box::new(Lzma2Reader::new(chain, dict, None))
                }
                Filter::Delta { dist } => Box::new(DeltaReader::new(chain, dist as usize)),
                Filter::Bcj { arch, start } => Box::new(bcjer(arch, chain, start as usize)?),
                Filter::Unknown { .. } => {
                    bail!("a block of the archive uses an xz filter that is not supported")
                }
            };
        }
        Ok(Stage(chain))
    }

    /// Reads decoded bytes; 0 means the block's stream ended.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Read::read(self.0.as_mut(), buf)
    }
}

fn bcjer(arch: u64, inner: Box<dyn Read>, start: usize) -> Result<BcjReader<Box<dyn Read>>> {
    Ok(match arch {
        0x04 => BcjReader::new_x86(inner, start),
        0x05 => BcjReader::new_ppc(inner, start),
        0x06 => BcjReader::new_ia64(inner, start),
        0x07 => BcjReader::new_arm(inner, start),
        0x08 => BcjReader::new_arm_thumb(inner, start),
        0x09 => BcjReader::new_sparc(inner, start),
        0x0A => BcjReader::new_arm64(inner, start),
        0x0B => BcjReader::new_riscv(inner, start),
        _ => bail!("{arch:#x} is not a BCJ filter architecture, and it parses as one"),
    })
}

/// The xz side of a walk: it decodes the stream one block at a time into
/// the tar parser, and verifies each block's check where the container
/// says it lies.
struct XzFeed {
    blocks: Vec<Block>,
    check: Check,
    storage: Arc<Storage>,
    /// The chain of the block being decoded, `None` between blocks.
    stage: Option<Stage>,
    /// Which block `stage` decodes, or the next one to build. Past the last
    /// block once the stream has ended.
    block: usize,
    /// Uncompressed bytes of the block `stage` is decoding, still to hand out.
    left: u64,
    /// The block's check, as its bytes come out of the chain.
    running: Running,
    /// Every block of the stream has been decoded.
    ended: bool,
    /// Blocks being decoded ahead, `None` where the walk decodes each one
    /// itself.
    ahead: Option<Ahead>,
    /// The block being handed out, decoded ahead and already checked, and
    /// how much of it is handed out.
    ready: Option<(Vec<u8>, usize)>,
}

/// Blocks after the one being handed out, decoded on their own threads,
/// in order. A block is only taken from here whole and with its check
/// verified; one that fails in any way is decoded again on the walk's
/// thread, exactly as without decoding ahead, so damage is found at the
/// same byte and reported the same way. Nothing ahead of the walk is ever
/// freed: punches stop at the header of the block the walk is about to
/// read.
struct Ahead {
    jobs: VecDeque<Job>,
    /// The next block to start.
    next: usize,
    threads: usize,
    stop: Arc<AtomicBool>,
}

/// A block being decoded ahead.
struct Job {
    block: usize,
    len: u64,
    thread: JoinHandle<Option<Vec<u8>>>,
}

impl Ahead {
    fn new() -> Self {
        Self {
            jobs: VecDeque::new(),
            next: 0,
            threads: std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(AHEAD_THREADS),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Starts blocks from `from` on, while threads and memory allow.
    fn top_up(&mut self, blocks: &[Block], from: usize, storage: &Arc<Storage>, check: Check) {
        self.next = self.next.max(from);
        let mut queued: u64 = self.jobs.iter().map(|j| j.len).sum();
        while self.jobs.len() < self.threads {
            let Some(b) = blocks.get(self.next) else {
                return;
            };
            let len = b.uncomp_len;
            if !b.validated || len == 0 || len > AHEAD_ONE {
                return;
            }
            if queued + len > AHEAD_BYTES && !self.jobs.is_empty() {
                return;
            }
            let (b, storage, stop) = (b.clone(), storage.clone(), self.stop.clone());
            let spawned = std::thread::Builder::new()
                .name("xz block".into())
                .spawn(move || decode_whole(&b, &storage, check, stop));
            // No thread, no harm: the walk decodes the block itself.
            let Ok(thread) = spawned else {
                return;
            };
            self.jobs.push_back(Job {
                block: self.next,
                len,
                thread,
            });
            queued += len;
            self.next += 1;
        }
    }

    /// Block `block`, decoded and checked, if it was started and came out
    /// whole. Blocks before it are no longer wanted.
    fn take(&mut self, block: usize) -> Option<Vec<u8>> {
        while self.jobs.front().is_some_and(|j| j.block < block) {
            let _ = self.jobs.pop_front()?.thread.join();
        }
        if self.jobs.front()?.block != block {
            return None;
        }
        self.jobs.pop_front()?.thread.join().ok().flatten()
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        // No thread outlives the walk: a run that stops early may delete or
        // truncate the archive right after.
        self.stop.store(true, Ordering::Relaxed);
        for job in self.jobs.drain(..) {
            let _ = job.thread.join();
        }
    }
}

/// One block decoded whole on a thread of its own, or `None` if it does not
/// decode to exactly its declared size with its check verified.
fn decode_whole(
    b: &Block,
    storage: &Arc<Storage>,
    check: Check,
    stop: Arc<AtomicBool>,
) -> Option<Vec<u8>> {
    let mut stage = Stage::build(b, storage, Some(stop)).ok()?;
    let mut out = vec![0u8; usize::try_from(b.uncomp_len).ok()?];
    let mut at = 0;
    while at < out.len() {
        match stage.read(&mut out[at..]).ok()? {
            0 => return None,
            n => at += n,
        }
    }
    match check {
        Check::None => {}
        Check::Crc32 | Check::Crc64 | Check::Sha256 => {
            let mut running = Running::new(check);
            running.update(&out);
            if stored_check(storage, b, check).ok()? != running.finish() {
                return None;
            }
        }
        Check::Other { .. } => return None,
    }
    Some(out)
}

/// The check bytes the container stores after a block.
fn stored_check(storage: &Arc<Storage>, b: &Block, check: Check) -> io::Result<Vec<u8>> {
    let mut r = storage.reader(None);
    r.seek(SeekFrom::Start(b.check_off))?;
    let mut out = vec![0u8; check.size() as usize];
    r.read_exact(&mut out)?;
    Ok(out)
}

impl XzFeed {
    fn new(storage: Arc<Storage>, check: Check, blocks: Vec<Block>, block: usize) -> Self {
        Self {
            blocks,
            check,
            storage,
            stage: None,
            block,
            left: 0,
            running: Running::None,
            ended: false,
            ahead: None,
            ready: None,
        }
    }

    /// Decodes the blocks after the one being read on other threads. For a
    /// walk over the whole stream; reading a few bytes off the front would
    /// only waste the work.
    fn decoding_ahead(mut self) -> Self {
        self.ahead = Some(Ahead::new());
        self
    }

    /// The current block from [`Ahead`], or `None` to decode it here.
    fn take_ahead(&mut self) -> Option<Vec<u8>> {
        let ahead = self.ahead.as_mut()?;
        ahead.top_up(&self.blocks, self.block, &self.storage, self.check);
        let got = ahead.take(self.block);
        ahead.top_up(&self.blocks, self.block + 1, &self.storage, self.check);
        got
    }

    /// The block's uncompressed size is what its header says, so reaching
    /// it means the whole block decoded. Its check is how a corrupt decode
    /// gets caught, before anything can be worth the bytes it claims.
    fn finish_block(&mut self) -> Result<()> {
        let computed = std::mem::replace(&mut self.running, Running::None).finish();
        match self.check {
            // Nothing to compare. The format refuses in-place extraction of
            // an unchecked stream, so only a kept run gets here.
            Check::None => {}
            Check::Crc32 | Check::Crc64 | Check::Sha256 => {
                let b = &self.blocks[self.block];
                let stored = stored_check(&self.storage, b, self.check).with_context(|| {
                    format!(
                        "reading the check of the archive's block {}",
                        self.block + 1
                    )
                })?;
                if stored != computed {
                    let name = match self.check {
                        Check::Crc32 => "CRC-32",
                        Check::Crc64 => "CRC-64",
                        _ => "SHA-256",
                    };
                    bail!(
                        "the archive's block {} fails its {name} check; it is damaged",
                        self.block + 1
                    );
                }
            }
            // The policy refuses these before a byte is decoded; reaching
            // one means the container changed under the run.
            Check::Other { .. } => bail!(
                "the archive's blocks are checked with a kind HatchZip does not verify, \
                 which is not supported"
            ),
        }
        self.stage = None;
        self.block += 1;
        self.ended = self.block == self.blocks.len();
        Ok(())
    }
}

impl Feed for XzFeed {
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.stage.is_none() && self.ready.is_none() {
            let Some(b) = self.blocks.get(self.block) else {
                self.ended = true;
                return Ok(0);
            };
            anyhow::ensure!(
                b.validated,
                "the journal's resume point names a block this archive no longer holds \
                 whole, and will not be modified"
            );
            let len = b.uncomp_len;
            if let Some(whole) = self.take_ahead() {
                self.ready = Some((whole, 0));
                self.left = len;
            } else {
                let b = &self.blocks[self.block];
                self.stage = Some(Stage::build(b, &self.storage, None)?);
                self.left = b.uncomp_len;
                self.running = Running::new(self.check);
            }
        }
        if let Some((whole, at)) = &mut self.ready {
            let n = (whole.len() - *at).min(buf.len());
            buf[..n].copy_from_slice(&whole[*at..*at + n]);
            *at += n;
            self.left -= n as u64;
            if self.left == 0 {
                // Checked before it was handed over.
                self.ready = None;
                self.block += 1;
                self.ended = self.block == self.blocks.len();
            }
            return Ok(n);
        }
        let want = self.left.min(buf.len() as u64) as usize;
        let n = self
            .stage
            .as_mut()
            .expect("the block's chain was just built")
            .read(&mut buf[..want])
            .with_context(|| format!("decoding the archive's block {}", self.block + 1))?;
        if n == 0 {
            bail!(
                "the archive's block {} decodes {} bytes short of what its container says; \
                 it is damaged",
                self.block + 1,
                self.left
            );
        }
        self.left -= n as u64;
        self.running.update(&buf[..n]);
        if self.left == 0 {
            self.finish_block()?;
        }
        Ok(n)
    }

    fn restartable(&self) -> bool {
        // A block's end is the only place the stream restarts from, and it
        // was just verified: the next block's header is intact.
        self.stage.is_none() && self.ready.is_none() && !self.ended
    }

    fn point(&self, tar_pos: u64, at: TarAt, written: u64) -> Result<Resume> {
        let b = self
            .blocks
            .get(self.block)
            .ok_or_else(|| anyhow!("the stream has no block a resume point could follow"))?;
        Ok(Resume {
            unit: 0,
            written,
            // Points are at block headers, always whole bytes.
            bit: b.header_off * 8,
            crc: 0,
            stream: Some(Box::new(StreamPoint {
                kind: CodecKind::Xz,
                member_start: false,
                member_crc: 0,
                member_len: 0,
                window: Vec::new(),
                block: self.block as u64,
                level: None,
                combined_crc: None,
                tar_pos,
                at,
            })),
        })
    }

    fn point_byte(&self) -> Option<u64> {
        if self.ended {
            None
        } else {
            self.blocks.get(self.block).map(|b| b.header_off)
        }
    }
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub struct Walker {
    inner: Body<XzFeed>,
}

impl Walker {
    fn new(solid: &Solid, from: Option<&Resume>) -> Result<Self> {
        let stream = solid
            .xz
            .streams
            .first()
            .ok_or_else(|| anyhow!("the archive holds no xz stream"))?;
        let feed = match from {
            None => XzFeed::new(
                solid.storage.clone(),
                stream.check,
                stream.blocks.clone(),
                0,
            )
            .decoding_ahead(),
            Some(r) => {
                let s = r.stream.as_ref().ok_or_else(|| {
                    anyhow!("the journal's resume point does not belong to a compressed tar")
                })?;
                if s.kind != CodecKind::Xz {
                    bail!(
                        "the journal's resume point belongs to {} tar, not this archive's",
                        match s.kind {
                            CodecKind::Gzip => "a gzip member of a",
                            CodecKind::Xz => "an xz block of a",
                            CodecKind::Bzip2 => "a bzip2 block of a",
                            CodecKind::Zstd => "a zstd frame of a",
                            CodecKind::SevenZ => "a 7z block of a",
                        }
                    );
                }
                let Ok(block) = usize::try_from(s.block) else {
                    bail!("the journal's resume point names a block the format has none of");
                };
                let Some(b) = stream.blocks.get(block) else {
                    bail!(
                        "the journal's resume point names block {}, which the archive's \
                         xz stream does not hold",
                        block + 1
                    );
                };
                if !b.validated || b.header_off != r.bit / 8 {
                    bail!(
                        "the journal's resume point is inconsistent; the archive will \
                         not be modified"
                    );
                }
                if !matches!(s.at, TarAt::File { .. }) && r.written != 0 {
                    bail!(
                        "the journal's resume point claims a file is open where none is; \
                         the archive will not be modified"
                    );
                }
                XzFeed::new(
                    solid.storage.clone(),
                    stream.check,
                    stream.blocks.clone(),
                    block,
                )
                .decoding_ahead()
            }
        };
        Ok(Self {
            inner: Body::new(feed, solid.raw.as_ref(), from)?,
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

    fn point(&self) -> Result<Resume> {
        self.point()
    }

    fn point_byte(&self) -> Option<u64> {
        self.point_byte()
    }
}

/// What the `xz` fuzz target drives, with no tar parser behind it: the
/// container parse of `data`, again as a resumed run reads it from a block
/// header with everything before zeroed, and every block decoded through
/// its filter chain and checked. Nothing is decoded when the blocks declare
/// more than `max_decoded` bytes. Not an API: an error is the expected
/// answer to damage, and a broken invariant panics so the fuzzer sees it.
#[doc(hidden)]
pub fn fuzz_container(data: &[u8], max_decoded: u64) {
    let len = data.len() as u64;
    let Ok(xz) = Xz::parse_resumed(&mut Cursor::new(data), len, 0) else {
        return;
    };
    for s in &xz.streams {
        // The blocks tile the stream from its header to its index.
        let mut next = s.start + 12;
        for b in &s.blocks {
            assert!(b.validated, "a fresh parse left a block unvalidated");
            assert_eq!(b.header_off, next, "a block does not follow the last");
            assert_eq!(b.data_off, b.header_off + b.header_len);
            next = b.check_off + s.check.size();
        }
        assert_eq!(next, s.index_off, "the blocks do not reach the index");
        assert!(s.index_off < s.end && s.end <= len);
    }

    // A resume point sits at a block header, and the punches zero what lies
    // before it. A few of them, spread over the stream, so an input with
    // thousands of blocks stays fast.
    if let [s] = xz.streams.as_slice() {
        let step = s.blocks.len().div_ceil(8).max(1);
        let mut freed = data.to_vec();
        for (i, b) in s.blocks.iter().enumerate().skip(1).step_by(step) {
            let skip = b.header_off;
            freed[..skip as usize].fill(0);
            let resumed = Xz::parse_resumed(&mut Cursor::new(&freed), len, skip)
                .expect("a resume from a block header fails to parse what parsed whole");
            let [r] = resumed.streams.as_slice() else {
                panic!("a resumed parse found another stream count");
            };
            assert_eq!(r.blocks.len(), s.blocks.len());
            for (j, (rb, wb)) in r.blocks.iter().zip(&s.blocks).enumerate() {
                assert_eq!(rb.header_off, wb.header_off);
                assert_eq!(rb.uncomp_len, wb.uncomp_len);
                assert_eq!(rb.validated, j >= i, "block {j} resumed at {i}");
            }
        }
    }

    let declared = xz
        .streams
        .iter()
        .flat_map(|s| &s.blocks)
        .try_fold(0u64, |sum, b| sum.checked_add(b.uncomp_len));
    if declared.is_none_or(|d| d > max_decoded) {
        return;
    }
    let mut buf = vec![0u8; BUF];
    for s in &xz.streams {
        for b in &s.blocks {
            let from = b.data_off as usize;
            let Ok(mut stage) = Stage::over(
                Cursor::new(data[from..from + b.comp_len as usize].to_vec()),
                b,
            ) else {
                continue;
            };
            let mut running = Running::new(s.check);
            let mut left = b.uncomp_len;
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                match stage.read(&mut buf[..want]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        running.update(&buf[..n]);
                        left -= n as u64;
                    }
                }
            }
            if left == 0 && matches!(s.check, Check::Crc32 | Check::Crc64 | Check::Sha256) {
                let at = b.check_off as usize;
                let _ = running.finish() == data[at..at + s.check.size() as usize];
            }
        }
    }
}

/// Decodes the whole stream in one go, for `test` and `--verify-first`. The
/// extraction itself goes through the engine's streaming path instead.
struct TarXzWorker<'a> {
    solid: &'a Solid,
}

impl Worker for TarXzWorker<'_> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The fixtures come from the real xz CLI; see fixtures/xz/.
    fn fixture(name: &str) -> &'static [u8] {
        match name {
            "t1" => include_bytes!("fixtures/xz/xz-t1.xz"),
            "multi" => include_bytes!("fixtures/xz/xz-multi.xz"),
            "uneven" => include_bytes!("fixtures/xz/xz-uneven.xz"),
            "crc32" => include_bytes!("fixtures/xz/xz-crc32.xz"),
            "nocheck" => include_bytes!("fixtures/xz/xz-nocheck.xz"),
            "sha256" => include_bytes!("fixtures/xz/xz-sha256.xz"),
            "bcj" => include_bytes!("fixtures/xz/xz-bcj.xz"),
            "delta" => include_bytes!("fixtures/xz/xz-delta.xz"),
            "multistream" => include_bytes!("fixtures/xz/xz-multistream.xz"),
            _ => unreachable!(),
        }
    }

    fn parse(name: &str) -> Xz {
        let bytes = fixture(name);
        Xz::parse(&mut Cursor::new(bytes), bytes.len() as u64).unwrap()
    }

    /// Decodes every block of a fixture through the same chain the walk
    /// builds, and checks each block against the bytes the real xz CLI
    /// stored at the offset the index records. Returns the output.
    fn decode(name: &str) -> Vec<u8> {
        let bytes = fixture(name);
        let xz = parse(name);
        let stream = &xz.streams[0];
        let mut out = Vec::new();
        for block in &stream.blocks {
            let from = block.data_off as usize;
            let to = from + block.comp_len as usize;
            let mut stage = Stage::over(Cursor::new(bytes[from..to].to_vec()), block).unwrap();
            let mut running = Running::new(stream.check);
            let mut left = block.uncomp_len;
            let mut buf = vec![0u8; 64 * 1024];
            while left > 0 {
                let want = (left as usize).min(buf.len());
                let n = stage.read(&mut buf[..want]).unwrap();
                assert!(n > 0, "block ended early");
                running.update(&buf[..n]);
                out.extend_from_slice(&buf[..n]);
                left -= n as u64;
            }
            if stream.check != Check::None {
                let at = block.check_off as usize;
                let stored = &bytes[at..at + stream.check.size() as usize];
                assert_eq!(running.finish(), stored, "block check");
            }
        }
        out
    }

    /// Everything `feed` hands out, and the error it stops at.
    fn drain(feed: &mut XzFeed) -> (Vec<u8>, Option<String>) {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 7000];
        loop {
            match feed.fill(&mut buf) {
                Ok(0) => return (out, None),
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => return (out, Some(format!("{e:#}"))),
            }
        }
    }

    #[test]
    fn blocks_decoded_ahead_read_the_same_as_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.xz");
        let mut damaged_runs = 0;
        for name in ["multi", "uneven", "crc32", "sha256", "bcj", "delta"] {
            let whole = fixture(name).to_vec();
            let blocks = parse(name).streams[0].blocks.clone();
            let mut variants = vec![whole.clone()];
            // A flipped byte in the middle of each block in turn.
            for b in &blocks {
                let mut d = whole.clone();
                d[(b.data_off + b.comp_len / 2) as usize] ^= 0x55;
                variants.push(d);
            }
            for (i, bytes) in variants.iter().enumerate() {
                std::fs::write(&path, bytes).unwrap();
                let storage = Arc::new(Storage::open(&path, false).unwrap());
                let solid = Solid::new(storage.clone(), None).unwrap();
                let s = &solid.xz.streams[0];
                let new = || XzFeed::new(storage.clone(), s.check, s.blocks.clone(), 0);
                let one = drain(&mut new());
                let ahead = drain(&mut new().decoding_ahead());
                assert_eq!(one.1, ahead.1, "{name} variant {i}");
                assert!(one.0 == ahead.0, "{name} variant {i}: the bytes differ");
                if i == 0 {
                    assert_eq!(one.1, None, "{name}");
                    assert_eq!(one.0, decode(name), "{name}");
                } else if one.1.is_some() {
                    damaged_runs += 1;
                }
            }
        }
        assert!(damaged_runs > 0, "no flipped byte was caught");
    }

    #[test]
    fn crc64_matches_the_known_vector() {
        let mut crc = Crc64::new();
        crc.update(b"123456789");
        assert_eq!(crc.finalize(), 0x995D_C9BB_DF19_39FA);
    }

    #[test]
    fn crc64_is_the_same_however_the_data_is_split() {
        // A byte at a time, as the check was computed before slice-by-16.
        fn bytewise(data: &[u8]) -> u64 {
            let mut crc = u64::MAX;
            for &b in data {
                crc = (crc >> 8) ^ CRC64_TABLES[0][((crc ^ u64::from(b)) & 0xFF) as usize];
            }
            crc ^ u64::MAX
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let data: Vec<u8> = (0..1000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        for len in [0, 1, 15, 16, 17, 31, 32, 33, 255, 1000] {
            let want = bytewise(&data[..len]);
            for cut in [0, 1, 7, 16, len / 2, len] {
                let cut = cut.min(len);
                let mut crc = Crc64::new();
                crc.update(&data[..cut]);
                crc.update(&data[cut..len]);
                assert_eq!(crc.finalize(), want, "len {len}, cut {cut}");
            }
        }
    }

    #[test]
    fn one_block_passes_policy_but_still_cannot_free_anything() {
        let xz = parse("t1");
        assert!(xz.streams[0].blocks.len() < 2);
        policy(&xz).unwrap();
    }

    /// One checked block holding `tar`, as `xz -T1` writes it.
    fn opened_tar(tar: &[u8]) -> (tempfile::TempDir, super::super::Opened) {
        let mut w =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(6)).unwrap();
        std::io::Write::write_all(&mut w, tar).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.xz");
        std::fs::write(&path, w.finish().unwrap()).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let opened = open(&storage, None).unwrap();
        (dir, opened)
    }

    #[test]
    fn a_single_block_with_no_file_data_is_extracted_in_place() {
        let empty = tar::Builder::new(Vec::new()).into_inner().unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(0o755);
        b.append_data(&mut h, "folder/", std::io::empty()).unwrap();
        let mut h = tar::Header::new_ustar();
        h.set_size(0);
        h.set_mode(0o644);
        b.append_data(&mut h, "folder/zero", std::io::empty())
            .unwrap();
        let folders = b.into_inner().unwrap();

        for (name, tar, count) in [("empty", empty, 0), ("folders", folders, 2)] {
            let (_dir, o) = opened_tar(&tar);
            assert_eq!(o.units[0].items.len(), count, "{name}");
            assert_eq!(
                o.format.refuses_in_place(),
                None,
                "{name}: nothing to free is nothing to refuse"
            );
        }

        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_size(1);
        h.set_mode(0o644);
        b.append_data(&mut h, "one", &b"x"[..]).unwrap();
        let (_dir, o) = opened_tar(&b.into_inner().unwrap());
        let why = o.format.refuses_in_place().expect("one byte is file data");
        assert!(why.contains("one xz block"), "got: {why}");
    }

    #[test]
    fn a_cut_off_archive_names_the_xz_pipe_as_the_next_step() {
        let bytes = fixture("multi");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.xz");
        // Inside a block, and inside the footer.
        for len in [bytes.len() / 2, bytes.len() - 3] {
            std::fs::write(&path, &bytes[..len]).unwrap();
            let storage = Arc::new(Storage::open(&path, false).unwrap());
            let Err(err) = Solid::new(storage, None) else {
                panic!("{len}: a cut-off archive parsed");
            };
            let io = err.downcast_ref::<io::Error>().expect("an io::Error");
            assert_eq!(io.kind(), io::ErrorKind::InvalidData, "{len}: {err:#}");
            let err = format!("{err:#}");
            assert!(
                err.ends_with(
                    "missing the footer magic bytes. To get the files, copy or download the \
                     archive again. From a copy HatchZip has not extracted from, `xz -dc \
                     ARCHIVE | tar -x` recovers the files before the damage"
                ),
                "{len}: {err}"
            );
        }
        // Damage that is not a cut says only what it is.
        let mut flipped = bytes.to_vec();
        let n = flipped.len();
        flipped[n - 8] ^= 1;
        std::fs::write(&path, &flipped).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let Err(err) = Solid::new(storage, None) else {
            panic!("a damaged footer parsed");
        };
        assert!(!format!("{err:#}").contains("xz -dc"), "{err:#}");
    }

    #[test]
    fn several_blocks_pass_policy() {
        policy(&parse("multi")).unwrap();
    }

    #[test]
    fn concatenated_streams_are_refused() {
        let err = policy(&parse("multistream")).unwrap_err();
        assert!(
            err.to_string().contains("one after another"),
            "got: {err:#}"
        );
    }

    #[test]
    fn sha256_checks_pass_policy() {
        let xz = parse("sha256");
        assert_eq!(xz.streams[0].check, Check::Sha256);
        policy(&xz).unwrap();
    }

    #[test]
    fn an_unchecked_stream_passes_policy_because_it_extracts_while_kept() {
        let xz = parse("nocheck");
        assert_eq!(xz.streams[0].check, Check::None);
        policy(&xz).unwrap();
    }

    /// Same payload through every single-block shape: the LZMA2 reader and
    /// the container's check must reproduce what the real xz CLI wrote.
    #[test]
    fn real_archives_decode_through_their_block_chains() {
        let plain = decode("t1");
        assert_eq!(plain.len(), 8192);
        for name in ["multi", "crc32", "nocheck", "sha256"] {
            assert_eq!(decode(name), plain, "{name} decoded differently");
        }
        // BCJ and Delta were made from another payload; both filters must
        // reproduce it, and it is the one that starts like an executable.
        let filtered = decode("bcj");
        assert_eq!(filtered.len(), 8192);
        assert_eq!(decode("delta"), filtered, "delta decoded differently");
        assert!(filtered.starts_with(b"MZ"));
    }

    /// The fuzz target's invariants hold on what the real xz CLI writes, so
    /// a panic there is the input's doing, never the target's.
    #[test]
    fn the_fuzz_entry_accepts_real_archives() {
        for name in [
            "t1", "multi", "uneven", "crc32", "nocheck", "sha256", "bcj", "delta",
        ] {
            fuzz_container(fixture(name), 64 << 20);
        }
        fuzz_container(fixture("multistream"), 64 << 20);
    }

    #[test]
    fn uneven_blocks_decode_to_the_whole_payload() {
        let out = decode("uneven");
        assert_eq!(out.len(), 29_491_200);
        assert!(out.iter().enumerate().all(|(i, b)| *b == (i % 256) as u8));
    }
}
