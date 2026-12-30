//! A gzip-compressed tar is one compressed stream holding every entry, and a
//! gzip stream can only be decoded from the front. So unlike every other
//! format it is not split into units extracted from the end: the whole
//! archive is one unit, extracted front to back, and the engine frees the
//! compressed bytes behind the decoder by punching holes, at resume points
//! (see `Run::stream_solid` in the engine).
//!
//! [`Walker`] decodes the stream and parses the tar inside it into events,
//! and says where decoding can restart: at a deflate block boundary or a
//! gzip member's start that falls where the tar parser's state is simple to
//! write down. Opening the archive walks it once, start to end, before
//! anything is touched: that lists the entries, checks every gzip CRC-32 and
//! length, and measures how far the output runs ahead of the compressed
//! bytes, which the space check needs. A resumed run walks from its resume
//! point instead, since the bytes before it may be gone. The extraction
//! walks the same way with the same buffer sizes, so it meets exactly the
//! points the scan measured.
//!
//! The tar parser's own state machine is in [`TarStream`], driven by the
//! decoder hooks of [`Feed`]. `tarxz` runs the same thing over xz blocks,
//! so both compressed tars parse identically down to their events.

use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::accounted::{Accounted, Notes, header_notes, record_notes};
use super::resumable::{GzPoint, Gzip};
use super::storage::Storage;
use super::{
    Format, Item, Kind, Opened, Sink, SolidStream, SolidWalker, Unit, Worker, safe_unix_path,
};
use crate::folders;
use crate::journal::Resume;

pub const NAME: &str = "tar.gz";

/// A `.gz` that holds one file, not a tar: see [`super::raw`].
pub const RAW: &str = "gz";

/// Decoded output is handed out in pieces of at most this much.
pub(super) const BUF: usize = 1024 * 1024;

/// Long-name and pax records in front of one entry, together. GNU tar and
/// pax write a few hundred bytes; anything this large is refused.
pub(crate) const MAX_HEADER: u64 = 1024 * 1024;

/// The decoder's and the tar parser's state at a resume point, beyond the
/// bit position and output length the journal's [`Resume`] already holds.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StreamPoint {
    /// Which codec the point belongs to, so a journal can never be read as
    /// the wrong compressed tar's: a `.tar.xz` point says `xz`. Older
    /// tar.gz journals have no field and read as `gzip`, which was the only
    /// codec then.
    #[serde(default, skip_serializing_if = "CodecKind::is_gzip")]
    pub kind: CodecKind,
    /// Gzip or bzip2: the point is where a gzip member's or a bzip2
    /// stream's header begins, not a block boundary inside one. Written even
    /// at its default, and so are the three below: 0.1.8 reads this journal
    /// structure and has no defaults, so a field left out makes it report
    /// the journal as damaged. Only fields added after 0.1.8 may be omitted.
    #[serde(default)]
    pub member_start: bool,
    /// Gzip: CRC-32 and length of the member's output before the point,
    /// which its trailer is checked against.
    #[serde(default)]
    pub member_crc: u32,
    #[serde(default)]
    pub member_len: u64,
    /// Gzip: the member's last 32 KiB of output before the point, which
    /// deflate back-references may reach into. It is part tar headers and
    /// part several files, so unlike a single ZIP entry's window it can't
    /// be read back from one output file. Xz needs no window: a block
    /// borrows nothing from before it.
    #[serde(default, with = "hex")]
    pub window: Vec<u8>,
    /// Xz: which block of the stream the point is at, where its header
    /// begins. Zstd: how many frames preceded the point, so a resumed run
    /// still knows the stream had more than one. The pieces before it never
    /// need decoding again.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub block: u64,
    /// Bzip2: the stream's level digit and the combined CRC of its blocks
    /// before the point, which the stream trailer is checked against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined_crc: Option<u32>,
    /// Offset of the point in the uncompressed tar.
    pub tar_pos: u64,
    pub at: TarAt,
    /// Xz: the point is inside block `block`, between two LZMA2 chunks, and
    /// decoding goes on from a saved decoder state rather than from a block
    /// header. Zstd: the same inside the stream's one frame, between two of
    /// its blocks. Builds before it never write it, and a journal holding
    /// one is written as a version they refuse (see
    /// `journal::INSIDE_POINT_VERSION`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inside: Option<Inside>,
    /// Rar: the set's volumes, with what was freed of each. A journal with
    /// one is written as a version of its own (`journal::RAR_POINT_VERSION`).
    /// `inside` then holds the decoder's snapshot, and is left out where the
    /// files after the point need none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rar: Option<super::rar_volumes::Volumes>,
}

