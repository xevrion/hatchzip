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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};
use lzma_rust2::Lzma2Reader;
use lzma_rust2::filter::{bcj::BcjReader, delta::DeltaReader};
use sha2::{Digest, Sha256};

use super::accounted::{Accounted, Notes};
use super::raw::{self, Body, Raw};
use super::storage::{Reader, Reads, Storage};
use super::targz::{self, CodecKind, Event, Feed, Profile, StreamPoint, TarAt};
use super::xz::{Block, Check, Filter, Xz};
use super::{
    Format, Item, Kind, Opened, Sink, SolidStream, SolidWalker, Unit, Unsupported, Worker,
};
use crate::journal::Resume;

mod inside;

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

/// The most threads that decode blocks ahead of the walk ([`Ahead`]). How
/// much memory they may take is `platform::DECODE_AHEAD_BYTES`.
const AHEAD_THREADS: usize = 8;

/// A block decoded ahead is published, and handed out, this much at a time.
/// The walk never waits on its worker for more than this much decoding,
/// the same step the engine's stop requests were checked at before.
const AHEAD_PIECE: usize = 1 << 20;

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

    /// The check so far as one number, for a point inside a block: the
    /// CRC-32 or the CRC-64's running state. 0 for the kinds a point inside
    /// a block is never taken with.
    fn value(&self) -> u64 {
        match self {
            Running::Crc32(h) => u64::from(h.clone().finalize()),
            Running::Crc64(h) => h.state,
            Running::Sha256(_) | Running::None => 0,
        }
    }

    /// The check of a block whose output so far came to `value` (see
    /// [`Self::value`]).
    fn resumed(check: Check, value: u64) -> Result<Self> {
        Ok(match check {
            Check::Crc32 => {
                let crc = u32::try_from(value).map_err(|_| {
                    anyhow!(
                        "the journal's resume point is inconsistent; the archive will not be \
                         modified"
                    )
                })?;
                Running::Crc32(crc32fast::Hasher::new_with_initial(crc))
            }
            Check::Crc64 => Running::Crc64(Crc64 { state: value }),
            _ => bail!(
                "the journal's resume point is inside a block whose check cannot be \
                 carried; the archive will not be modified"
            ),
        })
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
                // exactly the blocks before it, and for a point inside a
                // block what the block gave before the point too.
                let block = r.stream.as_ref().map_or(0, |s| s.block) as usize;
                let inside = solid.resumed_inside().map_or(0, |p| p.out);
                let before = solid.xz.streams.first().map_or(0, |s| {
                    s.blocks
                        .iter()
                        .take(block)
                        .map(|b| b.uncomp_len)
                        .sum::<u64>()
                        + inside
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
                mtime: solid.storage.modified(),
            },
        });
        Ok(solid)
    }

    /// Walks the whole of what `from` leaves, or the whole archive.
    pub fn walk(&self, from: Option<&Resume>) -> Result<Walker> {
        Walker::new(self, from)
    }

    /// The one block of a one-block stream, when points can be taken
    /// inside it.
    fn one_block(&self) -> Option<(&Block, Check)> {
        let stream = self.xz.streams.first()?;
        match stream.blocks.as_slice() {
            [b] => Some((b, stream.check)),
            _ => None,
        }
    }

    /// The dictionary a fresh walk decodes the stream's one block with,
    /// taking points inside it, or `None` where it takes none.
    fn inside_dict(&self) -> Option<u32> {
        let (b, check) = self.one_block()?;
        inside::usable(b, check).ok()
    }

    /// The resumed run's point, if it is inside the block.
    fn resumed_inside(&self) -> Option<&targz::Inside> {
        self.from.as_ref()?.stream.as_ref()?.inside.as_ref()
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
    // A point inside the block decodes only with the patched lzma-rust2. A
    // build without it (crates.io's, as `cargo install` makes) says so
    // rather than reporting damage.
    if !cfg!(lzma_snapshot)
        && from
            .and_then(|r| r.stream.as_ref())
            .is_some_and(|s| s.inside.is_some())
    {
        return Err(anyhow::Error::new(Unsupported(anyhow!(
            "the journal's resume point is inside an xz block, which this build cannot resume \
             from; complete the extraction with the build that started it"
        ))))
        .with_context(|| format!("checking {name} (nothing was changed)"));
    }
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
                super::Damaged::unless_over_budget(e)
            }
        })
        .with_context(|| format!("checking {name} (nothing was changed)"))?;
    solid.profile = profile;
    // Points inside the one block keep their decoder state in two snapshot
    // files, which the space plan counts.
    let dict = solid
        .resumed_inside()
        .map(|p| p.dict)
        .or_else(|| solid.inside_dict());
    if let (Some(dict), Some((b, _))) = (dict, solid.one_block()) {
        solid.profile.side = inside::side(dict, b);
    }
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

    fn accounted(&self, _units: &[Unit]) -> Result<Option<Accounted>> {
        let len = self.solid.storage.original_len();
        Ok(self.solid.profile.notes.of_stream(len))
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
            // Points inside the block let it be freed as it decodes.
            (true, false) if self.solid.resumed_inside().is_some() => return None,
            (true, false) => match self.solid.one_block().map(|(b, c)| inside::usable(b, c)) {
                Some(Ok(_)) => return None,
                Some(Err(why)) if !why.is_empty() => format!(
                    "the archive's whole {what} is inside one xz block{why}, so nothing of the \
                     archive can be freed as it is extracted"
                ),
                _ => format!(
                    "the archive's whole {what} is inside one xz block, so nothing of the \
                     archive can be freed as it is extracted"
                ),
            },
            (true, true) => format!(
                "the archive's whole {what} is inside one xz block and its blocks carry no \
                 check, so nothing of it can be freed as it is extracted"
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
    fn build(b: &Block, mut r: Reader, stop: Option<Arc<AtomicBool>>) -> Result<Stage> {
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
                    let dict = dict_for(dict_size, b);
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

/// The dictionary a block's LZMA2 decoder allocates. No block borrows from
/// the blocks before it, so no back reference reaches past its own output:
/// the declared dictionary is an upper bound, and a block of a few KiB does
/// not need (or deserve) a gigabyte of it.
fn dict_for(dict_size: u32, b: &Block) -> u32 {
    dict_size.min(b.uncomp_len.clamp(4 * 1024, u64::from(u32::MAX)) as u32)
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
    /// The block being handed out from [`Ahead`], and how much of it is
    /// handed out.
    taking: Option<(Arc<Slot>, usize)>,
    /// A one-block stream whose block has resume points inside it: the
    /// dictionary its decoder is made with. See [`inside`].
    inside_dict: Option<u32>,
    /// The decoder of such a block, in place of `stage`.
    inner: Option<inside::Inner>,
    /// A resumed run's point inside the block: the archive byte it is at,
    /// where the block's data ends, and what the journal recorded.
    resume_inside: Option<(u64, u64, targz::Inside)>,
}

/// Blocks decoded ahead of the walk by a small pool of threads, in order,
/// within `platform::DECODE_AHEAD_BYTES`: every queued block's output and
/// its decoder's dictionary count against it, the block being handed out
/// included, and a block that would not fit by itself is decoded on the
/// walk's thread as before.
///
/// A worker publishes its block [`AHEAD_PIECE`] at a time, and the walk
/// hands out exactly what the walk's own decoder would have: as much as
/// each read asks for, up to the block's end, since an LZMA2 read fills
/// its buffer or fails. It waits only for the bytes the read needs, and
/// the bytes that end a block only once the block's check has passed.
/// When a worker fails in any way, the walk's own decoder takes over at
/// the byte the walk has reached, so damage is found at the same byte and
/// reported the same way as without decoding ahead. Nothing ahead of the
/// walk is ever freed: punches stop at the header of the block the walk is
/// about to read.
struct Ahead {
    /// From the block being handed out on, in order: block index, what it
    /// counts against the memory budget, and where its worker publishes.
    queue: VecDeque<(usize, u64, Arc<Slot>)>,
    /// The next block to queue.
    next: usize,
    /// Where workers take their blocks from; `None` until the first one.
    send: Option<mpsc::Sender<Task>>,
    workers: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    storage: Arc<Storage>,
    check: Check,
}

/// A block for a worker.
struct Task {
    block: Block,
    slot: Arc<Slot>,
}

/// What a worker has decoded of one block so far.
#[derive(Default)]
struct Slot {
    got: Mutex<Got>,
    changed: Condvar,
}

#[derive(Default)]
struct Got {
    data: Vec<u8>,
    /// `Some(true)` once the whole block is in `data` and its check passed,
    /// `Some(false)` once the worker has stopped short of that.
    end: Option<bool>,
    /// What the worker read of the archive for the block, its check
    /// included, set with `end`.
    read: u64,
}

impl Slot {
    fn publish(&self, piece: &[u8], end: Option<bool>) {
        let mut got = self.got.lock().unwrap_or_else(PoisonError::into_inner);
        got.data.extend_from_slice(piece);
        got.end = got.end.or(end);
        self.changed.notify_all();
    }

    fn finish(&self, whole: bool, read: u64) {
        let mut got = self.got.lock().unwrap_or_else(PoisonError::into_inner);
        got.read = read;
        got.end = got.end.or(Some(whole));
        self.changed.notify_all();
    }
}

/// What a block decoded ahead holds in memory at most: its output and its
/// decoder's dictionary.
fn ahead_cost(b: &Block) -> u64 {
    let dict = b.filters.iter().fold(0, |d, f| match *f {
        Filter::Lzma2 { dict_size } => d + u64::from(dict_for(dict_size.min(MAX_DICT), b)),
        _ => d,
    });
    b.uncomp_len + dict
}

impl Ahead {
    fn new(storage: Arc<Storage>, check: Check) -> Self {
        Self {
            queue: VecDeque::new(),
            next: 0,
            send: None,
            workers: Vec::new(),
            stop: Arc::new(AtomicBool::new(false)),
            storage,
            check,
        }
    }

    /// Queues blocks from `from` on, while memory allows.
    fn top_up(&mut self, blocks: &[Block], from: usize) {
        self.next = self.next.max(from);
        let budget = crate::platform::DECODE_AHEAD_BYTES;
        let mut held: u64 = self.queue.iter().map(|q| q.1).sum();
        while self.queue.len() <= AHEAD_THREADS {
            let Some(b) = blocks.get(self.next) else {
                return;
            };
            let cost = ahead_cost(b);
            if !b.validated || b.uncomp_len == 0 || held + cost > budget {
                return;
            }
            if self.send.is_none() && !self.start(cost) {
                return;
            }
            let slot = Arc::new(Slot::default());
            let task = Task {
                block: b.clone(),
                slot: slot.clone(),
            };
            if self.send.as_ref().is_none_or(|s| s.send(task).is_err()) {
                return;
            }
            self.queue.push_back((self.next, cost, slot));
            held += cost;
            debug_assert!(held <= budget);
            self.next += 1;
        }
    }

    /// Starts the pool: as many workers as cores, at most [`AHEAD_THREADS`],
    /// and no more than blocks of `cost` fit in memory at once.
    fn start(&mut self, cost: u64) -> bool {
        let fit = (crate::platform::DECODE_AHEAD_BYTES / cost.max(1)).max(1) as usize;
        let n = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(AHEAD_THREADS)
            .min(fit);
        let (send, take) = mpsc::channel::<Task>();
        let take = Arc::new(Mutex::new(take));
        for _ in 0..n {
            let (take, storage, stop, check) = (
                take.clone(),
                self.storage.clone(),
                self.stop.clone(),
                self.check,
            );
            let spawned = std::thread::Builder::new()
                .name("xz blocks".into())
                .spawn(move || work(&take, &storage, &stop, check));
            match spawned {
                Ok(h) => self.workers.push(h),
                // No thread, no harm: the walk decodes the blocks itself.
                Err(_) => break,
            }
        }
        if self.workers.is_empty() {
            return false;
        }
        self.send = Some(send);
        true
    }

    /// Where block `block` is being decoded, if it was queued. Blocks
    /// before it are no longer wanted.
    fn slot(&mut self, block: usize) -> Option<Arc<Slot>> {
        while self.queue.front().is_some_and(|q| q.0 < block) {
            self.queue.pop_front();
        }
        self.queue
            .front()
            .filter(|q| q.0 == block)
            .map(|q| q.2.clone())
    }

    /// The block being handed out is done with.
    fn done(&mut self, block: usize) {
        if self.queue.front().is_some_and(|q| q.0 == block) {
            self.queue.pop_front();
        }
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        // No thread outlives the walk: a run that stops early may delete or
        // truncate the archive right after.
        self.stop.store(true, Ordering::Relaxed);
        self.send = None;
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

/// A worker: decodes the blocks it is given until the walk is dropped.
fn work(
    take: &Mutex<mpsc::Receiver<Task>>,
    storage: &Arc<Storage>,
    stop: &Arc<AtomicBool>,
    check: Check,
) {
    loop {
        let task = {
            let take = take.lock().unwrap_or_else(PoisonError::into_inner);
            take.recv()
        };
        let Ok(task) = task else {
            return;
        };
        if stop.load(Ordering::Relaxed) {
            task.slot.finish(false, 0);
            continue;
        }
        let reads = Arc::new(Reads::default());
        let whole = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decode_published(&task.block, storage, &reads, check, stop, &task.slot)
        }));
        task.slot
            .finish(whole.unwrap_or(false), reads.done.load(Ordering::Relaxed));
    }
}

/// Decodes one block into `slot`, a piece at a time, through a reader that
/// counts nowhere. Whether it came out whole with its check passed.
fn decode_published(
    b: &Block,
    storage: &Arc<Storage>,
    reads: &Arc<Reads>,
    check: Check,
    stop: &Arc<AtomicBool>,
    slot: &Slot,
) -> bool {
    let Ok(mut stage) = Stage::build(b, storage.reader_apart(reads.clone()), Some(stop.clone()))
    else {
        return false;
    };
    let mut running = Running::new(check);
    let mut piece = vec![0u8; AHEAD_PIECE];
    let mut left = b.uncomp_len;
    // Its exact size up front: grown a piece at a time, a block would
    // briefly take twice its size at every doubling.
    slot.got
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .data
        .reserve_exact(left as usize);
    while left > 0 {
        let want = left.min(AHEAD_PIECE as u64) as usize;
        match stage.read(&mut piece[..want]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                running.update(&piece[..n]);
                slot.publish(&piece[..n], None);
                left -= n as u64;
            }
        }
    }
    match check {
        Check::None => true,
        Check::Crc32 | Check::Crc64 | Check::Sha256 => {
            stored_check(storage.reader_apart(reads.clone()), b, check)
                .is_ok_and(|s| s == running.finish())
        }
        Check::Other { .. } => false,
    }
}

/// The check bytes the container stores after a block.
fn stored_check(mut r: Reader, b: &Block, check: Check) -> io::Result<Vec<u8>> {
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
            taking: None,
            inside_dict: None,
            inner: None,
            resume_inside: None,
        }
    }

    /// Takes points inside the stream's one block too, decoding it with a
    /// dictionary of `dict`. Nothing is decoded ahead: there is one block.
    fn inside(mut self, dict: u32) -> Self {
        self.inside_dict = Some(dict);
        self
    }

    /// Decodes blocks on other threads ahead of the walk. For a walk over
    /// the whole stream; reading a few bytes off the front would only waste
    /// the work.
    fn decoding_ahead(mut self) -> Self {
        self.ahead = Some(Ahead::new(self.storage.clone(), self.check));
        self
    }

    /// Hands out the next bytes of a block decoded ahead: exactly what the
    /// walk's own decoder would. `None` once the worker has failed short of
    /// those bytes, for the walk's decoder to take over at `at`.
    fn take(&mut self, buf: &mut [u8]) -> Option<usize> {
        let (slot, at) = self.taking.as_mut()?;
        let len = self.blocks[self.block].uncomp_len as usize;
        let n = (len - *at).min(buf.len());
        let ends = *at + n == len;
        let mut got = slot.got.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let have = got.data.len() >= *at + n;
            match got.end {
                // The bytes that end the block go out with its check passed.
                Some(true) => break,
                Some(false) if !have || ends => return None,
                _ if have && !ends => break,
                _ => {}
            }
            got = slot
                .changed
                .wait(got)
                .unwrap_or_else(PoisonError::into_inner);
        }
        buf[..n].copy_from_slice(&got.data[*at..*at + n]);
        let read = got.read;
        drop(got);
        // The progress counts the block's compressed bytes as its output
        // goes out, and with its last byte what its worker read in all.
        let b = &self.blocks[self.block];
        let packed = |out: usize| b.comp_len * out as u64 / len as u64;
        let counted = if ends {
            read.saturating_sub(packed(*at))
        } else {
            packed(*at + n) - packed(*at)
        };
        self.storage
            .reads()
            .done
            .fetch_add(counted, Ordering::Relaxed);
        *at += n;
        self.left -= n as u64;
        Some(n)
    }

    /// The worker of the block being handed out failed: the walk's own
    /// decoder decodes it again up to where the walk is, takes back what
    /// was counted of it, and goes on from there.
    fn take_over(&mut self) -> Result<()> {
        let (_, at) = self.taking.take().expect("a block decoded ahead");
        let b = &self.blocks[self.block];
        let len = b.uncomp_len as usize;
        let counted = b.comp_len * at as u64 / len as u64;
        // `fetch_update` is deprecated from Rust 1.99, and `try_update`, its
        // new name, needs 1.95, past the 1.93 this crate supports.
        let reads = self.storage.reads();
        let mut d = reads.done.load(Ordering::Relaxed);
        while let Err(now) = reads.done.compare_exchange_weak(
            d,
            d.saturating_sub(counted),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            d = now;
        }
        let mut stage = Stage::build(b, self.storage.reader(None), None)?;
        self.running = Running::new(self.check);
        let mut skip = vec![0u8; AHEAD_PIECE.min(at.max(1))];
        let mut done = 0;
        while done < at {
            let want = (at - done).min(skip.len());
            let n = stage
                .read(&mut skip[..want])
                .with_context(|| format!("decoding the archive's block {}", self.block + 1))?;
            if n == 0 {
                bail!(
                    "the archive's block {} decodes {} bytes short of what its container says; \
                     it is damaged",
                    self.block + 1,
                    len - done
                );
            }
            self.running.update(&skip[..n]);
            done += n;
        }
        self.stage = Some(stage);
        Ok(())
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
                let stored =
                    stored_check(self.storage.reader(None), b, self.check).with_context(|| {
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
        self.inner = None;
        self.block += 1;
        self.ended = self.block == self.blocks.len();
        Ok(())
    }

    /// Starts the block with points inside it: from its start, or from the
    /// resumed run's point.
    fn start_inside(&mut self, dict: u32) -> Result<()> {
        let b = &self.blocks[self.block];
        match self.resume_inside.take() {
            Some((from, end, point)) => {
                self.inner = Some(inside::Inner::resumed(&self.storage, from, end, &point)?);
                self.running = Running::resumed(self.check, point.check)?;
                self.left = b.uncomp_len - point.out;
            }
            None => {
                anyhow::ensure!(
                    b.validated,
                    "the journal's resume point names a block this archive no longer holds \
                     whole, and will not be modified"
                );
                let end = b.data_off + b.comp_len;
                self.inner = Some(inside::Inner::fresh(&self.storage, b.data_off, end, dict)?);
                self.running = Running::new(self.check);
                self.left = b.uncomp_len;
            }
        }
        Ok(())
    }
}

impl Feed for XzFeed {
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Some(dict) = self.inside_dict {
            loop {
                if self.inner.is_none() {
                    if self.block == self.blocks.len() {
                        self.ended = true;
                        return Ok(0);
                    }
                    self.start_inside(dict)?;
                }
                if self.left == 0 {
                    let mut extra = [0u8; 1];
                    let n = self
                        .inner
                        .as_mut()
                        .expect("the block's decoder was just made")
                        .fill(&mut extra)
                        .with_context(|| {
                            format!("decoding the archive's block {}", self.block + 1)
                        })?;
                    if n != 0 {
                        bail!(
                            "the archive's block {} decodes past what its container says; \
                             it is damaged",
                            self.block + 1
                        );
                    }
                    self.finish_block()?;
                    continue;
                }
                let want = self.left.min(buf.len() as u64) as usize;
                let n = self
                    .inner
                    .as_mut()
                    .expect("the block's decoder was just made")
                    .fill(&mut buf[..want])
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
                return Ok(n);
            }
        }
        loop {
            if self.stage.is_none() && self.taking.is_none() {
                let Some(b) = self.blocks.get(self.block) else {
                    self.ended = true;
                    return Ok(0);
                };
                anyhow::ensure!(
                    b.validated,
                    "the journal's resume point names a block this archive no longer holds \
                     whole, and will not be modified"
                );
                self.left = b.uncomp_len;
                let slot = self.ahead.as_mut().and_then(|a| {
                    a.top_up(&self.blocks, self.block);
                    a.slot(self.block)
                });
                match slot {
                    Some(slot) => self.taking = Some((slot, 0)),
                    None => {
                        let b = &self.blocks[self.block];
                        self.stage = Some(Stage::build(b, self.storage.reader(None), None)?);
                        self.running = Running::new(self.check);
                    }
                }
            }
            if self.taking.is_some() {
                match self.take(buf) {
                    Some(n) => {
                        if self.left == 0 {
                            // Its check passed before its last bytes went out.
                            self.taking = None;
                            if let Some(a) = self.ahead.as_mut() {
                                a.done(self.block);
                            }
                            self.block += 1;
                            self.ended = self.block == self.blocks.len();
                            if let Some(a) = self.ahead.as_mut() {
                                a.top_up(&self.blocks, self.block);
                            }
                        }
                        return Ok(n);
                    }
                    None => {
                        if let Some(a) = self.ahead.as_mut() {
                            a.done(self.block);
                        }
                        self.take_over()?;
                    }
                }
            }
            if self.left == 0 {
                let mut extra = [0u8; 1];
                let n = self
                    .stage
                    .as_mut()
                    .expect("the block's chain was just built")
                    .read(&mut extra)
                    .with_context(|| format!("decoding the archive's block {}", self.block + 1))?;
                if n != 0 {
                    bail!(
                        "the archive's block {} decodes past what its container says; \
                         it is damaged",
                        self.block + 1
                    );
                }
                self.finish_block()?;
                continue;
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
            return Ok(n);
        }
    }

    fn restartable(&self) -> bool {
        // Inside a block with points inside it: between two LZMA2 chunks,
        // with output of the block still to come (at its end the block's
        // check runs first, and then there is no block left).
        if let Some(inner) = &self.inner {
            return self.left > 0 && inner.restartable();
        }
        // A block's end is the only place the stream restarts from, and it
        // was just verified: the next block's header is intact. A block
        // with points inside it only ever reaches its start here, where
        // there is nothing to save.
        self.stage.is_none() && self.taking.is_none() && !self.ended
    }

    fn keep_state(&mut self, keep: super::Keep<'_>) -> Result<bool> {
        let check = self.running.value();
        match &mut self.inner {
            Some(inner) => inner.keep_state(keep, check, self.left),
            None => Ok(true),
        }
    }

    fn point(&self, tar_pos: u64, at: TarAt, written: u64) -> Result<Resume> {
        let b = self
            .blocks
            .get(self.block)
            .ok_or_else(|| anyhow!("the stream has no block a resume point could follow"))?;
        let (byte, inside) = match &self.inner {
            Some(inner) => {
                let (byte, inside) = inner.point()?;
                (byte, Some(inside))
            }
            None => (b.header_off, None),
        };
        Ok(Resume {
            member: None,
            unit: 0,
            written,
            // Points are at block headers or LZMA2 chunk headers, always
            // whole bytes.
            bit: byte * 8,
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
                inside,
                rar: None,
            })),
        })
    }

    fn point_byte(&self) -> Option<u64> {
        if self.ended {
            None
        } else if let Some(inner) = &self.inner {
            Some(inner.at())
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
            None => {
                let feed = XzFeed::new(
                    solid.storage.clone(),
                    stream.check,
                    stream.blocks.clone(),
                    0,
                );
                match solid.inside_dict() {
                    Some(dict) => feed.inside(dict),
                    None => feed.decoding_ahead(),
                }
            }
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
                            CodecKind::Rar => "a solid RAR, not a",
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
                        block.saturating_add(1)
                    );
                };
                if !matches!(s.at, TarAt::File { .. }) && r.written != 0 {
                    bail!(
                        "the journal's resume point claims a file is open where none is; \
                         the archive will not be modified"
                    );
                }
                let inconsistent = || {
                    anyhow!(
                        "the journal's resume point is inconsistent; the archive will not be \
                         modified"
                    )
                };
                match &s.inside {
                    None => {
                        if !b.validated || b.header_off != r.bit / 8 {
                            return Err(inconsistent());
                        }
                        XzFeed::new(
                            solid.storage.clone(),
                            stream.check,
                            stream.blocks.clone(),
                            block,
                        )
                        .decoding_ahead()
                    }
                    Some(point) => {
                        // Points inside a block are only taken in a stream
                        // of one block, between two of its chunks: after the
                        // block's first byte of data and before its last.
                        // Its header may be freed, so where its data ends
                        // and its check lies come from the index.
                        let (end, check_off) =
                            inside::data_end_and_check(b, stream.check).ok_or_else(inconsistent)?;
                        let from_byte = r.bit / 8;
                        let start = if b.validated {
                            b.data_off
                        } else {
                            b.header_off
                        };
                        if stream.blocks.len() != 1
                            || r.bit % 8 != 0
                            || from_byte <= start
                            || from_byte >= end
                            || point.out == 0
                            || point.out >= b.uncomp_len
                            // The one block starts the stream, so what it
                            // gave before the point is where the tar is.
                            || s.tar_pos != point.out
                            || point.dict > inside::MAX_DICT
                            || !point.xxh64.is_empty()
                            || (b.validated
                                && (b.data_off + b.comp_len != end
                                    || b.check_off != check_off
                                    || inside::usable(b, stream.check) != Ok(point.dict)))
                        {
                            return Err(inconsistent());
                        }
                        let mut blocks = stream.blocks.clone();
                        blocks[block].check_off = check_off;
                        let mut feed =
                            XzFeed::new(solid.storage.clone(), stream.check, blocks, block)
                                .inside(point.dict);
                        feed.resume_inside = Some((from_byte, end, point.clone()));
                        feed
                    }
                }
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

    fn limit(&mut self, budget: super::storage::Budget) {
        self.inner.limit(budget);
    }

    fn point(&self) -> Result<Resume> {
        self.point()
    }

    fn point_byte(&self) -> Option<u64> {
        self.point_byte()
    }

    fn keep_state(&mut self, keep: super::Keep<'_>) -> Result<bool> {
        self.inner.keep_state(keep)
    }

    fn notes(&self) -> Notes {
        self.inner.notes()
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
    /// Everything `feed` hands out, the size of each fill, and the error it
    /// stops at. Fills ask for varying sizes, as the tar parser's do.
    fn drain(feed: &mut XzFeed) -> (Vec<u8>, Vec<usize>, Option<String>) {
        let mut out = Vec::new();
        let mut sizes = Vec::new();
        let mut buf = vec![0u8; 3 << 20];
        let asks = [7000, 512, 1 << 20, 3 << 20, 1, 65536];
        for ask in asks.iter().cycle() {
            match feed.fill(&mut buf[..*ask]) {
                Ok(0) => return (out, sizes, None),
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    sizes.push(n);
                }
                Err(e) => return (out, sizes, Some(format!("{e:#}"))),
            }
        }
        unreachable!()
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
                let reads = storage.reads();
                let counted = |r: &super::super::storage::Reads| {
                    (
                        r.done.load(Ordering::Relaxed),
                        r.gaps.load(Ordering::Relaxed),
                    )
                };
                let start = counted(&reads);
                storage.expect_reads(0);
                let one = drain(&mut new());
                let one_counted = counted(&reads);
                storage.expect_reads(0);
                let ahead = drain(&mut new().decoding_ahead());
                let ahead_counted = counted(&reads);
                let one_counted = (one_counted.0, one_counted.1 - start.1);
                let ahead_counted = (ahead_counted.0, ahead_counted.1 - start.1 - one_counted.1);
                assert_eq!(one.2, ahead.2, "{name} variant {i}");
                assert!(one.0 == ahead.0, "{name} variant {i}: the bytes differ");
                assert_eq!(one.1, ahead.1, "{name} variant {i}: the fills differ");
                if i == 0 {
                    assert_eq!(one.2, None, "{name}");
                    assert_eq!(one.0, decode(name), "{name}");
                    // Only what the walk takes is counted, once.
                    assert_eq!(one_counted.0, ahead_counted.0, "{name}: progress");
                    assert_eq!(ahead_counted.1, one_counted.1, "{name}: gaps");
                } else if one.2.is_some() {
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
        // One byte is file data. A build that can save the decoder takes
        // points inside the block and frees it as it goes; one that cannot
        // refuses it.
        let why = o.format.refuses_in_place();
        assert_eq!(why.is_none(), cfg!(lzma_snapshot), "got: {why:?}");
        if let Some(why) = why {
            assert!(why.contains("one xz block"), "got: {why}");
        }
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

    /// A resumed run inside a block may have freed its header, so where the
    /// block's data ends and its check lies come from the index alone. They
    /// must be where the header says, for every block and check the real xz
    /// CLI wrote.
    #[test]
    fn the_index_alone_places_every_block_end_and_check() {
        for name in [
            "t1", "multi", "uneven", "crc32", "nocheck", "sha256", "bcj", "delta",
        ] {
            let xz = parse(name);
            let check = xz.streams[0].check;
            for b in &xz.streams[0].blocks {
                assert_eq!(
                    inside::data_end_and_check(b, check),
                    Some((b.data_off + b.comp_len, b.check_off)),
                    "{name}"
                );
            }
        }
    }

    /// Points inside a block need a CRC check, LZMA2 with no filter in
    /// front, and a dictionary within the cap; anything else says why.
    #[test]
    fn points_inside_a_block_are_taken_only_where_the_state_can_be_kept() {
        let one = |name| {
            let xz = parse(name);
            (xz.streams[0].blocks[0].clone(), xz.streams[0].check)
        };
        let (b, check) = one("t1");
        let usable = inside::usable(&b, check);
        assert_eq!(usable.is_ok(), cfg!(lzma_snapshot), "{usable:?}");
        if !cfg!(lzma_snapshot) {
            return;
        }
        let (bcj, c) = one("bcj");
        assert_eq!(
            inside::usable(&bcj, c),
            Err(" behind a BCJ or delta filter".into())
        );
        let (sha, c) = one("sha256");
        assert_eq!(inside::usable(&sha, c), Err(" checked with SHA-256".into()));
        assert_eq!(inside::usable(&b, Check::None), Err(String::new()));
        let mut big = b.clone();
        big.uncomp_len = 1 << 30;
        big.filters = vec![Filter::Lzma2 {
            dict_size: inside::MAX_DICT,
        }];
        assert_eq!(inside::usable(&big, check), Ok(inside::MAX_DICT));
        big.filters = vec![Filter::Lzma2 {
            dict_size: inside::MAX_DICT * 2,
        }];
        let why = inside::usable(&big, check).unwrap_err();
        assert!(why.contains("needs too much room to resume"), "{why}");
        // The space plan counts two files of the dictionary, or of the
        // block's output if that is smaller.
        assert_eq!(
            inside::side(inside::MAX_DICT, &big),
            2 * (u64::from(inside::MAX_DICT) + (64 << 10))
        );
        big.uncomp_len = 1000;
        assert_eq!(
            inside::side(inside::MAX_DICT, &big),
            2 * (1000 + (64 << 10))
        );
    }

    /// Which block a point is at is a number from the journal, named one
    /// higher in the refusal, as people count.
    #[test]
    fn a_point_at_the_last_block_a_number_can_name_is_refused() {
        let point: Resume = serde_json::from_str(
            r#"{"unit":0,"written":0,"bit":96,"crc":0,"stream":{"kind":"xz","member_start":false,"member_crc":0,"member_len":0,"window":"","block":18446744073709551615,"tar_pos":0,"at":"boundary"}}"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.xz");
        std::fs::write(&path, fixture("multi")).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let e = open(&storage, Some(&point)).err().unwrap();
        assert!(format!("{e:#}").contains("names"), "{e:#}");
    }

    /// A build without the patched lzma-rust2, handed a journal whose point
    /// is inside the block, says the build that started the run finishes
    /// it, and does not report the archive as damaged.
    #[cfg(not(lzma_snapshot))]
    #[test]
    fn a_build_without_the_fork_refuses_a_point_inside_the_block_as_unsupported() {
        let point: Resume = serde_json::from_str(
            r#"{"unit":0,"written":0,"bit":800,"crc":0,"stream":{"kind":"xz","member_start":false,"member_crc":0,"member_len":0,"window":"","tar_pos":7000,"at":"boundary","inside":{"out":7000,"check":1,"dict":65536,"slot":0,"len":3,"sha256":"00","next_len":0,"next_sha256":"00"}}}"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t1.xz");
        std::fs::write(&path, fixture("t1")).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let e = open(&storage, Some(&point)).err().unwrap();
        assert!(
            e.chain().any(|c| c.is::<super::super::Unsupported>()),
            "{e:#}"
        );
        assert!(!e.chain().any(|c| c.is::<super::super::Damaged>()), "{e:#}");
        assert!(
            format!("{e:#}").contains("complete the extraction with the build that started it"),
            "{e:#}"
        );
    }

    /// Builds a valid CRC-32 XZ stream containing one LZMA2 block per slice
    /// in `payloads` (empty slices become valid 0-byte uncompressed blocks).
    fn xz_with_blocks(payloads: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        let flags = [0x00u8, 0x01]; // CRC-32
        out.extend_from_slice(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]);
        out.extend_from_slice(&flags);
        out.extend_from_slice(&crc32fast::hash(&flags).to_le_bytes());

        let mut records: Vec<(u64, u64)> = Vec::new();
        for &payload in payloads {
            // 12-byte block header: 1 filter (LZMA2, 4 KiB dict), no stored sizes.
            let mut hdr = [0u8; 12];
            hdr[0] = 2; // (2 + 1) * 4 = 12 bytes
            hdr[1] = 0; // 1 filter
            hdr[2] = 0x21; // LZMA2
            hdr[3] = 1; // 1 property byte
            hdr[4] = 0; // dict = 4 KiB
            let crc = crc32fast::hash(&hdr[..8]);
            hdr[8..12].copy_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&hdr);

            let mut comp = Vec::new();
            if !payload.is_empty() {
                assert!(payload.len() <= 65536);
                let len_m1 = (payload.len() - 1) as u16;
                comp.push(0x01); // uncompressed chunk, reset dict
                comp.extend_from_slice(&len_m1.to_be_bytes());
                comp.extend_from_slice(payload);
            }
            comp.push(0x00); // LZMA2 end-of-payload marker
            let unpadded = (hdr.len() + comp.len() + 4) as u64;
            out.extend_from_slice(&comp);
            while !out.len().is_multiple_of(4) {
                out.push(0);
            }
            out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
            records.push((unpadded, payload.len() as u64));
        }

        let push_vli = |buf: &mut Vec<u8>, mut v: u64| {
            while v >= 0x80 {
                buf.push((v as u8) | 0x80);
                v >>= 7;
            }
            buf.push(v as u8);
        };
        let mut idx = vec![0x00];
        push_vli(&mut idx, records.len() as u64);
        for (unpadded, uncomp) in records {
            push_vli(&mut idx, unpadded);
            push_vli(&mut idx, uncomp);
        }
        while !idx.len().is_multiple_of(4) {
            idx.push(0);
        }
        let idx_crc = crc32fast::hash(&idx);
        idx.extend_from_slice(&idx_crc.to_le_bytes());
        let backward = ((idx.len() / 4) - 1) as u32;
        out.extend_from_slice(&idx);

        let mut footer_body = [0u8; 6];
        footer_body[..4].copy_from_slice(&backward.to_le_bytes());
        footer_body[4..6].copy_from_slice(&flags);
        out.extend_from_slice(&crc32fast::hash(&footer_body).to_le_bytes());
        out.extend_from_slice(&footer_body);
        out.extend_from_slice(b"YZ");
        out
    }

    #[test]
    fn empty_xz_block_decodes_cleanly() {
        for (name, payloads, want) in [
            ("empty-only", &[&b""[..]][..], b"".as_slice()),
            (
                "empty-then-data",
                &[&b""[..], &b"hello"[..]][..],
                b"hello".as_slice(),
            ),
            (
                "data-empty-data",
                &[&b"hi "[..], &b""[..], &b"there"[..]][..],
                b"hi there".as_slice(),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("{name}.xz"));
            std::fs::write(&path, xz_with_blocks(payloads)).unwrap();
            let storage = Arc::new(Storage::open(&path, false).unwrap());
            let xz = Xz::parse(&mut storage.reader(None), storage.original_len()).unwrap();
            let stream = xz.streams.into_iter().next().unwrap();
            let mut feed = XzFeed::new(storage, stream.check, stream.blocks, 0);
            let mut decoded = Vec::new();
            let mut buf = [0u8; 64];
            loop {
                let n = feed.fill(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                decoded.extend_from_slice(&buf[..n]);
            }
            assert_eq!(decoded, want, "{name}");
        }
    }
}