/// A point inside an xz block or a zstd frame: what the decoder needs
/// besides the archive bytes from the point on. See docs/how-it-works.md,
/// "Inside one xz block or zstd frame".
///
/// Two are equal when the journal would record them the same: `state_file`
/// is where a load found the snapshot, not part of the point. A held run
/// compares the journal it loaded with the one on the disk, parsed afresh,
/// and must find them the same.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Inside {
    /// The block's output before the point. 0 for a RAR.
    pub out: u64,
    /// The block's CRC-32 or CRC-64 over that output, which its stored
    /// check is compared with at the block's end. 0 for zstd, whose check
    /// is in `xxh64`, and for a RAR, whose files each have their own.
    pub check: u64,
    /// The LZMA2 dictionary size the decoder was made with, the zstd
    /// frame's window, or the RAR's. The header that names it lies before the point and
    /// may be freed. (A zstd snapshot carries the frame header too; this is
    /// what the space plan and the cap read without it.)
    pub dict: u32,
    /// Zstd: the frame's XXH64 state over the output before the point, which
    /// its stored checksum is compared with at the frame's end (see
    /// `tarzst::xxh64`). Empty for xz.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "hex")]
    pub xxh64: Vec<u8>,
    /// Which snapshot file holds the decoder state (`Paths::state`), and
    /// its length and SHA-256.
    pub slot: u8,
    pub len: u64,
    #[serde(with = "hex")]
    pub sha256: Vec<u8>,
    /// How much output the point was checked against when it was taken (a
    /// decoder restored from the file read back gave the same as the one
    /// that went on), and its SHA-256: a resumed decoder must give it too.
    pub next_len: u64,
    #[serde(with = "hex")]
    pub next_sha256: Vec<u8>,
    /// Where the snapshot file is, set when the journal is loaded. It is
    /// optional when inspecting a journal. RAR may select a verified
    /// mirror. The decoder checks the contents on restore. Never written
    /// into the journal.
    #[serde(skip)]
    pub state_file: Option<PathBuf>,
}

impl PartialEq for Inside {
    fn eq(&self, other: &Self) -> bool {
        // Every recorded field; `state_file` is left out on purpose.
        let Self {
            out,
            check,
            dict,
            xxh64,
            slot,
            len,
            sha256,
            next_len,
            next_sha256,
            state_file: _,
        } = self;
        *out == other.out
            && *check == other.check
            && *dict == other.dict
            && *xxh64 == other.xxh64
            && *slot == other.slot
            && *len == other.len
            && *sha256 == other.sha256
            && *next_len == other.next_len
            && *next_sha256 == other.next_sha256
    }
}

impl Eq for Inside {}

/// Which compressed-stream codec owns a resume point. The stream state it
/// carries belongs to exactly one; a point read under another kind is
/// refused, before anything is touched.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CodecKind {
    #[default]
    Gzip,
    Xz,
    Bzip2,
    Zstd,
    /// An LZMA2 block of a 7z archive. Nothing writes it yet.
    #[serde(rename = "7z")]
    SevenZ,
    /// A solid RAR, between two of its files.
    Rar,
}

impl CodecKind {
    pub fn is_gzip(&self) -> bool {
        *self == Self::Gzip
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Where the point falls in the tar.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TarAt {
    /// At the start of an entry's header records.
    Boundary,
    /// Inside the data of a regular file, which starts at `data_start` in
    /// the tar. How much of it is written is the resume point's `written`.
    File {
        path: PathBuf,
        size: u64,
        mode: Option<u32>,
        /// Seconds from 1970, negative before it.
        mtime: Option<i64>,
        /// What a pax archive's time has past that second, 0 in a journal
        /// of a version that did not keep it.
        #[serde(default, skip_serializing_if = "is_zero")]
        mtime_nanos: u32,
        data_start: u64,
    },
    /// Inside bytes that extract to nothing: padding, or the data of an
    /// entry that is not a regular file. `left` of them remain.
    Skip { left: u64 },
    /// Past the end-of-archive marker, where only zeros may follow.
    End,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// What a scan measured about the output, relative to where it started, in
/// bytes on disk (each file rounded up to 4 KiB).
#[derive(Clone, Debug, Default)]
pub struct Profile {
    /// Regular files, as they are written.
    pub files: u64,
    /// Links, made at the very end. Counted at their target's size, since
    /// they are copied where the filesystem has no hard links.
    pub links: u64,
    /// The most the files written so far ever exceed the compressed bytes
    /// consumed, at any point where decoding can restart. Negative while
    /// the output stays below the compressed size.
    pub lead: i128,
    /// The most file output between two consecutive such points, or
    /// between the start or end and the nearest one: how far the output can
    /// run ahead before anything can be freed.
    pub gap: u64,
    /// The snapshot files a stream with points inside an xz block or a
    /// zstd frame keeps next to its journal: two of the largest state it can
    /// save, one in force while the next is written. 0 for every other
    /// stream.
    pub side: u64,
    /// `lead` and `gap` are worked out, not measured: the scan's decoder
    /// had no points where a run that frees the archive takes them (inside
    /// a zstd frame).
    pub estimated: bool,
    pub notes: Notes,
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

pub enum Event<'a> {
    /// An entry begins. A regular file's data follows as `Data`, then
    /// `FileEnd`; `done` is how much of it an earlier run already wrote. For
    /// a symlink, `link` is its target.
    Entry {
        item: Item,
        link: Option<Vec<u8>>,
        done: u64,
    },
    Data(&'a [u8]),
    FileEnd,
    /// Decoding can restart right here; [`Walker::point`] describes how.
    Point,
    /// The tar ended, and so did the compressed stream, every check done.
    End,
}

/// The parser's state between events, shared by the tar.xz walker.
pub(super) enum State {
    /// Collecting an entry's header records.
    Header(Vec<u8>),
    File {
        item: Item,
        data_start: u64,
        left: u64,
        pad: u64,
    },
    Skip(u64),
    Trailer,
}

impl State {
    /// Whether the parser's state here can be written down in a
    /// [`StreamPoint`]. Inside an entry's header records it can't.
    pub(super) fn at_rest(&self) -> bool {
        match self {
            State::Header(held) => held.is_empty(),
            State::File { .. } | State::Skip(_) | State::Trailer => true,
        }
    }
}

/// The decoder hooks a [`TarStream`] needs from its compressed stream.
pub(super) trait Feed {
    /// Fills `buf` with more decoded bytes; 0 means the stream is over. A
    /// call returns at most enough bytes to reach somewhere a point falls.
    fn fill(&mut self, buf: &mut [u8]) -> Result<usize>;
    /// Whether the bytes the last [`fill`](Self::fill) ended at make a
    /// resume point.
    fn restartable(&self) -> bool;
    /// The resume point those bytes make, as the journal stores it. `at`
    /// and `written` describe where the tar got to, which the codec stores
    /// beside its own state.
    fn point(&self, tar_pos: u64, at: TarAt, written: u64) -> Result<Resume>;
    /// The archive byte a resume point here would restart in. Cheap, for
    /// the scan, which only measures.
    fn point_byte(&self) -> Option<u64>;
    /// See [`super::SolidWalker::keep_state`].
    fn keep_state(&mut self, _keep: super::Keep<'_>) -> Result<bool> {
        Ok(true)
    }
    /// Whether the compressed stream held something besides the data it
    /// decodes to.
    fn passed_over(&self) -> bool {
        false
    }
}

impl Feed for Gzip {
    fn passed_over(&self) -> bool {
        self.extra
    }

    fn fill(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.read(buf)
    }

    fn restartable(&self) -> bool {
        self.restart_bit().is_some()
    }

    fn point(&self, tar_pos: u64, at: TarAt, written: u64) -> Result<Resume> {
        let point = self
            .restart_point()?
            .ok_or_else(|| anyhow!("the compressed stream cannot be resumed here"))?;
        Ok(Resume {
            member: None,
            unit: 0,
            written,
            bit: point.bit,
            crc: 0,
            stream: Some(Box::new(StreamPoint {
                kind: CodecKind::Gzip,
                member_start: point.member_start,
                member_crc: point.crc,
                member_len: point.len,
                window: point.window,
                block: 0,
                level: None,
                combined_crc: None,
                tar_pos,
                at,
                inside: None,
                rar: None,
            })),
        })
    }

    fn point_byte(&self) -> Option<u64> {
        self.restart_bit().map(|(bit, _)| bit / 8)
    }
}

/// The tar parser a compressed stream feeds: it hands out the archive's
/// events and says where decoding can restart. The walk depends on nothing
/// but the stream, so a [`TarStream`] outlives whatever handle made it.
pub(super) struct TarStream<F: Feed> {
    feed: F,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    /// Offset in the tar of `buf[pos]`.
    tar_pos: u64,
    state: State,
    /// The decoder can restart where `buf` ends.
    restartable: bool,
    /// A file a resumed run continues, announced by the first event.
    resumed: Option<(Item, u64)>,
    notes: Notes,
    /// While what is skipped is a pax global header's data, that data so
    /// far, up to [`MAX_HEADER`] of it.
    global: Option<Vec<u8>>,
    /// Checked at every fill against everything decoded, which includes
    /// what no event reports: skipped entries, dropped headers and the
    /// trailer (see [`super::SolidWalker::limit`]).
    budget: Option<super::storage::Budget>,
}

impl<F: Feed> TarStream<F> {
    /// What the walk passed over so far; see [`Notes`].
    pub(super) fn notes(&self) -> Notes {
        Notes {
            unlisted: self.notes.unlisted || self.feed.passed_over(),
            ..self.notes
        }
    }

    fn begin(&mut self, held: &[u8]) -> Result<Option<Event<'static>>> {
        self.notes.add(header_notes(held));
        self.global = (held[held.len() - 512 + 156] == b'g').then(Vec::new);
        begin_entry(&mut self.tar_pos, &mut self.state, held)
    }

    /// Builds the tar side of a walk from `from`, or from the start. `from`
    /// must belong to `feed`'s kind of stream; the caller checks that.
    pub(super) fn new(feed: F, from: Option<&Resume>) -> Result<Self> {
        let (tar_pos, state, resumed) = match from {
            None => (0, State::Header(Vec::new()), None),
            Some(r) => {
                let s = r.stream.as_ref().ok_or_else(|| {
                    anyhow!("the journal's resume point does not belong to a compressed tar")
                })?;
                let (state, resumed) = resumed_state(s, r.written)?;
                // The position only grows from here, so it needs room to. No
                // tar comes near half of what a `u64` holds.
                if s.tar_pos > u64::MAX / 2 {
                    bail!(
                        "the journal's resume point is past the end of any tar; the archive \
                         will not be modified"
                    );
                }
                (s.tar_pos, state, resumed)
            }
        };
        Ok(Self {
            feed,
            buf: vec![0; BUF],
            pos: 0,
            len: 0,
            tar_pos,
            state,
            restartable: false,
            resumed,
            notes: Notes::default(),
            global: None,
            budget: None,
        })
    }

    /// See [`super::SolidWalker::limit`].
    pub(super) fn limit(&mut self, budget: super::storage::Budget) {
        self.budget = Some(budget);
    }

    /// Turns header records already held into an entry, when enough of them
    /// arrived to tell. `None` means more bytes are needed, the bytes are a
    /// zero block (the state moved to the trailer), or the entry extracts to
    /// nothing (the state moved past it).
    fn held_header(&mut self) -> Result<Option<Event<'static>>> {
        let State::Header(held) = &self.state else {
            return Ok(None);
        };
        match group(held)? {
            Group::Need(_) => Ok(None),
            Group::End => {
                self.state = State::Trailer;
                Ok(None)
            }
            Group::Complete => {
                let held = match std::mem::replace(&mut self.state, State::Header(Vec::new())) {
                    State::Header(held) => held,
                    _ => unreachable!("held_header saw a header state"),
                };
                self.begin(&held)
            }
        }
    }

    /// The next event. `Data` is at most `max` bytes.
    pub(super) fn next(&mut self, max: usize) -> Result<Event<'_>> {
        if let Some((item, done)) = self.resumed.take() {
            return Ok(Event::Entry {
                item,
                link: None,
                done,
            });
        }
        loop {
            match &self.state {
                State::File { left: 0, pad, .. } => {
                    self.state = State::Skip(*pad);
                    return Ok(Event::FileEnd);
                }
                State::Skip(0) => {
                    self.state = State::Header(Vec::new());
                    continue;
                }
                _ => {}
            }
            if self.pos == self.len {
                // A fill can end exactly after the last byte of a header
                // record. The bytes are all here, so finish the entry before
                // asking for more: otherwise a point at this offset is lost
                // and a frame or block boundary cannot be used.
                if let Some(event) = self.held_header()? {
                    return Ok(event);
                }
                if std::mem::take(&mut self.restartable) && self.state.at_rest() {
                    return Ok(Event::Point);
                }
                let n = self.feed.fill(&mut self.buf)?;
                if n == 0 {
                    return end_state(&self.state);
                }
                if self
                    .budget
                    .is_some_and(|b| b.exceeded(0, self.tar_pos.saturating_add(n as u64)))
                {
                    return Err(super::OverBudget.into());
                }
                self.pos = 0;
                self.len = n;
                self.restartable = self.feed.restartable();
            }
            let avail = (self.len - self.pos) as u64;
            match &mut self.state {
                State::File { left, .. } => {
                    let n = (*left).min(avail).min(max as u64) as usize;
                    *left -= n as u64;
                    self.pos += n;
                    self.tar_pos += n as u64;
                    return Ok(Event::Data(&self.buf[self.pos - n..self.pos]));
                }
                State::Skip(left) => {
                    let n = (*left).min(avail);
                    *left -= n;
                    let passed = &self.buf[self.pos..self.pos + n as usize];
                    match &mut self.global {
                        Some(records) if (records.len() as u64 + n) <= MAX_HEADER => {
                            records.extend_from_slice(passed);
                            if *left == 0 {
                                self.notes.add(record_notes(records, true));
                            }
                        }
                        // More than any records hold.
                        Some(_) => self.notes.unlisted = true,
                        None if self.notes.unlisted => {}
                        None => self.notes.unlisted = passed.iter().any(|&b| b != 0),
                    }
                    self.pos += n as usize;
                    self.tar_pos += n;
                }
                State::Trailer => {
                    if self.buf[self.pos..self.len].iter().any(|b| *b != 0) {
                        bail!(
                            "data follows the end of the tar archive inside the compressed \
                             stream, at offset {}; extraction refused",
                            self.tar_pos
                        );
                    }
                    self.pos = self.len;
                    self.tar_pos += avail;
                }
                State::Header(held) => match group(held)? {
                    Group::Need(k) => {
                        let n = (k as u64).min(avail) as usize;
                        held.extend_from_slice(&self.buf[self.pos..self.pos + n]);
                        self.pos += n;
                        self.tar_pos += n as u64;
                    }
                    Group::End => self.state = State::Trailer,
                    Group::Complete => {
                        let held = std::mem::take(held);
                        if let Some(event) = self.begin(&held)? {
                            return Ok(event);
                        }
                    }
                },
            }
        }
    }

    /// The resume point at the `Point` event just returned. Its `unit` is
    /// left for the engine to fill in.
    pub(super) fn point(&self) -> Result<Resume> {
        let (written, at) = match &self.state {
            State::Header(_) => (0, TarAt::Boundary),
            State::File {
                item, data_start, ..
            } => {
                let mtime = item.mtime.map(folders::to_epoch);
                (
                    self.tar_pos - data_start,
                    TarAt::File {
                        path: item.path.clone(),
                        size: item.size,
                        mode: item.mode,
                        mtime: mtime.map(|(secs, _)| secs),
                        mtime_nanos: mtime.map_or(0, |(_, nanos)| nanos),
                        data_start: *data_start,
                    },
                )
            }
            State::Skip(left) => (0, TarAt::Skip { left: *left }),
            State::Trailer => (0, TarAt::End),
        };
        self.feed.point(self.tar_pos, at, written)
    }

    /// The archive byte a resume point here would restart in. Cheap, for
    /// the scan, which only measures.
    pub(super) fn point_byte(&self) -> Option<u64> {
        self.feed.point_byte()
    }

    /// See [`super::SolidWalker::keep_state`].
    pub(super) fn keep_state(&mut self, keep: super::Keep<'_>) -> Result<bool> {
        self.feed.keep_state(keep)
    }
}

/// An entry's long-name, long-link and pax records together are over
/// [`MAX_HEADER`]. A refusal rather than damage: the records may well be
/// whole, there is just more of them than HatchZip holds in memory. `after`
/// is said after the reason, such as what a pipe run extracted before it.
#[derive(Debug, Default)]
pub(crate) struct HeaderTooLarge {
    pub(crate) after: String,
}

impl std::fmt::Display for HeaderTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reading the tar headers: an entry's header records exceed 1 MiB")?;
        f.write_str(&self.after)
    }
}

impl std::error::Error for HeaderTooLarge {}

pub(crate) enum Group {
    /// This many more bytes are needed to tell.
    Need(usize),
    /// The records end with an entry's own header.
    Complete,
    /// A zero block: the end of the archive.
    End,
}

/// Whether `held`, the records seen since the last entry ended, is a whole
/// entry header: any GNU long-name and long-link records and a pax record,
/// each with its data, then the entry's own header.
pub(crate) fn group(held: &[u8]) -> Result<Group> {
    let mut at = 0usize;
    loop {
        if held.len() < at + 512 {
            return Ok(Group::Need(at + 512 - held.len()));
        }
        let block = &held[at..at + 512];
        if block.iter().all(|b| *b == 0) {
            if at == 0 {
                return Ok(Group::End);
            }
            bail!("reading the tar headers: a long-name or pax record has no entry after it");
        }
        match block[156] {
            b'L' | b'K' | b'x' => {
                let size = ::tar::Header::from_byte_slice(block)
                    .entry_size()
                    .context("reading the tar headers")?;
                let next = (at as u64 + 512).saturating_add(size.saturating_add(511) & !511);
                if next > MAX_HEADER {
                    return Err(HeaderTooLarge::default().into());
                }
                at = next as usize;
            }
            _ => return Ok(Group::Complete),
        }
    }
}

/// Turns a complete set of header records into the entry they describe,
/// moving `state` past them and `tar_pos` to the data that follows. `None`
/// means the records describe nothing to extract, like padding.
pub(super) fn begin_entry(
    tar_pos: &mut u64,
    state: &mut State,
    held: &[u8],
) -> Result<Option<Event<'static>>> {
    let mut held = held.to_vec();
    super::tar::settle_label(&mut held);
    let last = &held[held.len() - 512..];
    if last[156] == b'S' {
        let name = ::tar::Header::from_byte_slice(last)
            .path_bytes()
            .into_owned();
        bail!(
            "'{}' is a sparse file, which is not supported",
            String::from_utf8_lossy(&name)
        );
    }
    let mut archive = ::tar::Archive::new(Cursor::new(&held));
    let mut entries = archive.entries().context("reading the tar headers")?;
    let mut e = entries
        .next()
        .ok_or_else(|| anyhow!("reading the tar headers: an entry is incomplete"))?
        .context("reading the tar headers")?;
    let size = super::tar::data_size(&mut e)?;
    let described = super::tar::describe(&mut e)?;
    let data_start = *tar_pos;
    let span = size
        .checked_next_multiple_of(512)
        .ok_or_else(|| anyhow!("reading the tar headers: an entry size is invalid"))?;
    Ok(match described {
        Some((item, _)) if item.kind == Kind::File => {
            *state = State::File {
                item: item.clone(),
                data_start,
                left: size,
                pad: span - size,
            };
            Some(Event::Entry {
                item,
                link: None,
                done: 0,
            })
        }
        Some((item, link)) => {
            *state = State::Skip(span);
            Some(Event::Entry {
                item,
                link,
                done: 0,
            })
        }
        None => {
            *state = State::Skip(span);
            None
        }
    })
}

/// Whether the stream can end with the parser in `state`: it takes the
/// end-of-archive marker, a final entry that GNU tar allows to have no
/// marker, or the trailer after it. Anything else ends the tar early.
///
/// The error says nothing about the archive's state: the scan that meets it
/// first runs before anything is touched and says so in its context, while
/// a walk during the run may already have freed the bytes behind it.
pub(super) fn end_state(state: &State) -> Result<Event<'static>> {
    match state {
        State::Trailer => Ok(Event::End),
        State::Header(held) if held.iter().all(|b| *b == 0) => Ok(Event::End),
        _ => bail!(
            "the tar archive inside the compressed stream ends early, so the archive is \
             incomplete; download or create it again"
        ),
    }
}

/// The part of the tar state of a resume point that comes before the
/// compressed data's offsets. For gzip, whether the point falls in a header
/// or the entry data, and how much was written.
pub(super) fn resumed_state(s: &StreamPoint, written: u64) -> Result<(State, Option<(Item, u64)>)> {
    Ok(match &s.at {
        TarAt::Boundary => (State::Header(Vec::new()), None),
        TarAt::Skip { left } => {
            if s.tar_pos.checked_add(*left).is_none() {
                bail!(
                    "the journal's resume point is inconsistent; the archive will not be modified"
                );
            }
            (State::Skip(*left), None)
        }
        TarAt::End => (State::Trailer, None),
        TarAt::File {
            path,
            size,
            mode,
            mtime,
            mtime_nanos,
            data_start,
        } => {
            let done = s.tar_pos.checked_sub(*data_start);
            let safe = safe_unix_path(&path.to_string_lossy()).as_ref() == Some(path);
            if done != Some(written) || written > *size || !safe {
                bail!(
                    "the journal's resume point is inconsistent; the archive will not be modified"
                );
            }
            if size.checked_next_multiple_of(4096).is_none() {
                bail!(
                    "the journal's resume point names a file too large to pad; the \
                         archive will not be modified"
                );
            }
            let span = size.checked_next_multiple_of(512).ok_or_else(|| {
                anyhow!(
                    "the journal's resume point names a file too large to pad; the \
                         archive will not be modified"
                )
            })?;
            if data_start.checked_add(span).is_none() {
                bail!(
                    "the journal's resume point is inconsistent; the archive will not be modified"
                );
            }
            let item = Item {
                path: path.clone(),
                size: *size,
                kind: Kind::File,
                mode: *mode,
                mtime: mtime.and_then(|secs| folders::from_epoch((secs, *mtime_nanos))),
            };
            let state = State::File {
                item: item.clone(),
                data_start: *data_start,
                left: size - written,
                pad: span - size,
            };
            (state, Some((item, written)))
        }
    })
}

/// Walks the archive from `from`, or from its start, listing what is left
/// and measuring it. Damage anywhere is found here, before anything is
/// touched.
pub struct Walker {
    inner: super::raw::Body<Gzip>,
}

impl Walker {
    fn new(
        storage: &Storage,
        from: Option<&Resume>,
        raw: Option<&super::raw::Raw>,
    ) -> Result<Self> {
        let reader = storage.reader(None);
        let end = storage.original_len();
        let gz = match from {
            None => Gzip::new(reader, end, &GzPoint::start())?,
            Some(r) => {
                let s = r.stream.as_ref().ok_or_else(|| {
                    anyhow!("the journal's resume point does not belong to a compressed tar")
                })?;
                if s.kind != CodecKind::Gzip {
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
                Gzip::new(
                    reader,
                    end,
                    &GzPoint {
                        bit: r.bit,
                        member_start: s.member_start,
                        crc: s.member_crc,
                        len: s.member_len,
                        window: s.window.clone(),
                    },
                )?
            }
        };
        Ok(Self {
            inner: super::raw::Body::new(gz, raw, from)?,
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

/// [`open`] for a `.gz` that holds one file instead of a tar.
pub fn open_raw(storage: &Arc<Storage>, from: Option<&Resume>) -> Result<Opened> {
    open_as(storage, from, true).map_err(super::raw::for_one_file)
}

/// Up to `max` bytes from the start of the decoded stream, every check met
/// on the way verified. What tells a tar from one compressed file; see
/// `super::sniff`.
pub(super) fn head(storage: &Storage, max: usize) -> Result<Vec<u8>> {
    let mut feed = Gzip::new(
        storage.reader(None),
        storage.original_len(),
        &GzPoint::start(),
    )?;
    super::tarxz::fill_head(&mut feed, max)
}

/// The one file a stream that is not a tar holds. The gzip container
/// does not say how long it is (a member's ISIZE is its length modulo 4
/// GiB), so a fresh run leaves the size to the scan,
/// which counts it as it decodes the stream with every check verified (see
/// [`super::raw::counted`]). A resumed run takes the size from its journal,
/// and the walk stops as damage if the stream ends anywhere else.
fn raw_of(storage: &Storage, from: Option<&Resume>) -> Result<super::raw::Raw> {
    match from {
        Some(r) => super::raw::resumed(r, None),
        None => Ok(super::raw::Raw {
            path: super::raw::output_name(storage.primary(), &[".gz"]),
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
        format: Box::new(TarGz { solid }),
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

struct TarGz {
    solid: Solid,
}

impl Format for TarGz {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(TarGzWorker { solid: &self.solid }))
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
struct TarGzWorker<'a> {
    solid: &'a Solid,
}

impl Worker for TarGzWorker<'_> {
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

/// Bytes as a hex string, which keeps the journal readable JSON.
pub(super) mod hex {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        let b = s.as_bytes();
        if !b.len().is_multiple_of(2) {
            return Err(D::Error::custom("odd-length hex string"));
        }
        b.chunks(2)
            .map(|pair| {
                let high = (pair[0] as char).to_digit(16);
                let low = (pair[1] as char).to_digit(16);
                match (high, low) {
                    (Some(h), Some(l)) => Ok((h * 16 + l) as u8),
                    _ => Err(D::Error::custom("a hex string holds 0-9 and a-f")),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gzipped tar of the given files, written by hand so the tests need
    /// no tar library.
    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut tar = Vec::new();
        for (name, data) in files {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..108].copy_from_slice(b"0000644\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].copy_from_slice(b"        ");
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data);
            tar.resize(tar.len().next_multiple_of(512), 0);
        }
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn a_tar_cut_off_inside_the_gzip_says_it_was_not_changed() {
        use std::io::{Read, Write};
        let whole = tar_gz(&[("a.txt", b"hello"), ("b.txt", b"world")]);
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(whole.as_slice())
            .read_to_end(&mut tar)
            .unwrap();
        // A whole gzip stream holding a tar that stops inside the second
        // entry's header.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar[..1024 + 100]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.tar.gz");
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let Err(error) = open(&storage, None) else {
            panic!("the cut-off tar was accepted");
        };
        let error = format!("{error:#}");
        assert!(error.contains("(nothing was changed)"), "{error}");
        assert!(
            error.contains(
                "the tar archive inside the compressed stream ends early, so the archive is \
                 incomplete; download or create it again"
            ),
            "{error}"
        );
    }

    fn names(job: &crate::engine::Job) -> Vec<String> {
        let items = job.units.iter().flat_map(|u| &u.items);
        items.map(|i| i.path.display().to_string()).collect()
    }

    /// The window lists an archive, then the run that follows opens it again
    /// for writing. Handing that open what the first pass measured means the
    /// compressed stream is decoded once, not twice.
    #[test]
    fn a_second_open_reuses_the_first_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.gz");
        std::fs::write(
            &path,
            tar_gz(&[("one.txt", b"first"), ("two.txt", b"second")]),
        )
        .unwrap();
        let reads = Arc::new(crate::archive::storage::Reads::default());
        reads.remember_scans();
        let listed = crate::engine::Job::open(&path, false, None, reads.clone()).unwrap();
        assert!(reads.done.load(std::sync::atomic::Ordering::Relaxed) > 0);
        drop(listed);
        let again = crate::engine::Job::open(&path, true, None, reads.clone()).unwrap();
        assert_eq!(
            reads.done.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the stream was decoded again"
        );
        assert_eq!(names(&again), ["one.txt", "two.txt"]);
    }

    /// A caller that did not ask to keep the pass (the command line) does
    /// not hold a second copy of the entry list.
    #[test]
    fn a_pass_is_not_kept_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.gz");
        std::fs::write(&path, tar_gz(&[("one.txt", b"first")])).unwrap();
        let reads = Arc::new(crate::archive::storage::Reads::default());
        drop(crate::engine::Job::open(&path, false, None, reads.clone()).unwrap());
        assert!(reads.scanned().is_none());
        drop(crate::engine::Job::open(&path, true, None, reads.clone()).unwrap());
        assert!(reads.done.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    /// A file that changed after it was listed is read again: the old
    /// listing says nothing about it.
    #[test]
    fn a_changed_archive_is_scanned_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.gz");
        std::fs::write(&path, tar_gz(&[("one.txt", b"first")])).unwrap();
        let reads = Arc::new(crate::archive::storage::Reads::default());
        reads.remember_scans();
        drop(crate::engine::Job::open(&path, false, None, reads.clone()).unwrap());

        // Same size and inode, only the modification time moved.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        drop(file);
        let job = crate::engine::Job::open(&path, true, None, reads.clone()).unwrap();
        assert!(reads.done.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert_eq!(names(&job), ["one.txt"]);
        drop(job);

        // Another archive under the same name lists as itself.
        let other = dir.path().join("b.tar.gz");
        std::fs::write(
            &other,
            tar_gz(&[("x.txt", b"1"), ("y.txt", b"2"), ("z.txt", b"3")]),
        )
        .unwrap();
        std::fs::rename(&other, &path).unwrap();
        let job = crate::engine::Job::open(&path, true, None, reads.clone()).unwrap();
        assert_eq!(names(&job), ["x.txt", "y.txt", "z.txt"]);
    }

    /// A window string that cuts a multi-byte character in half is refused
    /// with an error. Slicing by byte index panicked, and a journal is
    /// parsed before anything proves where it came from, so anyone who can
    /// put one next to an archive chose the crash.
    #[test]
    fn a_window_that_cuts_a_character_is_refused() {
        #[derive(Debug, serde::Deserialize)]
        struct Window {
            #[serde(with = "super::hex")]
            window: Vec<u8>,
        }
        let err = serde_json::from_str::<Window>(r#"{"window":"a€"}"#);
        assert!(err.is_err(), "a cut character was decoded: {err:?}");
        let err = serde_json::from_str::<Window>(r#"{"window":"zz"}"#);
        assert!(err.is_err(), "non-hex digits were decoded: {err:?}");
        // The ordinary form still round-trips.
        let w: Window = serde_json::from_str(r#"{"window":"00ff10"}"#).unwrap();
        assert_eq!(w.window, [0x00, 0xff, 0x10]);
    }

    /// 0.1.8 reads this journal structure and has no defaults for the gzip
    /// fields, so a point must write them even at their defaults. Only the
    /// fields added after it may stay out.
    #[test]
    fn a_gzip_point_writes_every_field_older_builds_read() {
        let point = StreamPoint {
            kind: CodecKind::Gzip,
            member_start: false,
            member_crc: 0,
            member_len: 0,
            window: Vec::new(),
            block: 0,
            level: None,
            combined_crc: None,
            tar_pos: 0,
            at: TarAt::Boundary,
            inside: None,
            rar: None,
        };
        let json = serde_json::to_value(&point).unwrap();
        for field in [
            "member_start",
            "member_crc",
            "member_len",
            "window",
            "tar_pos",
        ] {
            assert!(json.get(field).is_some(), "{field} missing from {json}");
        }
        assert!(json.get("kind").is_none(), "kind is new and stays out");
        assert!(json.get("block").is_none(), "block is new and stays out");
        assert!(json.get("level").is_none(), "level is new and stays out");
        assert!(
            json.get("combined_crc").is_none(),
            "combined_crc is new and stays out"
        );
    }

    /// The position only grows as the walk goes on, so a journal that puts
    /// the point near the end of what a `u64` holds is refused before
    /// anything is read.
    #[test]
    fn a_point_past_the_end_of_any_tar_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar.gz");
        std::fs::write(&path, tar_gz(&[("one.txt", b"first")])).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let resume = |tar_pos| Resume {
            member: None,
            unit: 0,
            written: 0,
            bit: 0,
            crc: 0,
            stream: Some(Box::new(StreamPoint {
                kind: CodecKind::Gzip,
                member_start: true,
                member_crc: 0,
                member_len: 0,
                window: Vec::new(),
                block: 0,
                level: None,
                combined_crc: None,
                tar_pos,
                at: TarAt::Boundary,
                inside: None,
                rar: None,
            })),
        };
        assert!(open(&storage, Some(&resume(0))).is_ok());
        let e = open(&storage, Some(&resume(u64::MAX))).err().unwrap();
        assert!(
            format!("{e:#}").contains("past the end of any tar"),
            "{e:#}"
        );
    }

    #[test]
    fn resumed_file_size_overflowing_4096_rounding_returns_error() {
        let overflow_size = u64::MAX - 511;
        let point = StreamPoint {
            kind: CodecKind::Gzip,
            member_start: true,
            member_crc: 0,
            member_len: 0,
            window: Vec::new(),
            block: 0,
            level: None,
            combined_crc: None,
            tar_pos: overflow_size,
            at: TarAt::File {
                path: PathBuf::from("huge.bin"),
                size: overflow_size,
                mode: None,
                mtime: None,
                mtime_nanos: 0,
                data_start: 0,
            },
            inside: None,
            rar: None,
        };
        let err = match resumed_state(&point, overflow_size) {
            Ok(_) => panic!("expected error for size = u64::MAX - 511"),
            Err(e) => e,
        };
        assert!(format!("{err:#}").contains("too large to pad"), "{err:#}");

        let max_valid = u64::MAX - 4095;
        let valid_point = StreamPoint {
            tar_pos: max_valid,
            at: TarAt::File {
                path: PathBuf::from("max_aligned.bin"),
                size: max_valid,
                mode: None,
                mtime: None,
                mtime_nanos: 0,
                data_start: 0,
            },
            ..point
        };
        assert!(resumed_state(&valid_point, max_valid).is_ok());

        // `data_start + span` overflows even when `size` fits 4096-byte rounding.
        let shifted = StreamPoint {
            tar_pos: 4096,
            at: TarAt::File {
                path: PathBuf::from("shifted.bin"),
                size: max_valid,
                mode: None,
                mtime: None,
                mtime_nanos: 0,
                data_start: 4096,
            },
            ..valid_point
        };
        assert!(resumed_state(&shifted, 0).is_err());

        // `TarAt::Skip` whose remaining bytes overflow `tar_pos`.
        let skip_overflow = StreamPoint {
            tar_pos: u64::MAX - 10,
            at: TarAt::Skip { left: 100 },
            ..shifted
        };
        assert!(resumed_state(&skip_overflow, 0).is_err());
    }
}
