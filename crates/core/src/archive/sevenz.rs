//! 7z keeps its header at the end, like ZIP, and stores its packed data as
//! blocks in order. A solid block is decoded from its start, so the unit is
//! the whole block, and it is freed once all its files are out.
//!
//! An LZMA2 block may hold chunks that reset the dictionary, where decoding
//! can start afresh. A large block that is LZMA2, alone or behind a BCJ or
//! Delta filter (`sevenz_filter`), and has such chunks can be extracted as a
//! stream ([`Format::solid_unit`]): front to back, by our own decoder in
//! `sevenz_walk`, while the engine frees its bytes behind the last chunk a
//! crash could restart at. Every other block is decoded whole by
//! sevenz-rust2, and freed once all its files are out.

use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveWriter, Block, BlockDecoder, Password, SIGNATURE_HEADER_SIZE,
};

use super::accounted::Accounted;
use super::lzma2;
use super::sevenz_filter;
use super::sevenz_walk;
use super::storage::{Reader, Storage, Tail};
use super::targz::Profile;
use super::{
    BlockRestarts, Format, Item, Kind, Opened, PasswordNeeded, Proof, Restarts, Sink, SolidStream,
    SolidWalker, Unit, Unmapped, Unsupported, Worker, WrongChecksum, WrongPassword,
    is_symlink_mode, safe_path,
};
use crate::fsutil;
use crate::journal::Resume;

/// Files with no data (directories, empty files) live only in the header.
/// They get a unit of their own that starts where the header does, so it's
/// done first and truncating it frees nothing that's still needed.
const NO_DATA: usize = usize::MAX;

const AES: &[u8] = &[0x06, 0xF1, 0x07, 0x01];
const BCJ2: &[u8] = &[0x03, 0x03, 0x01, 0x1B];

/// What an encoded header, one that is packed itself, starts with, and the
/// record after that, which says where its packed data is.
const ENCODED_HEADER: u8 = 0x17;
const PACK_INFO: u8 = 0x06;

struct SevenZ {
    storage: Arc<Storage>,
    archive: Archive,
    password: Password,
    checks: Checks,
    /// By block: its files, as the header numbers them.
    spans: Vec<Range<usize>>,
    /// The point a resumed run continues the block it names from.
    resume: Option<Resume>,
    /// By block: the stream it can be extracted as, worked out the first
    /// time the engine asks, since that reads the block's packed data.
    streams: Vec<OnceLock<Option<BlockStream>>>,
}

/// A block that is LZMA2, alone or behind a filter, with restart points,
/// extracted front to back: see [`Format::solid_unit`].
struct BlockStream {
    storage: Arc<Storage>,
    block: sevenz_walk::Block,
    profile: Profile,
    /// What the last walk that reached the end read between restart
    /// points: the engine's checking walk, which the extracting walk from
    /// the same place is then held to.
    sums: Arc<Mutex<Option<sevenz_walk::Sums>>>,
    /// A BCJ2 block's profile as the engine's checking walk measured it:
    /// where its points fall in the output only decoding says, so until
    /// then `profile` is an upper bound worked out from the header.
    measured: Arc<OnceLock<Profile>>,
}

impl SolidStream for BlockStream {
    fn profile(&self) -> &Profile {
        self.measured.get().unwrap_or(&self.profile)
    }

    fn walk(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
        // The packed data lies before the saved tail, as for the workers.
        let reader = self.storage.reader(None);
        let began = from.map_or(self.block.start, |r| r.bit / 8);
        // The engine walks the block once to check it, then again to
        // extract it. The first leaves what it read; the second, from the
        // same place, takes that and must read the same.
        let checked = self
            .sums
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|s| s.from == began);
        // A BCJ2 block reads its other streams beside MAIN.
        let sides = self
            .block
            .bcj2
            .as_ref()
            .map(|_| std::array::from_fn(|_| self.storage.reader(None)));
        let walker = sevenz_walk::Walker::with_sides(reader, sides, self.block.clone(), from)?;
        Ok(Box::new(match checked {
            Some(sums) => walker.expecting(sums.ranges),
            // The checking walk of a BCJ2 block also measures its profile.
            None if self.block.bcj2.is_some() => walker
                .recording(self.sums.clone())
                .measuring(self.measured.clone(), began),
            None => walker.recording(self.sums.clone()),
        }))
    }

    /// Nothing decoded the block when it was opened: the profile is worked
    /// out from its header and chunk map, so the engine checks it, walking
    /// it to its end, before any of it is freed.
    fn verified(&self) -> bool {
        false
    }

    /// A BCJ2 block frees MAIN only, from MAIN's start. 7-Zip puts MAIN
    /// first, so that is the block's start, but a block whose other streams
    /// come first keeps them.
    fn punch_floor(&self) -> Option<u64> {
        self.block.bcj2.as_ref().map(|_| self.block.start)
    }
}

/// The CRC-32 checks HatchZip makes itself, taken out of `archive` so that
/// sevenz-rust2 does not make them: see [`take_over_checks`].
struct Checks {
    /// By file, as the header numbers them: the CRC-32 the archive records.
    crcs: Vec<Option<u64>>,
    /// By block: what a failure to decode it proves, if its checks are here.
    proofs: Vec<Option<Proof>>,
}

/// Parses the archive. `point` is where a resumed run left a block it was
/// extracting as a stream; it is checked against the header before anything
/// is touched, and the files of that block before it are left out of the
/// block's unit, since the point claims them.
pub fn open(
    storage: &Arc<Storage>,
    tail: Option<Arc<Tail>>,
    password: Option<&str>,
    point: Option<&Resume>,
) -> Result<Opened> {
    use sevenz_rust2::Error;

    let resuming = tail.as_ref().map(|t| t.start);
    let mut reader = storage.reader(tail);
    let password = password.map_or_else(Password::empty, Password::new);
    // The header is read before anything is extracted or cut, so a fresh run
    // that fails here has not touched the archive. A resumed one has.
    let unreadable = |e: &Error| {
        let untouched = if resuming.is_none() {
            ". Nothing was modified"
        } else {
            ""
        };
        format!("this 7z archive cannot be read: {}{untouched}", describe(e))
    };
    let cut_short = || {
        let (untouched, next) = if resuming.is_none() {
            (". Nothing was modified", "; download")
        } else {
            ("", ". Download")
        };
        format!(
            "this 7z archive cannot be read: it was cut short, like a download that stopped \
             early or a split set missing its later parts{untouched}{next} it again, or put \
             every part of the set next to it"
        )
    };
    let archive = if holds_nothing(&mut reader) {
        Archive::default()
    } else {
        Archive::read(&mut reader, &password).map_err(|e| match e {
            Error::PasswordRequired => anyhow::Error::new(PasswordNeeded),
            // The header the start header points at lies past the end of the
            // data: the file is cut short, or a set is missing its later parts.
            // Matched by sevenz-rust2's own words; should they change, this is
            // read as damage instead, and the app asks for no part.
            // Damage, so front ends report it as such (exit 4); the engine
            // and the app still read it as cut short to ask for a later part.
            Error::Other(ref m) if m == NEXT_HEADER_OUT_OF_RANGE => {
                super::Damaged(anyhow::Error::new(super::CutShort(cut_short()))).into()
            }
            Error::BadSignature(_) | Error::UnsupportedVersion { .. } => anyhow!(unreadable(&e)),
            // sevenz-rust2 0.24.2 refuses a block with no packed stream while
            // reading the header; 0.24.1 let it through to our own checks. Both
            // are the same damage, so they read the same.
            Error::Other(m)
                if m == "Block has no packed streams"
                    || m == "no packed streams, can't read encoded header" =>
            {
                inconsistent()
            }
            // An encrypted header that won't parse is almost always the wrong
            // password; damage can't be told apart from it.
            _ if !password.is_empty() => anyhow::Error::new(WrongPassword),
            e => anyhow!(unreadable(&e)),
        })?
    };

    if archive.files.iter().any(|f| f.is_anti_item()) {
        bail!(
            "this 7z archive contains deletion records (anti-items), which HatchZip cannot \
             extract. The archive was not modified; 7-Zip can extract it"
        );
    }

    // Decoding finds an unknown method only when its block is reached, after
    // the blocks behind it were committed and their bytes freed. Refuse it
    // here instead, while the archive is still whole.
    refuse_unsupported_methods(&archive, resuming.is_none())?;

    let (starts, data_end) = block_starts(&archive)?;
    if resuming.is_none() {
        let end = archive_end(&mut reader)?;
        if archive.files.is_empty() && archive.blocks.is_empty() {
            refuse_unlisted_data(storage, &mut reader, end)?;
        } else {
            check_layout(&archive, &mut reader, data_end)?;
        }
        storage.refuse_parts_past(end)?;
    }
    let tail_start = resuming.unwrap_or(data_end);

    let mut covered = vec![false; archive.files.len()];
    let mut units = Vec::with_capacity(archive.blocks.len() + 1);
    let mut spans = Vec::with_capacity(archive.blocks.len());
    for (block, &start) in starts.iter().enumerate() {
        // Exactly the slice the decoder will walk, so items line up with
        // what it hands back.
        let first = archive.stream_map.block_first_file_index[block];
        let count = BlockDecoder::new(1, block, &archive, &password, &mut reader).entry_count();
        spans.push(first..first + count);
        let files = archive
            .files
            .get(first..first + count)
            .ok_or_else(inconsistent)?;
        let end = starts.get(block + 1).copied().unwrap_or(data_end);
        if start == end {
            // No packed bytes, so the block starts where the next one does,
            // and committing it would truncate that block's data. All it can
            // hold is empty files, which are made like those of no block.
            if files.iter().any(|f| f.size() > 0) {
                return Err(inconsistent());
            }
            continue;
        }
        covered[first..first + count].fill(true);
        let items = files.iter().map(item).collect::<Result<_>>()?;
        let encrypted = archive.blocks[block]
            .coders
            .iter()
            .any(|c| c.encoder_method_id() == AES);
        units.push(Unit {
            start,
            key: block,
            items,
            encrypted,
        });
    }
    let empty: Vec<Item> = archive
        .files
        .iter()
        .zip(&covered)
        .filter(|(_, covered)| !**covered)
        .map(|(f, _)| item(f))
        .collect::<Result<_>>()?;
    if !empty.is_empty() {
        units.push(Unit {
            start: tail_start,
            key: NO_DATA,
            items: empty,
            encrypted: false,
        });
    }

    if let Some(r) = point {
        trim_resumed(&archive, &mut reader, &mut units, r)?;
    }

    let mut archive = archive;
    let checks = take_over_checks(&mut archive, &spans);
    let streams = archive.blocks.iter().map(|_| OnceLock::new()).collect();
    Ok(Opened {
        name: "7z",
        format: Box::new(SevenZ {
            storage: storage.clone(),
            archive,
            password,
            checks,
            spans,
            resume: point.cloned(),
            streams,
        }),
        units,
        tail_start,
    })
}

/// Checks a resume point against the block it names, before anything is
/// touched, and leaves the files it claims out of that block's unit. Only
/// what the header and one archive byte can tell is checked here: the block
/// is LZMA2, alone or behind a filter (or as BCJ2's MAIN) whose state the
/// point holds, the point
/// lies in its packed data on a chunk that resets the dictionary, and it
/// falls in or between its files as the header lays them out. That the
/// chunks from there reach the block's end is checked when the block's
/// stream is made, which a resumed run asks for first.
fn trim_resumed(
    archive: &Archive,
    reader: &mut Reader,
    units: &mut [Unit],
    r: &Resume,
) -> Result<()> {
    let refuse = || anyhow!("the journal's resume point does not match the 7z archive");
    sevenz_walk::point_of(r)?;
    let unit = units
        .iter_mut()
        .find(|u| u.start == r.unit && u.key != NO_DATA)
        .ok_or_else(refuse)?;
    let (s, bcj2) = restartable(archive, unit.key).map_err(|_| refuse())?;
    let byte = r.bit / 8;
    if !r.bit.is_multiple_of(8) || byte < s.start || byte - s.start >= s.len {
        return Err(refuse());
    }
    let point = sevenz_walk::point_of(r)?;
    let fits = match s.filter {
        _ if bcj2.is_some() => sevenz_walk::lzma2_offset(r, true).is_some(),
        None => point.window.is_empty(),
        Some(kind) => sevenz_filter::Decoder::resume(kind, point.tar_pos, &point.window).is_ok(),
    };
    if !fits {
        return Err(refuse());
    }
    let mut control = [0u8];
    reader
        .seek(SeekFrom::Start(byte))
        .and_then(|_| reader.read_exact(&mut control))
        .context("reading the 7z archive")?;
    if !(control[0] == 0x01 || control[0] >= 0xE0) {
        return Err(refuse());
    }
    let done = sevenz_walk::first_left(&unit.items, r)?;
    unit.items.drain(..done);
    Ok(())
}

/// Whether a block in these methods fails to decode, once its decoder is
/// built, only when its data is damaged, and what such a failure looks
/// like ([`super::read_fault`]). Zstandard, Brotli and LZ4 can refuse valid
/// data while reading it, such as a window larger than the decoder allows,
/// and an encrypted block fails the same way with a wrong password, so
/// those are never taken for damaged. The decoders that are vouched for
/// can still run out of memory while reading, which they report as
/// something else than damaged data, except the bzip2 crate, which then
/// says its input ended early: a bzip2 block that ends early proves nothing.
fn vouched(block: &Block) -> Option<Proof> {
    use sevenz_rust2::EncoderMethod as Method;
    let filters = [
        Method::ID_DELTA,
        Method::ID_BCJ_X86,
        Method::ID_BCJ_PPC,
        Method::ID_BCJ_IA64,
        Method::ID_BCJ_ARM,
        Method::ID_BCJ_ARM64,
        Method::ID_BCJ_ARM_THUMB,
        Method::ID_BCJ_SPARC,
        Method::ID_BCJ_RISCV,
        Method::ID_BCJ2,
    ];
    let codecs = [
        Method::ID_COPY,
        Method::ID_LZMA,
        Method::ID_LZMA2,
        Method::ID_BZIP2,
        Method::ID_DEFLATE,
        Method::ID_PPMD,
    ];
    let ids = || block.coders.iter().map(|c| c.encoder_method_id());
    ids()
        .all(|id| filters.contains(&id) || codecs.contains(&id))
        .then(|| Proof {
            end: !ids().any(|id| id == Method::ID_BZIP2),
        })
}

/// Takes the CRC-32 checks of every block [`vouched`] for out of `archive`,
/// for [`Checked`] to make. sevenz-rust2's own check answers a mismatch in
/// place of the entry's last read, which loses the bytes of that read, and
/// fails every read after it, so one file with a wrong checksum would end
/// its whole block. A solid block whose decoder never faulted still decodes
/// after such a file, and each file after it has a checksum of its own to
/// be judged by.
///
/// A block is taken over only if every file with data in it has a checksum:
/// then its files' checks cover all of its output, and the block's own,
/// which sevenz-rust2 would report inside its last file, adds nothing. Any
/// other block of several files is left to sevenz-rust2 and never taken for
/// damaged. A block of one file stays with sevenz-rust2 as well, which
/// checks it as a whole however the archive records the checksum: that
/// check hands out every byte before it reports, and nothing follows the
/// file. `spans` gives the files of each block.
fn take_over_checks(archive: &mut Archive, spans: &[std::ops::Range<usize>]) -> Checks {
    let mut crcs = vec![None; archive.files.len()];
    let mut proofs = vec![None; archive.blocks.len()];
    for (block, span) in spans.iter().enumerate() {
        let Some(proof) = vouched(&archive.blocks[block]) else {
            continue;
        };
        let Some(files) = archive.files.get_mut(span.clone()) else {
            continue;
        };
        if files.iter().filter(|f| f.has_stream).count() == 1 {
            proofs[block] = Some(proof);
            continue;
        }
        if !files.iter().all(|f| f.has_crc || !f.has_stream) {
            continue;
        }
        for (file, crc) in files.iter_mut().zip(&mut crcs[span.clone()]) {
            if file.has_stream {
                *crc = Some(file.crc);
                file.has_crc = false;
            }
        }
        archive.blocks[block].has_crc = false;
        proofs[block] = Some(proof);
    }
    Checks { crcs, proofs }
}

/// An entry's data as the block's decoder hands it out, with its CRC-32
/// taken on the way. A mismatch is reported once every byte has been
/// handed on, as the error of the read that would have said the data is
/// over, and leaves the decoder under it as it is.
///
/// The check is settled as soon as the entry's last byte is out, and the
/// decoder is never asked for more. sevenz-rust2 reads one byte past the
/// last entry of a block to make sure nothing follows, which decodes the
/// end of the stream; a fault there belongs to no entry. It still fails
/// the block, after the entries are handed out, as an ordinary error.
struct Checked<'a> {
    data: &'a mut dyn Read,
    crc: crc32fast::Hasher,
    expected: u64,
    /// The bytes of the entry not handed out yet.
    left: u64,
    /// Whether the data ended, and then whether it matched.
    ended: Option<bool>,
    /// Whether the reader was told how the data ended.
    told: bool,
}

impl<'a> Checked<'a> {
    fn new(data: &'a mut dyn Read, expected: u64, size: u64) -> Self {
        Self {
            data,
            crc: crc32fast::Hasher::new(),
            expected,
            left: size,
            ended: None,
            told: false,
        }
    }

    /// Reads whatever the sink left unread, so the checksum is of the whole
    /// entry, and says whether it matched.
    fn finish(mut self) -> io::Result<()> {
        if self.told {
            // The sink read to the end and has dealt with what it was told.
            return Ok(());
        }
        let mut rest = [0u8; 8192];
        while self.read(&mut rest)? > 0 {}
        Ok(())
    }

    fn settle(&mut self) {
        self.ended =
            Some(self.left == 0 && u64::from(self.crc.clone().finalize()) == self.expected);
    }
}

impl Read for Checked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.ended.is_none() {
            let want = buf
                .len()
                .min(usize::try_from(self.left).unwrap_or(usize::MAX));
            let n = match want {
                0 => 0,
                _ => self.data.read(&mut buf[..want])?,
            };
            self.crc.update(&buf[..n]);
            self.left -= n as u64;
            if n == 0 || self.left == 0 {
                self.settle();
            }
            if n > 0 {
                return Ok(n);
            }
        }
        self.told = true;
        match self.ended {
            Some(true) => Ok(0),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, WrongChecksum)),
        }
    }
}

fn inconsistent() -> anyhow::Error {
    anyhow!(
        "this 7z archive's header is inconsistent, so the archive is damaged. Copy or download \
         it again; 7-Zip may still extract the entries it can read"
    )
}

/// Whether the start header is whole and points at a header of no bytes, as
/// 7-Zip writes an archive of nothing: 32 bytes, its signature and start
/// header. sevenz-rust2 reads it as one too since 0.28.0, and called the file
/// cut off before. Whether the file does end there is for
/// [`refuse_unlisted_data`] to say.
fn holds_nothing(reader: &mut Reader) -> bool {
    const SIGNATURE: [u8; 6] = *b"7z\xBC\xAF\x27\x1C";
    let mut start = [0u8; SIGNATURE_HEADER_SIZE as usize];
    if reader.seek(SeekFrom::Start(0)).is_err() || reader.read_exact(&mut start).is_err() {
        return false;
    }
    let crc = u32::from_le_bytes(start[8..12].try_into().expect("4 bytes"));
    start[..6] == SIGNATURE
        && start[6] == 0
        && crc32fast::hash(&start[12..]) == crc
        && start[20..28].iter().all(|&b| b == 0)
}

/// sevenz-rust2's words for a start header that points past the end of the
/// data.
const NEXT_HEADER_OUT_OF_RANGE: &str = "next header offset out of range";

/// A sevenz-rust2 error in plain words. Its `Display` prints the variant as
/// `Debug` does, brackets, bytes and all.
fn describe(e: &sevenz_rust2::Error) -> String {
    use sevenz_rust2::Error as E;
    match e {
        E::BadSignature(_) => "not a 7z archive".into(),
        E::UnsupportedVersion { major, minor } => {
            format!("it uses 7z format version {major}.{minor}, which this build does not read")
        }
        E::UnsupportedCompressionMethod(method) => {
            // sevenz-rust2 names a method it knows, and gives the bytes of
            // one it doesn't in brackets.
            let known = !method.is_empty() && !method.starts_with('[');
            let tool = extractor(known.then_some(method.as_str()));
            format!(
                "it uses compression method {method}, which this build does not decode; {tool} \
                 can extract it"
            )
        }
        E::ChecksumVerificationFailed | E::NextHeaderCrcMismatch | E::MaybeBadPassword(_) => {
            "damaged or the password is wrong".into()
        }
        E::Other(m) if m == NEXT_HEADER_OUT_OF_RANGE => "cut off".into(),
        E::Io(io, _) | E::FileOpen(io, _) if io.kind() == io::ErrorKind::UnexpectedEof => {
            "cut off".into()
        }
        E::Io(io, context) => with_context(context, io),
        E::FileOpen(io, name) => with_context(name, io),
        E::Other(m) | E::Unsupported(m) => m.to_string(),
        E::BadTerminatedStreamsInfo(_)
        | E::BadTerminatedUnpackInfo
        | E::BadTerminatedPackInfo(_)
        | E::BadTerminatedSubStreamsInfo
        | E::BadTerminatedHeader(_) => "its header is damaged".into(),
        E::ExternalUnsupported => {
            "its header is stored apart from it, which this build does not read".into()
        }
        E::MaxMemLimited { max_kb, actaul_kb } => {
            format!(
                "it needs {actaul_kb} KiB of memory to decode, more than the {max_kb} KiB allowed"
            )
        }
        E::PasswordRequired => "it needs a password".into(),
        E::FileNotFound => "a file it names was not found".into(),
        E::EntryLimitExceeded { max, actual } => {
            format!("it lists {actual} entries, more than the {max} allowed")
        }
        E::TotalSizeLimitExceeded { max, actual } => {
            format!("it holds {actual} bytes, more than the {max} allowed")
        }
    }
}

/// The OS error under a sevenz-rust2 I/O error, after what it was doing.
fn with_context(context: &str, io: &io::Error) -> String {
    // An error of sevenz-rust2's own, carried by a reader.
    let os = match io
        .get_ref()
        .and_then(|i| i.downcast_ref::<sevenz_rust2::Error>())
    {
        Some(inner) => describe(inner),
        None => io.to_string(),
    };
    if context.is_empty() {
        os
    } else {
        format!("{context}: {os}")
    }
}

/// Refuses a coder this build cannot decode, naming it. `fresh` says the
/// archive has not been touched yet, which a resumed run cannot claim.
fn refuse_unsupported_methods(archive: &Archive, fresh: bool) -> Result<()> {
    for coder in archive.blocks.iter().flat_map(|block| &block.coders) {
        let id = coder.encoder_method_id();
        if coder_supported(id) {
            continue;
        }
        return Err(Unsupported(unsupported_method(id, fresh)).into());
    }
    Ok(())
}

fn unsupported_method(id: &[u8], fresh: bool) -> anyhow::Error {
    let what = match sevenz_rust2::EncoderMethod::by_id(id) {
        Some(method) => format!("the {} compression method", method.name()),
        None => format!(
            "a compression method this build does not know ({})",
            id.iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    };
    let tool = extractor(sevenz_rust2::EncoderMethod::by_id(id).map(|m| m.name()));
    // A resumed run already freed what it extracted, so only a fresh one can
    // say nothing was modified. What is left opens in other tools once
    // `restore` gives it a header.
    let next = if fresh {
        format!("Nothing was modified; {tool} can extract it")
    } else {
        format!("Run `hatchzip restore` on it, then {tool} can extract what is left")
    };
    anyhow!("this 7z archive uses {what}, which this build does not decode. {next}")
}

/// The program that decodes a method, by sevenz-rust2's name for it. The
/// `04 F7 11` methods (Zstandard, Brotli, LZ4, LZ5, which sevenz-rust2
/// calls LZS, and Lizard) are 7-Zip ZS's, which 7-Zip itself does not
/// decode, and a method sevenz-rust2 has no name for may be any program's.
fn extractor(method: Option<&str>) -> &'static str {
    match method {
        Some("ZSTD" | "BROTLI" | "LZ4" | "LZS" | "LIZARD") => "7-Zip ZS",
        Some(_) => "7-Zip",
        None => "7-Zip, or the program that created it,",
    }
}

/// The methods sevenz-rust2's decoder builds with the features this crate
/// turns on, kept in step with its `add_decoder` and `BlockDecoder`. Each
/// gated entry follows a `sevenz-*` feature in `Cargo.toml`.
fn coder_supported(id: &[u8]) -> bool {
    use sevenz_rust2::EncoderMethod as Method;
    if id == Method::ID_COPY
        || id == Method::ID_LZMA
        || id == Method::ID_LZMA2
        || id == Method::ID_DELTA
        || id == Method::ID_BCJ_X86
        || id == Method::ID_BCJ_PPC
        || id == Method::ID_BCJ_IA64
        || id == Method::ID_BCJ_ARM
        || id == Method::ID_BCJ_ARM64
        || id == Method::ID_BCJ_ARM_THUMB
        || id == Method::ID_BCJ_SPARC
        || id == Method::ID_BCJ_RISCV
        || id == Method::ID_BCJ2
    {
        return true;
    }
    #[cfg(feature = "sevenz-aes256")]
    if id == Method::ID_AES256_SHA256 {
        return true;
    }
    #[cfg(feature = "sevenz-bzip2")]
    if id == Method::ID_BZIP2 {
        return true;
    }
    #[cfg(feature = "sevenz-brotli")]
    if id == Method::ID_BROTLI {
        return true;
    }
    #[cfg(feature = "sevenz-deflate")]
    if id == Method::ID_DEFLATE {
        return true;
    }
    #[cfg(feature = "sevenz-lz4")]
    if id == Method::ID_LZ4 {
        return true;
    }
    #[cfg(feature = "sevenz-ppmd")]
    if id == Method::ID_PPMD {
        return true;
    }
    #[cfg(feature = "sevenz-zstd")]
    if id == Method::ID_ZSTD {
        return true;
    }
    false
}

/// Where each block's packed data begins, and where the packed data of the
/// last one ends. A block's data runs up to the start of the next.
fn block_starts(archive: &Archive) -> Result<(Vec<u64>, u64)> {
    let packed = SIGNATURE_HEADER_SIZE
        .checked_add(archive.pack_pos())
        .ok_or_else(inconsistent)?;
    let data_end = archive
        .pack_sizes()
        .iter()
        .try_fold(packed, |end, &size| end.checked_add(size))
        .ok_or_else(inconsistent)?;
    let offsets = archive.stream_map.pack_stream_offsets();
    let starts = archive
        .stream_map
        .block_first_pack_stream_index()
        .iter()
        .map(|&first| offsets.get(first).map(|o| packed + o))
        .collect::<Option<Vec<u64>>>()
        .filter(|s| s.len() == archive.blocks.len())
        .ok_or_else(inconsistent)?;
    Ok((starts, data_end))
}

/// Refuses layouts that extracting in place would break. A resumed run reads
/// the header again after blocks are truncated, so the header, and the
/// packed data of an encoded one, must lie in the tail saved before anything
/// is truncated. Packed streams that no block uses are refused as well: they
/// would go with the last block, and nothing checks what they hold.
fn check_layout(archive: &Archive, reader: &mut Reader, data_end: u64) -> Result<()> {
    let first_pack = archive.stream_map.block_first_pack_stream_index();
    let mut used = 0;
    for (block, &first) in archive.blocks.iter().zip(first_pack) {
        if first != used {
            return Err(inconsistent());
        }
        used += packed_streams(block);
    }
    if used > archive.pack_sizes().len() {
        return Err(inconsistent());
    }
    if used < archive.pack_sizes().len() {
        bail!(
            "this 7z archive holds packed data that no block uses, which cannot be extracted in \
             place safely. Nothing was modified"
        );
    }
    if header_starts(reader)?.into_iter().any(|at| at < data_end) {
        bail!(
            "the header of this 7z archive lies among its packed data instead of after it, so \
             extracting in place would destroy it before the extraction completes. Nothing was \
             modified"
        );
    }
    Ok(())
}

/// Refuses an archive that lists nothing while its file holds more than its
/// headers: extracting it in place would delete the rest with nothing
/// extracted. 7-Zip writes an archive of nothing as the start header alone.
/// Other writers, this one's `pack` among them, put a header that lists
/// nothing right after it, packed or not. Zeros are refused like any other
/// bytes: nothing pads a 7z, and they may stand for data that was not copied.
///
/// `end` is where the archive ends by its start header. Parts of a split set
/// past it are not this archive's, and are refused as that.
fn refuse_unlisted_data(storage: &Storage, reader: &mut Reader, end: u64) -> Result<()> {
    let stored = storage
        .parts()
        .iter()
        .map(|p| p.start)
        .find(|&start| start >= end)
        .unwrap_or_else(|| storage.original_len());
    if stored == end && header_follows_start(reader)? {
        return Ok(());
    }
    Err(super::Damaged(anyhow!(
        "this 7z archive says it is empty, but its file holds data that it does not list, so it \
         is damaged or was not written to its end. Nothing was modified; copy or download it again"
    ))
    .into())
}

/// Whether nothing lies between the start header and the header it points
/// at but what that header itself is packed in.
fn header_follows_start(reader: &mut Reader) -> Result<bool> {
    const SIZE: u8 = 0x09;
    let mut start = [0u8; SIGNATURE_HEADER_SIZE as usize];
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut start)?;
    let offset = u64::from_le_bytes(start[12..20].try_into().expect("8 bytes"));
    if offset == 0 {
        return Ok(true);
    }
    if start[20..28].iter().all(|&b| b == 0) {
        return Ok(false);
    }
    reader.seek(SeekFrom::Start(SIGNATURE_HEADER_SIZE + offset))?;
    let mut kind = [0u8; 2];
    reader.read_exact(&mut kind)?;
    if kind != [ENCODED_HEADER, PACK_INFO] {
        return Ok(false);
    }
    // Its one packed stream: where it is, how many there are, how long.
    let (at, streams) = (number(reader)?, number(reader)?);
    let mut id = [0u8];
    reader.read_exact(&mut id)?;
    Ok(at == 0 && streams == 1 && id == [SIZE] && number(reader)? == offset)
}

/// How many packed streams a block reads. sevenz-rust2 keeps the count to
/// itself, but every coder it decodes has one input and one output except
/// BCJ2, which has four inputs. All outputs but the last feed another coder.
fn packed_streams(block: &Block) -> usize {
    let inputs: usize = block
        .coders
        .iter()
        .map(|c| if c.encoder_method_id() == BCJ2 { 4 } else { 1 })
        .sum();
    inputs + 1 - block.coders.len()
}

/// The one packed stream of a block that is LZMA2 and nothing else.
#[derive(Debug)]
struct Lzma2Stream {
    /// Where it begins in the archive.
    start: u64,
    len: u64,
    /// What it decodes to, which for such a block is the block's files one
    /// after another: a filter changes bytes, never how many.
    output: u64,
    /// Which of the block's coders is LZMA2.
    coder: usize,
    /// The filter LZMA2's output goes through, if any.
    filter: Option<sevenz_filter::Kind>,
}

/// Where the LZMA2 data of `block` lies, if the block is LZMA2 alone or
/// LZMA2 with one filter `sevenz_filter` restarts after it, and otherwise
/// why its restart points are not looked for. A filter leaves the chunk
/// headers where they are, and what a restart needs beyond the chunk is the
/// filter's state. AES encrypts them, BCJ2 splits the data four ways, and
/// what a restart would need there is not worked out.
fn lzma2_stream(archive: &Archive, block: usize) -> Result<Lzma2Stream, Unmapped> {
    use sevenz_rust2::EncoderMethod as Method;
    let folder = archive.blocks.get(block).ok_or(Unmapped::Invalid)?;
    let coders = &folder.coders;
    let has = |id: &[u8]| coders.iter().any(|c| c.encoder_method_id() == id);
    if has(AES) {
        return Err(Unmapped::Encrypted);
    }
    if has(BCJ2) {
        return Err(Unmapped::Bcj2);
    }
    let filter = |id: &[u8]| {
        [
            Method::ID_DELTA,
            Method::ID_BCJ_X86,
            Method::ID_BCJ_PPC,
            Method::ID_BCJ_IA64,
            Method::ID_BCJ_ARM,
            Method::ID_BCJ_ARM64,
            Method::ID_BCJ_ARM_THUMB,
            Method::ID_BCJ_SPARC,
            Method::ID_BCJ_RISCV,
        ]
        .contains(&id)
    };
    let lzma2_or_filter = |c: &sevenz_rust2::Coder| {
        let id = c.encoder_method_id();
        id == Method::ID_LZMA2 || filter(id)
    };
    let (at, filter) = match coders.as_slice() {
        [coder] if coder.encoder_method_id() == Method::ID_LZMA2 => (0, None),
        _ if has(Method::ID_LZMA) => return Err(Unmapped::Lzma),
        _ if has(Method::ID_LZMA2) && coders.iter().all(lzma2_or_filter) => {
            // In the order the data goes: the packed stream into LZMA2, its
            // output into the filter, whose output is the block's.
            let chain: Vec<_> = folder.ordered_coder_iter().collect();
            let [(l, lzma2), (f, filter)] = chain[..] else {
                return Err(Unmapped::Filter);
            };
            let kind = sevenz_filter::Kind::of(filter.encoder_method_id(), filter.properties())
                .filter(|_| l != f && lzma2.encoder_method_id() == Method::ID_LZMA2)
                .ok_or(Unmapped::Filter)?;
            let size = folder.get_unpack_size_at_index(l);
            if folder.get_unpack_size_at_index(f) != size || folder.get_unpack_size() != size {
                return Err(Unmapped::Invalid);
            }
            (l, Some(kind))
        }
        _ => return Err(Unmapped::OtherMethod),
    };
    let coder = &coders[at];
    // A dictionary size the format does not define: no decoder takes it.
    coder
        .properties()
        .first()
        .and_then(|&props| lzma2::dict_size(props))
        .ok_or(Unmapped::Invalid)?;
    let index = *archive
        .stream_map
        .block_first_pack_stream_index()
        .get(block)
        .ok_or(Unmapped::Invalid)?;
    let offset = archive.stream_map.pack_stream_offsets().get(index);
    let start = offset
        .and_then(|o| o.checked_add(archive.pack_pos()))
        .and_then(|o| o.checked_add(SIGNATURE_HEADER_SIZE))
        .ok_or(Unmapped::Invalid)?;
    let len = *archive.pack_sizes().get(index).ok_or(Unmapped::Invalid)?;
    Ok(Lzma2Stream {
        start,
        len,
        output: folder.get_unpack_size_at_index(at),
        coder: at,
        filter,
    })
}

/// The LZMA2 stream `block` restarts in, and the layout of its other
/// streams if it is a BCJ2 block, whose LZMA2 stream is its MAIN.
fn restartable(
    archive: &Archive,
    block: usize,
) -> Result<(Lzma2Stream, Option<sevenz_walk::Bcj2Layout>), Unmapped> {
    match lzma2_stream(archive, block) {
        Err(Unmapped::Bcj2) => bcj2_stream(archive, block).map(|b| (b.main, Some(b.layout))),
        other => other.map(|s| (s, None)),
    }
}

/// The streams of a block that is 7-Zip's BCJ2 chain: see [`bcj2_stream`].
#[derive(Debug)]
struct Bcj2Stream {
    /// MAIN, the LZMA2 stream, as a block of LZMA2 alone would be; its
    /// `output` is MAIN's size, not the block's.
    main: Lzma2Stream,
    layout: sevenz_walk::Bcj2Layout,
}

/// The text between `field: [` and the next `]` in `debug`, if the field is
/// there exactly once.
fn debug_list<'a>(debug: &'a str, field: &str) -> Option<&'a str> {
    let key = format!("{field}: [");
    let (_, rest) = debug.split_once(&key)?;
    if rest.contains(&key) {
        return None;
    }
    rest.split_once(']').map(|(list, _)| list)
}

/// The numbers a `Debug` list of plain integers holds.
fn debug_numbers(list: &str) -> Option<Vec<u64>> {
    if list.trim().is_empty() {
        return Some(Vec::new());
    }
    list.split(", ").map(|n| n.trim().parse().ok()).collect()
}

/// Where the four streams of a BCJ2 block lie, if the block is the chain
/// 7-Zip writes: BCJ2 fed by LZMA2 (MAIN), by an LZMA coder each for CALL
/// and JUMP, and by a packed stream of its own (RC). Which packed stream and
/// which coder feed which input of a coder, sevenz-rust2 keeps to itself.
/// They are read from the `Debug` form of the block it parsed, the parse its
/// own decoder follows, so the two cannot disagree. Anything that does not
/// read exactly as that chain is left to be freed whole.
fn bcj2_stream(archive: &Archive, block: usize) -> Result<Bcj2Stream, Unmapped> {
    use sevenz_rust2::EncoderMethod as Method;
    let not = || Unmapped::Bcj2;
    let folder = archive.blocks.get(block).ok_or(Unmapped::Invalid)?;
    let coders = &folder.coders;
    let ids: Vec<&[u8]> = coders.iter().map(|c| c.encoder_method_id()).collect();
    let bcj2 = ids.iter().position(|id| *id == BCJ2).ok_or_else(not)?;
    if coders.len() != 4 || ids.iter().filter(|id| **id == BCJ2).count() != 1 {
        return Err(not());
    }
    // Every coder but BCJ2 has one input; inputs are numbered coder by
    // coder, outputs one per coder.
    let mut first_in = Vec::with_capacity(4);
    let mut inputs = 0u64;
    for id in &ids {
        first_in.push(inputs);
        inputs += if *id == BCJ2 { 4 } else { 1 };
    }
    let debug = format!("{folder:?}");
    let pairs: Vec<(u64, u64)> = debug_list(&debug, "bind_pairs")
        .ok_or_else(not)?
        .split("BindPair {")
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            let num = |key: &str| -> Option<u64> {
                let (_, rest) = p.split_once(key)?;
                rest.trim_start()
                    .split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse()
                    .ok()
            };
            Some((num("in_index:")?, num("out_index:")?))
        })
        .collect::<Option<_>>()
        .ok_or_else(not)?;
    let packed =
        debug_numbers(debug_list(&debug, "packed_streams").ok_or_else(not)?).ok_or_else(not)?;
    // Each coder's own count of inputs, in coder order, as the header
    // declares them: BCJ2's four and one for each of the others.
    let declared: Vec<&str> = debug
        .split("num_in_streams: ")
        .skip(1)
        .map(|rest| rest.split(',').next().unwrap_or(""))
        .collect();
    let expected: Vec<String> = ids
        .iter()
        .map(|id| if *id == BCJ2 { "4" } else { "1" }.to_string())
        .collect();
    let total_in = format!("total_input_streams: {inputs},");
    if pairs.len() != 3 || packed.len() != 4 || !debug.contains(&total_in) || declared != expected {
        return Err(not());
    }
    let stream_at = |pack: usize| -> Option<(u64, u64)> {
        let index = archive
            .stream_map
            .block_first_pack_stream_index()
            .get(block)?
            .checked_add(pack)?;
        let start = archive
            .stream_map
            .pack_stream_offsets()
            .get(index)?
            .checked_add(archive.pack_pos())?
            .checked_add(SIGNATURE_HEADER_SIZE)?;
        Some((start, *archive.pack_sizes().get(index)?))
    };
    // What feeds BCJ2's input `k`: a coder, whose own input must be a packed
    // stream, or (RC) a packed stream directly.
    let fed_by = |k: u64| -> Option<(usize, usize)> {
        let input = first_in[bcj2] + k;
        let (_, out) = pairs.iter().find(|(i, _)| *i == input)?;
        let coder = usize::try_from(*out).ok()?;
        (coder != bcj2 && coder < 4).then_some(())?;
        let pack = packed.iter().position(|p| *p == first_in[coder])?;
        Some((coder, pack))
    };
    let (main, main_pack) = fed_by(0).ok_or_else(not)?;
    let (call, call_pack) = fed_by(1).ok_or_else(not)?;
    let (jump, jump_pack) = fed_by(2).ok_or_else(not)?;
    let rc_pack = packed
        .iter()
        .position(|p| *p == first_in[bcj2] + 3)
        .ok_or_else(not)?;
    // BCJ2's own output is the block's: nothing takes it in.
    if pairs.iter().any(|(_, out)| *out == bcj2 as u64)
        || [main, call, jump]
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != 3
        || ids[main] != Method::ID_LZMA2
        || ids[call] != Method::ID_LZMA
        || ids[jump] != Method::ID_LZMA
    {
        return Err(not());
    }
    let side = |coder: usize, pack: usize| -> Result<sevenz_walk::LzmaSide, Unmapped> {
        let props = coders[coder].properties();
        let [lclppb, d0, d1, d2, d3] = props[..] else {
            return Err(Unmapped::Invalid);
        };
        if lclppb >= 9 * 5 * 5 {
            return Err(Unmapped::Invalid);
        }
        let (start, len) = stream_at(pack).ok_or(Unmapped::Invalid)?;
        Ok(sevenz_walk::LzmaSide {
            span: sevenz_walk::Span { start, len },
            unpack: folder.get_unpack_size_at_index(coder),
            props: lclppb,
            dict: u32::from_le_bytes([d0, d1, d2, d3]),
        })
    };
    coders[main]
        .properties()
        .first()
        .and_then(|&p| lzma2::dict_size(p))
        .ok_or(Unmapped::Invalid)?;
    let size = folder.get_unpack_size();
    if folder.get_unpack_size_at_index(bcj2) != size {
        return Err(Unmapped::Invalid);
    }
    let (start, len) = stream_at(main_pack).ok_or(Unmapped::Invalid)?;
    let (rc_start, rc_len) = stream_at(rc_pack).ok_or(Unmapped::Invalid)?;
    let main_output = folder.get_unpack_size_at_index(main);
    let (call, jump) = (side(call, call_pack)?, side(jump, jump_pack)?);
    if main_output
        .checked_add(call.unpack)
        .and_then(|n| n.checked_add(jump.unpack))
        != Some(size)
    {
        return Err(Unmapped::Invalid);
    }
    Ok(Bcj2Stream {
        main: Lzma2Stream {
            start,
            len,
            output: main_output,
            coder: main,
            filter: None,
        },
        layout: sevenz_walk::Bcj2Layout {
            size,
            main_output,
            rc: sevenz_walk::Span {
                start: rc_start,
                len: rc_len,
            },
            call,
            jump,
        },
    })
}

/// A block's coders by name, in the order 7-Zip lists them: the reverse of
/// the order the header stores them in.
fn method_names(block: &Block) -> String {
    let names: Vec<String> = block
        .coders
        .iter()
        .rev()
        .map(|c| {
            let id = c.encoder_method_id();
            match sevenz_rust2::EncoderMethod::by_id(id) {
                Some(method) => method.name().to_string(),
                None => id.iter().map(|b| format!("{b:02X}")).collect(),
            }
        })
        .collect();
    names.join(" ")
}

/// Where the header begins, and for an encoded header, where its packed
/// data begins, read from the start header the way sevenz-rust2 reads it.
fn header_starts(reader: &mut Reader) -> Result<Vec<u64>> {
    let mut start = [0u8; SIGNATURE_HEADER_SIZE as usize];
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut start)?;
    if start[8..].iter().all(|&b| b == 0) {
        // sevenz-rust2 then searches the end of the file for anything that
        // parses as a header, which may well be inside a block.
        bail!(
            "the start header of this 7z archive is blank, as an interrupted write leaves it, so \
             it cannot be extracted in place safely. Nothing was modified"
        );
    }
    let offset = u64::from_le_bytes(start[12..20].try_into().expect("8 bytes"));
    let header = SIGNATURE_HEADER_SIZE
        .checked_add(offset)
        .ok_or_else(inconsistent)?;
    let mut found = vec![header];
    let mut kind = [0u8; 2];
    reader.seek(SeekFrom::Start(header))?;
    reader.read_exact(&mut kind)?;
    if kind == [ENCODED_HEADER, PACK_INFO] {
        let pos = number(reader)?;
        found.push(
            SIGNATURE_HEADER_SIZE
                .checked_add(pos)
                .ok_or_else(inconsistent)?,
        );
    }
    Ok(found)
}

/// Where the archive ends by its start header: its header is last, and the
/// start header says where that header is and how long. Anything after it
/// is not the archive's.
fn archive_end(reader: &mut Reader) -> Result<u64> {
    let mut start = [0u8; SIGNATURE_HEADER_SIZE as usize];
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut start)?;
    let offset = u64::from_le_bytes(start[12..20].try_into().expect("8 bytes"));
    let size = u64::from_le_bytes(start[20..28].try_into().expect("8 bytes"));
    SIGNATURE_HEADER_SIZE
        .checked_add(offset)
        .and_then(|at| at.checked_add(size))
        .ok_or_else(inconsistent)
}

/// A 7z variable-length number: the leading one bits of the first byte say
/// how many bytes follow, and its remaining bits are the highest.
fn number(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    let first = b[0];
    let mut value = 0;
    for i in 0..8 {
        let mask = 0x80u8 >> i;
        if first & mask == 0 {
            return Ok(value | (u64::from(first & (mask - 1)) << (8 * i)));
        }
        r.read_exact(&mut b)?;
        value |= u64::from(b[0]) << (8 * i);
    }
    Ok(value)
}

pub(crate) fn item(f: &ArchiveEntry) -> Result<Item> {
    // `bsdtar` writes an entry for the folder it was given, `.`, which names
    // the output folder itself. A ZIP's reads as the empty path too.
    let itself = f.is_directory() && f.name().split(['/', '\\']).all(|p| matches!(p, "" | "."));
    let path = match safe_path(f.name()) {
        Some(path) => path,
        None if itself => PathBuf::new(),
        None => bail!(
            "'{}' would be written outside the destination folder; extraction refused",
            crate::one_line(f.name())
        ),
    };
    let mode = if f.has_windows_attributes {
        super::unix_mode_from_attributes(f.windows_attributes())
    } else {
        None
    };
    let kind = if f.is_directory() {
        Kind::Dir
    } else if is_symlink_mode(mode) {
        Kind::Symlink
    } else {
        Kind::File
    };
    // A FILETIME, as in a ZIP's NTFS field. sevenz-rust2's own conversion
    // panics on a time `SystemTime` can't hold, which on Windows is any
    // from 2^63 on.
    let mtime = f
        .has_last_modified_date
        .then(|| u64::from(f.last_modified_date()))
        .and_then(fsutil::from_filetime);
    Ok(Item {
        path,
        size: f.size(),
        kind,
        mode,
        mtime,
    })
}

/// The header the start header points at, and the packed data of the header
/// inside it when it is an encoded one.
fn header_spans(reader: &mut Reader) -> Result<Vec<Range<u64>>> {
    const SIZE: u8 = 0x09;
    let end = archive_end(reader)?;
    if end == SIGNATURE_HEADER_SIZE {
        return Ok(Vec::new());
    }
    let starts = header_starts(reader)?;
    let mut encoded = None;
    if let Some(&packed) = starts.get(1) {
        // Past the two ids and the position `header_starts` read.
        reader.seek(SeekFrom::Start(starts[0] + 2))?;
        number(reader)?;
        let streams = number(reader)?;
        let mut id = [0];
        reader.read_exact(&mut id)?;
        if id != [SIZE] {
            return Err(inconsistent());
        }
        let mut at = packed;
        for _ in 0..streams {
            at = at.checked_add(number(reader)?).ok_or_else(inconsistent)?;
        }
        encoded = Some(packed..at);
    }
    Ok(std::iter::once(starts[0]..end).chain(encoded).collect())
}

impl Format for SevenZ {
    fn accounted(&self, _units: &[Unit]) -> Result<Option<Accounted>> {
        let archive = &self.archive;
        let (starts, data_end) = block_starts(archive)?;
        let mut spans = header_spans(&mut self.storage.reader(None))?;
        spans.push(0..SIGNATURE_HEADER_SIZE);
        // What the files of each block come to. A block can have none, and
        // is then data no file holds.
        let mut files = vec![None::<u64>; archive.blocks.len()];
        for (f, block) in archive
            .files
            .iter()
            .zip(&archive.stream_map.file_block_index)
        {
            if let Some(sum) = block.and_then(|b| files.get_mut(b))
                && f.has_stream
            {
                *sum = Some(sum.unwrap_or(0).saturating_add(f.size()));
            }
        }
        let ends = starts.iter().skip(1).copied().chain([data_end]);
        for (((&start, end), block), sum) in starts.iter().zip(ends).zip(&archive.blocks).zip(files)
        {
            if sum == Some(block.get_unpack_size()) {
                spans.push(start..end);
            }
        }
        Ok(Some(Accounted {
            spans,
            attributes: false,
        }))
    }

    fn worker(&self, threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(SevenZWorker {
            fmt: self,
            reader: self.storage.reader(None),
            threads,
        }))
    }

    fn damage_proof(&self, unit: &Unit) -> Option<Proof> {
        *self.checks.proofs.get(unit.key)?
    }

    /// A block of AES with only Copy and filters under it (`7z -mx0 -p`)
    /// decodes with any password; only the CRC at a file's end tells.
    /// Brotli counts as one of those: it has no check of its own, and some
    /// random input decodes for megabytes before it fails, so a sample of a
    /// wrongly decrypted Brotli stream proves too little.
    fn sample_proves(&self, unit: &Unit) -> bool {
        use sevenz_rust2::EncoderMethod as Method;
        let only_decrypted = |id: &[u8]| {
            id == AES
                || [
                    Method::ID_COPY,
                    Method::ID_BROTLI,
                    Method::ID_DELTA,
                    Method::ID_BCJ_X86,
                    Method::ID_BCJ_PPC,
                    Method::ID_BCJ_IA64,
                    Method::ID_BCJ_ARM,
                    Method::ID_BCJ_ARM64,
                    Method::ID_BCJ_ARM_THUMB,
                    Method::ID_BCJ_SPARC,
                    Method::ID_BCJ_RISCV,
                ]
                .contains(&id)
        };
        self.archive.blocks.get(unit.key).is_none_or(|b| {
            !b.coders
                .iter()
                .all(|c| only_decrypted(c.encoder_method_id()))
        })
    }

    /// A block that is LZMA2, alone or behind a filter `sevenz_filter`
    /// restarts, whose chunks reset the dictionary somewhere after its
    /// start, and that is large enough for the engine to stream at all. Which of those blocks a run streams is
    /// the engine's choice. The archive as a whole is not a stream
    /// ([`Format::solid`] stays `None`).
    fn solid_unit(&self, unit: &Unit) -> Option<&dyn SolidStream> {
        let cell = self.streams.get(unit.key)?;
        cell.get_or_init(|| self.block_stream(unit))
            .as_ref()
            .map(|s| s as &dyn SolidStream)
    }

    fn restarts(&self, unit: &Unit, budget: &mut lzma2::Budget) -> Option<BlockRestarts> {
        let block = self.archive.blocks.get(unit.key)?;
        let packed = self.packed_len(unit.key)?;
        // A block a run is half way through may have lost its start, so it
        // is followed from where the run stopped, and that point counts as
        // one of its restart points.
        let mapped = restartable(&self.archive, unit.key).and_then(|(s, bcj2)| {
            let at = self
                .resume_point(unit, &s, bcj2.is_some())
                .ok_or(Unmapped::Invalid)?;
            Ok((s, at, bcj2))
        });
        // What is reported is what was followed: from the point on. For a
        // BCJ2 block, that is everything but what MAIN freed, and the files
        // from where the point's output is.
        let (packed, unpacked) = match &mapped {
            Ok((s, Some(at), None)) => (s.len - at.packed, s.output - at.output),
            Ok((_, Some(at), Some(l))) => (
                packed.saturating_sub(at.packed),
                l.size.saturating_sub(
                    self.resume
                        .as_ref()
                        .and_then(|r| sevenz_walk::point_of(r).ok())
                        .map_or(0, |p| p.tar_pos),
                ),
            ),
            _ => (packed, unit.size()),
        };
        let restarts = match mapped {
            Err(why) => Restarts::Unmapped(why),
            // The packed data lies before the saved tail, so a reader
            // without one reads it, as the workers do.
            Ok((s, at, bcj2)) => match lzma2::map(
                &mut self.storage.reader(None),
                s.start + at.map_or(0, |p| p.packed),
                s.len - at.map_or(0, |p| p.packed),
                s.output - at.map_or(0, |p| p.output),
                budget,
            ) {
                // A BCJ2 block's spacing is MAIN's, and the output between
                // two points holds at most all of CALL and JUMP on top.
                Ok(map) if map.complete => Restarts::Mapped {
                    points: map.points.len() as u64 + u64::from(at.is_some()),
                    widest: match &bcj2 {
                        Some(l) => map
                            .widest()
                            .saturating_add(l.call.unpack)
                            .saturating_add(l.jump.unpack)
                            .min(l.size),
                        None => map.widest(),
                    },
                    estimated: bcj2.is_some(),
                },
                Ok(map) => Restarts::Partial {
                    points: map.points.len() as u64 + u64::from(at.is_some()),
                    output: map.output_seen,
                },
                Err(lzma2::Error::TooLong) => Restarts::Unmapped(Unmapped::TooLong),
                Err(lzma2::Error::Invalid(_)) => Restarts::Unmapped(Unmapped::Invalid),
                Err(lzma2::Error::Read(_)) => Restarts::Unmapped(Unmapped::Unreadable),
            },
        };
        Some(BlockRestarts {
            packed,
            unpacked,
            method: method_names(block),
            restarts,
        })
    }
}

impl SevenZ {
    /// The packed bytes of block `key`, all its packed streams together.
    fn packed_len(&self, key: usize) -> Option<u64> {
        let block = self.archive.blocks.get(key)?;
        let index = *self
            .archive
            .stream_map
            .block_first_pack_stream_index()
            .get(key)?;
        Some(
            self.archive
                .pack_sizes()
                .iter()
                .skip(index)
                .take(packed_streams(block))
                .fold(0u64, |sum, &size| sum.saturating_add(size)),
        )
    }

    /// Where in `s`, the LZMA2 data of `unit`'s block, a resumed run stopped
    /// (`Some(None)` if it did not stop in this block), or `None` if the
    /// journal's point does not lie in it.
    fn resume_point(
        &self,
        unit: &Unit,
        s: &Lzma2Stream,
        bcj2: bool,
    ) -> Option<Option<lzma2::Point>> {
        let Some(r) = self.resume.as_ref().filter(|r| r.unit == unit.start) else {
            return Some(None);
        };
        let point = lzma2::Point {
            packed: (r.bit / 8).checked_sub(s.start)?,
            output: sevenz_walk::lzma2_offset(r, bcj2)?,
        };
        (point.packed < s.len && point.output < s.output).then_some(Some(point))
    }

    /// The stream `unit`'s block is, if it can be one: see
    /// [`Format::solid_unit`]. A resumed block is mapped from its resume
    /// point, since the bytes before it may be gone; the point itself is
    /// then where the map starts, and has to be a chunk that resets the
    /// dictionary and from which the chunks reach exactly the block's end.
    /// Nothing is decoded: an LZMA2 block's profile is worked out from its
    /// header and chunk map, and a BCJ2 block's is bounded from them
    /// (`Block::profile_bound`) until the engine's checking walk measures
    /// it.
    fn block_stream(&self, unit: &Unit) -> Option<BlockStream> {
        let resumed = self.resume.as_ref().filter(|r| r.unit == unit.start);
        if resumed.is_none() && unit.size() < crate::engine::stream_threshold() {
            return None;
        }
        let (s, bcj2) = restartable(&self.archive, unit.key).ok()?;
        let dict = lzma2::dict_size(
            *self.archive.blocks[unit.key].coders[s.coder]
                .properties()
                .first()?,
        )?;
        let from = self.resume_point(unit, &s, bcj2.is_some())?;
        let at = from.unwrap_or(lzma2::Point {
            packed: 0,
            output: 0,
        });
        let map = lzma2::map(
            &mut self.storage.reader(None),
            s.start.checked_add(at.packed)?,
            s.len.checked_sub(at.packed)?,
            s.output.checked_sub(at.output)?,
            &mut lzma2::Budget::default(),
        )
        .ok()
        .filter(|m| m.complete)?;
        let mut points: Vec<lzma2::Point> = from.into_iter().collect();
        points.extend(map.points.iter().map(|p| lzma2::Point {
            packed: p.packed + at.packed,
            output: p.output + at.output,
        }));
        // Nothing to restart at: freeing it waits for its end either way.
        if points.is_empty() {
            return None;
        }
        let span = self.spans.get(unit.key)?.clone();
        let entries = self.archive.files.get(span.clone())?;
        // A block of one file records its checksum as the block's, and one
        // of several files that `take_over_checks` left alone keeps them on
        // its files. Either way, each file's is the walk's to check.
        let block = &self.archive.blocks[unit.key];
        let alone = entries.iter().filter(|f| f.has_stream).count() == 1;
        let files = entries
            .iter()
            .zip(span)
            .map(|(f, i)| {
                let crc = (*self.checks.crcs.get(i)?)
                    .or_else(|| f.has_crc.then_some(f.crc))
                    .or_else(|| (alone && f.has_stream && block.has_crc).then_some(block.crc));
                Some(sevenz_walk::File {
                    item: item(f).ok()?,
                    crc: crc.map(|c| c as u32),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        // LZMA2 has no checksum of its own, so a byte the walk hands out
        // unchecked could be freed wrong. Such a block is decoded whole, as
        // before, by sevenz-rust2.
        if files.iter().any(|f| f.item.size > 0 && f.crc.is_none()) {
            return None;
        }
        // A BCJ2 block's points lie in MAIN; where they fall in the output
        // is bounded from the header here, and measured exactly by the
        // engine's checking walk before anything is freed.
        let bound = bcj2.as_ref().map(|l| {
            let targets = l.call.unpack.saturating_add(l.jump.unpack);
            let from_out = resumed
                .and_then(|r| sevenz_walk::point_of(r).ok())
                .map_or(0, |p| p.tar_pos);
            (targets, from.map(|p| (p, from_out)))
        });
        let block = sevenz_walk::Block {
            start: s.start,
            len: s.len,
            // A BCJ2 block's files hold more than MAIN: the targets BCJ2
            // puts back.
            output: bcj2.as_ref().map_or(s.output, |l| l.size),
            dict,
            filter: s.filter,
            bcj2,
            points,
            files,
        };
        let profile = match bound {
            Some((targets, from)) => block.profile_bound(from, targets),
            None => block.profile(from),
        };
        let stream = BlockStream {
            storage: self.storage.clone(),
            profile,
            block,
            sums: Arc::default(),
            measured: Arc::default(),
        };
        Some(stream)
    }
}

struct SevenZWorker<'a> {
    fmt: &'a SevenZ,
    reader: Reader,
    threads: u32,
}

impl SevenZWorker<'_> {
    /// The threads `unit`'s block is decoded on: see [`decode_threads`].
    fn threads_for(&self, unit: &Unit) -> u32 {
        let held = unit
            .size()
            .saturating_add(self.fmt.packed_len(unit.key).unwrap_or(u64::MAX));
        decode_threads(
            self.threads,
            crate::engine::cores(),
            self.fmt.archive.blocks.len(),
            held,
            crate::platform::DECODE_AHEAD_BYTES,
        )
    }
}

/// How many of `threads` a block whose packed and decoded bytes add up to
/// `held` is decoded on. lzma-rust2's LZMA2 decoder on several threads reads
/// on and decodes ahead of what it hands out for as long as its threads keep
/// up, and holds all of it: a block of 256 MiB of zeros, written by 7-Zip on
/// 4 threads with a dictionary reset every 4 MiB, took 420 MB, and a run of
/// output between two resets, all of a block written on one thread, is
/// decoded whole into memory before any of it is handed out. So only a block
/// that fits in `budget` together with the others decoded at the same time
/// gets several; a larger one is decoded on one thread, which holds its
/// dictionary and a buffer.
///
/// A run that gives each unit `threads` of `cores` decodes at most
/// `cores / threads` units at once, and at most `blocks` of them hold data:
/// the unit of folders and empty files the engine also counts decodes
/// nothing.
fn decode_threads(threads: u32, cores: usize, blocks: usize, held: u64, budget: u64) -> u32 {
    if threads < 2 {
        return threads;
    }
    let at_once = (cores / threads as usize).clamp(1, blocks.max(1)) as u64;
    if held.saturating_mul(at_once) <= budget {
        threads
    } else {
        1
    }
}

impl Worker for SevenZWorker<'_> {
    /// sevenz-rust2 decodes LZMA2 on several threads when it is given more
    /// than one, and lzma-rust2 then reads the chunk headers ahead of the
    /// output, failing as soon as it meets one that is not valid.
    fn decodes_ahead(&self, unit: &Unit) -> bool {
        self.threads_for(unit) >= 2
            && self.fmt.archive.blocks.get(unit.key).is_some_and(|b| {
                b.coders
                    .iter()
                    .any(|c| c.encoder_method_id() == sevenz_rust2::EncoderMethod::ID_LZMA2)
            })
    }

    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        if unit.key == NO_DATA {
            for item in &unit.items {
                sink.item(item, &mut io::empty())?;
            }
            return Ok(());
        }
        if unit.encrypted && self.fmt.password.is_empty() {
            return Err(PasswordNeeded.into());
        }
        let decoder = BlockDecoder::new(
            self.threads_for(unit),
            unit.key,
            &self.fmt.archive,
            &self.fmt.password,
            &mut self.reader,
        );
        // The decoder's callback can only return its own error type, so the
        // sink's real error waits here and replaces the generic one.
        let mut failed = None;
        let first = self.fmt.archive.stream_map.block_first_file_index[unit.key];
        let mut items = unit.items.iter().zip(first..);
        decoder
            .for_each_entries(&mut |_entry, data: &mut dyn Read| {
                let (item, file) = items.next().expect("one item per block entry");
                let handed = match self.fmt.checks.crcs.get(file).copied().flatten() {
                    Some(crc) => {
                        let mut data = Checked::new(data, crc, item.size);
                        // A sink that returns without reading to the end,
                        // as one does for a folder, has not seen the check.
                        sink.item(item, &mut data).and_then(|()| {
                            data.finish()
                                .with_context(|| format!("checking '{}'", item.path.display()))
                        })
                    }
                    None => sink.item(item, data),
                };
                match handed {
                    Ok(()) => Ok(true),
                    Err(e) => {
                        failed = Some(e);
                        Ok(false)
                    }
                }
            })
            .map_err(|e| anyhow!(describe(&e)))
            .context("decoding a 7z block")?;
        match failed {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// A new header describing the blocks that start below `keep` and their
/// files, to be written at `keep`, and the start header that points at it.
///
/// sevenz-rust2's writer does the encoding. It is handed each kept block raw,
/// the way it copies blocks from one archive into another, but the copy goes
/// nowhere: the blocks already sit exactly where it would put them, right
/// after the start header. Only what it writes at `keep` and the start header
/// are kept, so nothing is read from the blocks and nothing is moved.
pub fn rebuild_header(storage: &Storage, tail: Arc<Tail>, keep: u64) -> Result<(Vec<u8>, Vec<u8>)> {
    let unusual = || {
        anyhow!(
            "the layout of this 7z archive cannot be restored. \
             Run extract to complete the extraction"
        )
    };
    let mut reader = storage.reader(Some(tail));
    let archive = Archive::read(&mut reader, &Password::empty())
        .map_err(|e| anyhow!("reading the saved 7z header: {}", describe(&e)))?;
    // 7-Zip always starts the packed data right after the start header.
    // Anything else would leave a gap the writer doesn't know about.
    if archive.pack_pos() != 0 {
        return Err(unusual());
    }
    let (starts, data_end) = block_starts(&archive)?;
    let kept = starts.iter().take_while(|&&s| s < keep).count();
    if starts[kept..].iter().any(|&s| s < keep) {
        return Err(unusual());
    }
    // A block without packed bytes was never a unit of its own: `open` puts
    // its empty files with those of no block, which were done first.
    let kept: Vec<usize> = (0..kept)
        .filter(|&b| starts[b] < starts.get(b + 1).copied().unwrap_or(data_end))
        .collect();

    let encode = |e: sevenz_rust2::Error| anyhow!("writing the new 7z header: {}", describe(&e));
    let mut w = ArchiveWriter::new(Sieve::new(keep)).map_err(encode)?;
    for &block in &kept {
        w.push_raw_block(&archive, block, &mut Nothing, |e| e.name().to_string())
            .map_err(encode)?;
    }
    // Files with no data that the engine counts as part of a kept block, as
    // in `open`. Ones outside every block were done first and are gone.
    for &block in &kept {
        let first = archive.stream_map.block_first_file_index[block];
        let count =
            BlockDecoder::new(1, block, &archive, &Password::empty(), &mut reader).entry_count();
        let files = archive
            .files
            .get(first..first + count)
            .ok_or_else(inconsistent)?;
        for f in files.iter().filter(|f| !f.has_stream) {
            w.push_archive_entry::<&[u8]>(f.clone(), None)
                .map_err(encode)?;
        }
    }
    let sieve = w.finish().context("writing the new 7z header")?;
    if Some(sieve.skipped) != keep.checked_sub(SIGNATURE_HEADER_SIZE) {
        return Err(unusual());
    }
    let start = sieve.start.ok_or_else(unusual)?;
    Ok((sieve.header, start))
}

/// Stands in for the archive as the source of raw blocks. The writer copies
/// from it into [`Sieve`], which drops those bytes, so what it reads doesn't
/// matter and it never touches the disk.
struct Nothing;

impl Read for Nothing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
}

impl io::Seek for Nothing {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        match to {
            io::SeekFrom::Start(p) => Ok(p),
            _ => Err(io::Error::other("only absolute seeks are expected")),
        }
    }
}

/// Where the writer's output goes: block copies below `keep` are counted and
/// dropped, the start header and everything from `keep` on are kept. Any
/// other write means the writer's layout differs from the archive's.
struct Sieve {
    keep: u64,
    pos: u64,
    skipped: u64,
    start: Option<Vec<u8>>,
    header: Vec<u8>,
}

impl Sieve {
    fn new(keep: u64) -> Self {
        Self {
            keep,
            pos: 0,
            skipped: 0,
            start: None,
            header: Vec::new(),
        }
    }
}

impl io::Write for Sieve {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let end = self.pos + buf.len() as u64;
        if self.pos >= self.keep {
            let at = (self.pos - self.keep) as usize;
            if self.header.len() < at + buf.len() {
                self.header.resize(at + buf.len(), 0);
            }
            self.header[at..at + buf.len()].copy_from_slice(buf);
        } else if self.pos == 0 && end == SIGNATURE_HEADER_SIZE {
            self.start = Some(buf.to_vec());
        } else if self.pos >= SIGNATURE_HEADER_SIZE && end <= self.keep {
            self.skipped += buf.len() as u64;
        } else {
            return Err(io::Error::other(format!(
                "unexpected write of {} bytes at {}",
                buf.len(),
                self.pos
            )));
        }
        self.pos = end;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl io::Seek for Sieve {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.pos = match to {
            io::SeekFrom::Start(p) => p,
            io::SeekFrom::Current(d) => self
                .pos
                .checked_add_signed(d)
                .ok_or_else(|| io::Error::other("bad seek"))?,
            io::SeekFrom::End(_) => return Err(io::Error::other("no end to seek from")),
        };
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lzma_rust2::Lzma2Reader;
    use tempfile::TempDir;

    use super::super::sevenz_walk;
    use super::*;

    /// A one-block archive with a folder entry is two units to the engine,
    /// so its block gets half the cores; it is still the only block decoded
    /// at a time and is charged once, as it is without the folder entry.
    #[test]
    fn the_unit_without_data_does_not_count_against_the_budget() {
        const MIB: u64 = 1 << 20;
        let held = 132 * MIB + 40 * MIB;
        assert_eq!(decode_threads(12, 12, 1, held, 192 * MIB), 12);
        assert_eq!(decode_threads(6, 12, 1, held, 192 * MIB), 6);
        // Two blocks with data that may run side by side are charged twice.
        assert_eq!(decode_threads(6, 12, 2, held, 192 * MIB), 1);
        // A block too large alone, and one thread given, stay at one.
        assert_eq!(decode_threads(12, 12, 1, 193 * MIB, 192 * MIB), 1);
        assert_eq!(decode_threads(1, 12, 1, MIB, 192 * MIB), 1);
    }

    /// Every byte of an entry is handed on before a checksum that does not
    /// match is reported, in place of the read that would have said the
    /// data is over, and it is reported every time after. The decoder under
    /// it is read no further than the entry.
    #[test]
    fn a_wrong_checksum_is_reported_after_the_last_byte() {
        let data = b"what the block's decoder hands out for one file, then the next file";
        let (file, rest) = data.split_at(40);
        let is_wrong = |e: &io::Error| e.get_ref().is_some_and(|i| i.is::<WrongChecksum>());

        for (crc, matches) in [
            (crc32fast::hash(file), true),
            (crc32fast::hash(file) ^ 1, false),
        ] {
            let mut block = &data[..];
            let mut checked = Checked::new(&mut block, u64::from(crc), file.len() as u64);
            let mut out = Vec::new();
            let mut buf = [0u8; 16];
            let end = loop {
                match checked.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) => break Err(e),
                }
            };
            assert_eq!(out, file, "every byte comes out either way");
            assert_eq!(end.is_ok(), matches);
            if let Err(e) = &end {
                assert!(is_wrong(e), "{e:?}");
                assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                assert!(checked.read(&mut buf).is_err_and(|e| is_wrong(&e)));
            } else {
                assert_eq!(checked.read(&mut buf).unwrap(), 0);
            }
            // The sink has seen how it ended, so nothing more is said.
            assert!(checked.finish().is_ok());
            assert_eq!(block, rest, "nothing past the entry is read");
        }

        // A sink that returns before the end has not seen the check, which
        // `finish` then makes over what is left.
        for (crc, matches) in [
            (crc32fast::hash(file), true),
            (crc32fast::hash(file) ^ 1, false),
        ] {
            let mut block = &data[..];
            let mut checked = Checked::new(&mut block, u64::from(crc), file.len() as u64);
            let mut some = [0u8; 10];
            assert_eq!(checked.read(&mut some).unwrap(), 10);
            match checked.finish() {
                Ok(()) => assert!(matches),
                Err(e) => assert!(!matches && is_wrong(&e), "{e:?}"),
            }
        }

        // A read the decoder fails is passed on as it is.
        struct Fails;
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::OutOfMemory, "no memory"))
            }
        }
        let mut fails = Fails;
        let mut checked = Checked::new(&mut fails, 0, 4);
        let e = checked.read(&mut [0u8; 4]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);

        // A decoder that would fail past the entry's last byte, as one does
        // at a damaged end of its stream, is never asked: the entry is
        // whole and its check settled.
        let mut tail = file.chain(Fails);
        let mut checked = Checked::new(&mut tail, u64::from(crc32fast::hash(file)), 40);
        let mut out = Vec::new();
        checked.read_to_end(&mut out).unwrap();
        assert_eq!(out, file);
        assert!(checked.finish().is_ok());

        // Data that ends early fails even when the partial bytes match the expected CRC.
        for (slice, crc) in [
            (&file[..30], crc32fast::hash(file)),
            (&file[..30], crc32fast::hash(&file[..30])),
            (&[][..], 0),
        ] {
            let mut short = slice;
            let mut checked = Checked::new(&mut short, u64::from(crc), 40);
            let mut out = Vec::new();
            let e = checked.read_to_end(&mut out).unwrap_err();
            assert!(is_wrong(&e), "{e:?}");
            assert_eq!(out, slice);
        }
    }

    /// The solid fixtures: a block of several files is checked here, file
    /// by file, and vouched for; a block in a method that can fail for
    /// other reasons, or that is encrypted, never is.
    #[test]
    fn checks_are_taken_over_for_vouched_blocks_of_several_files() {
        let open = |name: &str, bytes: &[u8]| {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join(name);
            fs::write(&path, bytes).unwrap();
            let storage = Arc::new(Storage::open(&path, false).unwrap());
            let mut reader = storage.reader(None);
            let mut archive = Archive::read(&mut reader, &Password::empty()).unwrap();
            let spans: Vec<_> = (0..archive.blocks.len())
                .map(|block| {
                    let first = archive.stream_map.block_first_file_index[block];
                    let count =
                        BlockDecoder::new(1, block, &archive, &Password::empty(), &mut reader)
                            .entry_count();
                    first..first + count
                })
                .collect();
            let had: Vec<bool> = archive.files.iter().map(|f| f.has_crc).collect();
            let checks = take_over_checks(&mut archive, &spans);
            (archive, checks, had)
        };

        for name in ["solid-lzma2", "solid-copy"] {
            let (archive, checks, had) = open(name, fixture(name));
            assert_eq!(archive.blocks.len(), 1, "{name}");
            assert_eq!(checks.proofs, [Some(Proof { end: true })], "{name}");
            let with_data = archive.files.iter().filter(|f| f.has_stream).count();
            assert_eq!(with_data, 6, "{name}");
            for (i, file) in archive.files.iter().enumerate() {
                // Taken from sevenz-rust2 for every file with data, each of
                // which had one, and for the block.
                assert!(!file.has_crc, "{name}");
                assert_eq!(checks.crcs[i].is_some(), file.has_stream, "{name}");
                assert_eq!(had[i], file.has_stream, "{name}");
            }
            assert!(!archive.blocks[0].has_crc);
        }

        // Encrypted: never vouched for, nothing taken over.
        let (archive, checks, had) = open("encrypted", fixture("encrypted"));
        assert!(checks.proofs.iter().all(|p| p.is_none()));
        assert!(checks.crcs.iter().all(|c| c.is_none()));
        let has: Vec<bool> = archive.files.iter().map(|f| f.has_crc).collect();
        assert_eq!(has, had);
    }

    /// A 7z time is a FILETIME, which goes up to 2^64 - 1, while Windows'
    /// `SystemTime` ends at 2^63. Such a time is left out, as the same
    /// time in a ZIP's NTFS field is, rather than stopping the program.
    #[test]
    fn a_modification_time_the_system_cannot_hold_is_left_out() {
        let mut f = ArchiveEntry::new_file("late.txt");
        f.has_last_modified_date = true;
        for ticks in [1 << 63, u64::MAX] {
            f.last_modified_date = ticks.into();
            assert_eq!(item(&f).unwrap().mtime, fsutil::from_filetime(ticks));
        }
        f.last_modified_date = 133_000_000_000_000_000.into();
        let mtime = item(&f).unwrap().mtime.unwrap();
        assert_eq!(fsutil::epoch_secs(mtime), Some(1_655_526_400));
    }

    /// Archives from the real 7-Zip; see fixtures/7z/.
    fn fixture(name: &str) -> &'static [u8] {
        match name {
            "resets" => include_bytes!("fixtures/7z/resets.7z"),
            "dense" => include_bytes!("fixtures/7z/dense.7z"),
            "one-piece" => include_bytes!("fixtures/7z/one-piece.7z"),
            "lzma" => include_bytes!("fixtures/7z/lzma.7z"),
            "ppmd" => include_bytes!("fixtures/7z/ppmd.7z"),
            "filter" => include_bytes!("fixtures/7z/filter.7z"),
            "bcj2" => include_bytes!("fixtures/7z/bcj2.7z"),
            "encrypted" => include_bytes!("fixtures/7z/encrypted.7z"),
            "solid-lzma2" => include_bytes!("fixtures/7z/solid-lzma2.7z"),
            "solid-copy" => include_bytes!("fixtures/7z/solid-copy.7z"),
            "bcj-resets" => include_bytes!("fixtures/7z/bcj-resets.7z"),
            "arm64-resets" => include_bytes!("fixtures/7z/arm64-resets.7z"),
            "delta-resets" => include_bytes!("fixtures/7z/delta-resets.7z"),
            "bcj2-ultra" => include_bytes!("fixtures/7z/bcj2-ultra.7z"),
            "bcj2-resets" => include_bytes!("fixtures/7z/bcj2-resets.7z"),
            "bcj2-link" => include_bytes!("fixtures/7z/bcj2-link.7z"),
            "bcj2-stream" => include_bytes!("fixtures/7z/bcj2-stream.7z"),
            "bcj2-blocks" => include_bytes!("fixtures/7z/bcj2-blocks.7z"),
            _ => unreachable!(),
        }
    }

    /// `bytes` as an archive on disk, opened the way a fresh run opens it.
    fn opened(bytes: &[u8]) -> (TempDir, Arc<Storage>, Opened) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("a.7z");
        fs::write(&path, bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let opened = open(&storage, None, None, None).unwrap();
        (dir, storage, opened)
    }

    /// What `restarts` says about the one block with data a fixture holds.
    fn report(bytes: &[u8], budget: &mut lzma2::Budget) -> BlockRestarts {
        let (_dir, _storage, opened) = opened(bytes);
        let mut reports = opened
            .units
            .iter()
            .filter_map(|u| opened.format.restarts(u, budget));
        let report = reports.next().expect("a block with data");
        assert!(reports.next().is_none());
        report
    }

    /// Every file of a unit, one after another, as the extraction decodes
    /// them: each file's CRC-32 is checked on the way.
    struct Whole(Vec<u8>);

    impl Sink for Whole {
        fn item(&mut self, _item: &Item, data: &mut dyn Read) -> Result<()> {
            data.read_to_end(&mut self.0)?;
            Ok(())
        }
    }

    /// The claim the map stands for, on 7-Zip's own output: a fresh decoder
    /// started at a reported point, given nothing that comes before it,
    /// produces the bytes the block's ordinary decode has from there on.
    #[test]
    fn decoding_from_every_restart_point_matches_the_whole_block() {
        const MIB: u64 = 1 << 20;
        for (name, outputs) in [
            ("resets", vec![MIB, 2 * MIB]),
            ("dense", vec![1 << 17, 2 << 17, 3 << 17, 4 << 17]),
            ("one-piece", vec![]),
        ] {
            let bytes = fixture(name);
            let (dir, storage, opened) = opened(bytes);
            let unit = opened.units.iter().find(|u| u.key == 0).unwrap();
            let mut whole = Whole(Vec::new());
            let mut worker = opened.format.worker(1).unwrap();
            worker.extract(unit, &mut whole).unwrap();
            let whole = whole.0;

            let mut reader = storage.reader(None);
            let archive = Archive::read(&mut reader, &Password::empty()).unwrap();
            let s = lzma2_stream(&archive, 0).unwrap();
            assert_eq!(s.output, whole.len() as u64, "{name}");
            let dict = lzma2::dict_size(archive.blocks[0].coders[0].properties()[0]).unwrap();
            let budget = &mut lzma2::Budget::default();
            let map = lzma2::map(&mut reader, s.start, s.len, s.output, budget).unwrap();
            let found: Vec<u64> = map.points.iter().map(|p| p.output).collect();
            assert_eq!(found, outputs, "{name}");

            let stream = &bytes[s.start as usize..(s.start + s.len) as usize];
            let mut starts = vec![(0, 0)];
            starts.extend(map.points.iter().map(|p| (p.packed, p.output)));
            for (i, &(packed, output)) in starts.iter().enumerate() {
                // The slice begins at the point, so nothing before it can
                // be read, and the decoder gets no dictionary.
                let mut rest = Vec::new();
                Lzma2Reader::new(&stream[packed as usize..], dict, None)
                    .read_to_end(&mut rest)
                    .unwrap();
                assert!(rest == whole[output as usize..], "{name}: point {i}");
                // The piece up to the next point alone, as a run that
                // restarts there would decode it.
                let next = starts.get(i + 1).map_or(s.output, |n| n.1);
                let mut piece = vec![0; (next - output) as usize];
                Lzma2Reader::new(&stream[packed as usize..], dict, None)
                    .read_exact(&mut piece)
                    .unwrap();
                assert!(piece == whole[output as usize..next as usize]);
            }

            let report = opened.format.restarts(unit, budget).unwrap();
            assert_eq!(
                report,
                BlockRestarts {
                    packed: s.len,
                    unpacked: s.output,
                    method: "LZMA2".into(),
                    restarts: Restarts::Mapped {
                        points: outputs.len() as u64,
                        widest: map.widest(),
                        estimated: false,
                    },
                },
                "{name}"
            );
            // Finding them read the archive and wrote nothing.
            assert!(fs::read(dir.path().join("a.7z")).unwrap() == bytes);
        }
    }

    /// An archive of three blocks: LZMA2 alone, then x86 BCJ in front of
    /// LZMA2 with dictionary resets, then LZMA2 alone again.
    /// Each block's stream is found by its own LZMA2 coder and pack stream,
    /// not by the first block's numbers, and the walk of each from its start
    /// and from every point gives what the block decoder gives.
    #[test]
    fn every_block_of_a_mixed_archive_walks_from_its_own_points() {
        use sevenz_rust2::encoder_options::Lzma2Options;
        use sevenz_rust2::{EncoderConfiguration, EncoderMethod, SourceReader};

        // x86-like code: CALLs to a few targets among short instructions.
        let code = |len: usize, seed: u32| {
            let mut x = seed;
            let mut out = Vec::with_capacity(len + 5);
            while out.len() < len {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if (x >> 16).is_multiple_of(4) {
                    let rel = (4096 * (1 + (x >> 8) % 40)).wrapping_sub(out.len() as u32 + 5);
                    out.push(0xE8);
                    out.extend(rel.to_le_bytes());
                } else {
                    out.extend([0x48, 0x89, (x >> 20) as u8 & 0x0F]);
                }
            }
            out.truncate(len);
            out
        };
        let mt = || -> EncoderConfiguration { Lzma2Options::from_level_mt(1, 2, 64 * 1024).into() };
        let blocks: [(&str, Vec<EncoderConfiguration>, Vec<u8>); 3] = [
            (
                "a/one.bin",
                vec![EncoderConfiguration::new(EncoderMethod::LZMA2)],
                code(5_000, 1),
            ),
            (
                "b/tool.exe",
                vec![mt(), EncoderMethod::BCJ_X86_FILTER.into()],
                code(300_000, 2),
            ),
            ("c/data.bin", vec![mt()], code(300_000, 3)),
        ];
        let mut w = ArchiveWriter::new(io::Cursor::new(Vec::new())).unwrap();
        for (name, methods, data) in &blocks {
            w.set_content_methods(methods.clone());
            w.push_archive_entries(
                vec![ArchiveEntry::new_file(name)],
                vec![SourceReader::new(io::Cursor::new(data.clone()))],
            )
            .unwrap();
        }
        let bytes = w.finish().unwrap().into_inner();

        let (_dir, _storage, opened) = opened(&bytes);
        let archive = Archive::read(&mut io::Cursor::new(&bytes), &Password::empty()).unwrap();
        assert_eq!(archive.blocks.len(), 3);
        for (key, (name, _, data)) in blocks.iter().enumerate() {
            let s = lzma2_stream(&archive, key).unwrap();
            let folder = &archive.blocks[key];
            assert_eq!(
                folder.coders[s.coder].encoder_method_id(),
                sevenz_rust2::EncoderMethod::ID_LZMA2,
                "{name}"
            );
            assert_eq!(s.output, folder.get_unpack_size(), "{name}");
            assert_eq!(s.output, data.len() as u64, "{name}");
            assert_eq!(s.filter.is_some(), key == 1, "{name}");

            let unit = opened.units.iter().find(|u| u.key == key).unwrap();
            let report = opened
                .format
                .restarts(unit, &mut lzma2::Budget::default())
                .unwrap();
            let Restarts::Mapped { points, .. } = report.restarts else {
                panic!("{name}: {:?}", report.restarts);
            };
            // sevenz-rust2's writer resets the dictionary in the filtered
            // block, not always in a block of LZMA2 alone; its sizes above
            // are what would go wrong there.
            assert!(points > 0 || key != 1, "{name}: {report:?}");

            let dict = lzma2::dict_size(folder.coders[s.coder].properties()[0]).unwrap();
            let map = lzma2::map(
                &mut io::Cursor::new(&bytes),
                s.start,
                s.len,
                s.output,
                &mut lzma2::Budget::default(),
            )
            .unwrap();
            let first = archive.stream_map.block_first_file_index[key];
            let block = || sevenz_walk::Block {
                start: s.start,
                len: s.len,
                output: s.output,
                dict,
                filter: s.filter,
                bcj2: None,
                points: map.points.clone(),
                files: unit
                    .items
                    .iter()
                    .zip(&archive.files[first..])
                    .map(|(item, f)| sevenz_walk::File {
                        item: item.clone(),
                        crc: f.has_crc.then_some(f.crc as u32),
                    })
                    .collect(),
            };
            let mut w = sevenz_walk::Walker::new(io::Cursor::new(&bytes), block(), None).unwrap();
            let (all, handed) = walked(&mut w);
            assert!(all == *data, "{name}: from the start");
            assert_eq!(handed.len(), map.points.len(), "{name}");
            for point in &handed {
                let reader = Floor {
                    inner: io::Cursor::new(&bytes),
                    floor: point.bit / 8,
                };
                let at = point.stream.as_ref().unwrap().tar_pos as usize;
                let mut w = sevenz_walk::Walker::new(reader, block(), Some(point)).unwrap();
                assert!(walked(&mut w).0 == data[at..], "{name}: from {at}");
            }
        }
    }

    /// `bcj2_stream` reads which coder and packed stream feed BCJ2 from the
    /// `Debug` form of sevenz-rust2's parsed block, since the fields are not
    /// public. If a new sevenz-rust2 prints them differently, this fails
    /// here, instead of every BCJ2 block quietly going back to being freed
    /// whole.
    #[test]
    fn sevenz_rust2_still_prints_what_bcj2_stream_reads() {
        for name in ["bcj2-resets", "bcj2-ultra", "bcj2"] {
            let archive =
                Archive::read(&mut io::Cursor::new(fixture(name)), &Password::empty()).unwrap();
            let debug = format!("{:?}", archive.blocks[0]);
            let what = format!(
                "{name}: sevenz-rust2's Debug form of a block has changed, so bcj2_stream can no \
                 longer read it. Update bcj2_stream for the new form (or use an accessor if the \
                 new version has one). The block now reads: {debug}"
            );
            assert_eq!(
                debug_list(&debug, "packed_streams").and_then(debug_numbers),
                Some(vec![2, 6, 1, 0]),
                "{what}"
            );
            assert_eq!(
                debug_list(&debug, "bind_pairs"),
                Some(
                    "BindPair { in_index: 5, out_index: 0 }, BindPair { in_index: 4, out_index: 1 \
                     }, BindPair { in_index: 3, out_index: 2 }"
                ),
                "{what}"
            );
            assert!(debug.contains("total_input_streams: 7,"), "{what}");
            assert!(bcj2_stream(&archive, 0).is_ok(), "{what}");
        }
    }

    /// Block `key` of a BCJ2 fixture as the walk takes it, its streams, and
    /// what sevenz-rust2's decoder gives for it.
    fn bcj2_case(bytes: &[u8], key: usize) -> (sevenz_walk::Block, Bcj2Stream, Vec<u8>) {
        let (_dir, _storage, opened) = opened(bytes);
        let unit = opened.units.iter().find(|u| u.key == key).unwrap();
        let mut whole = Whole(Vec::new());
        let mut worker = opened.format.worker(1).unwrap();
        worker.extract(unit, &mut whole).unwrap();
        let archive = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
        let s = bcj2_stream(&archive, key).unwrap();
        let dict =
            lzma2::dict_size(archive.blocks[key].coders[s.main.coder].properties()[0]).unwrap();
        let map = lzma2::map(
            &mut io::Cursor::new(bytes),
            s.main.start,
            s.main.len,
            s.main.output,
            &mut lzma2::Budget::default(),
        )
        .unwrap();
        let first = archive.stream_map.block_first_file_index[key];
        let block = sevenz_walk::Block {
            start: s.main.start,
            len: s.main.len,
            output: s.layout.size,
            dict,
            filter: None,
            bcj2: Some(s.layout.clone()),
            points: map.points.clone(),
            files: unit
                .items
                .iter()
                .zip(&archive.files[first..])
                .map(|(item, f)| sevenz_walk::File {
                    item: item.clone(),
                    crc: f.has_crc.then_some(f.crc as u32),
                })
                .collect(),
        };
        (block, s, whole.0)
    }

    type Held = Floor<io::Cursor<Vec<u8>>>;

    /// Readers of `bytes` for a BCJ2 walk: MAIN's, held to `floor`, and its
    /// other streams', never held.
    fn bcj2_readers(bytes: &[u8], floor: u64) -> (Held, [Held; 3]) {
        let open = |floor| Floor {
            inner: io::Cursor::new(bytes.to_vec()),
            floor,
        };
        (open(floor), std::array::from_fn(|_| open(0)))
    }

    /// The space check's bound on a BCJ2 block's profile, worked out from
    /// its header, is never below what a walk of the block measures, from
    /// its start and from every point: it may count on less freeing than
    /// the walk will do, never on more.
    #[test]
    fn the_bcj2_bound_is_never_below_what_the_walk_measures() {
        for name in [
            "bcj2-resets",
            "bcj2-link",
            "bcj2-stream",
            "bcj2-ultra",
            "bcj2-blocks",
        ] {
            let bytes = fixture(name);
            let archive = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
            for key in 0..archive.blocks.len() {
                let (block, s, _) = bcj2_case(bytes, key);
                let targets = s.layout.call.unpack + s.layout.jump.unpack;
                let at = |bound: (u64, u64, i128, u64),
                          measured: (u64, u64, i128, u64),
                          from: &str| {
                    let what = format!("{name} block {key} from {from}: {bound:?} {measured:?}");
                    assert_eq!((bound.0, bound.1), (measured.0, measured.1), "{what}");
                    assert!(bound.2 >= measured.2 && bound.3 >= measured.3, "{what}");
                };
                let (main, sides) = bcj2_readers(bytes, 0);
                let mut w = sevenz_walk::Walker::with_sides(main, Some(sides), block.clone(), None)
                    .unwrap();
                let (_, points) = walked(&mut w);
                let (main, sides) = bcj2_readers(bytes, 0);
                let mut w = sevenz_walk::Walker::with_sides(main, Some(sides), block.clone(), None)
                    .unwrap();
                at(
                    block.profile_bound(None, targets).key(),
                    sevenz_walk::measure(&mut w, s.main.start),
                    "the start",
                );
                for (point, p) in points.iter().zip(&block.points) {
                    let out = point.stream.as_ref().unwrap().tar_pos;
                    let (main, sides) = bcj2_readers(bytes, point.bit / 8);
                    let mut w = sevenz_walk::Walker::with_sides(
                        main,
                        Some(sides),
                        block.clone(),
                        Some(point),
                    )
                    .unwrap();
                    at(
                        block.profile_bound(Some((*p, out)), targets).key(),
                        sevenz_walk::measure(&mut w, point.bit / 8),
                        &format!("output {out}"),
                    );
                }
            }
        }
    }

    /// A BCJ2 block's profile is the header bound until the engine's
    /// checking walk has run, and then exactly what that walk measured
    /// through its own meter: what a separate measuring walk gives.
    #[test]
    fn a_bcj2_profile_is_the_check_walks_measure_once_it_has_run() {
        use super::super::targz::Event;
        let mut differs = 0;
        for name in ["bcj2-resets", "bcj2-link", "bcj2-stream"] {
            let bytes = fixture(name);
            let (_dir, storage, _opened) = opened(bytes);
            let (block, s, _) = bcj2_case(bytes, 0);
            let targets = s.layout.call.unpack + s.layout.jump.unpack;
            let bound = block.profile_bound(None, targets);
            let stream = BlockStream {
                storage: storage.clone(),
                profile: bound.clone(),
                block: block.clone(),
                sums: Arc::default(),
                measured: Arc::default(),
            };
            assert_eq!(stream.profile().key(), bound.key(), "{name}");

            // The engine's checking walk: it records, and measures.
            let mut check = stream.walk(None).unwrap();
            while !matches!(check.next(70_000).unwrap(), Event::End) {}
            drop(check);
            let (main, sides) = bcj2_readers(bytes, 0);
            let mut w = sevenz_walk::Walker::with_sides(main, Some(sides), block, None).unwrap();
            let measured = sevenz_walk::measure(&mut w, s.main.start);
            assert_eq!(stream.profile().key(), measured, "{name}");
            differs += usize::from(measured != bound.key());
        }
        // Else the bound alone would pass for the measure.
        assert!(differs > 0);
    }

    /// An archive of three BCJ2 blocks: each one's four streams are its
    /// own, MAIN first among them, and each walks from its start and from
    /// every point as sevenz-rust2 decodes it.
    #[test]
    fn every_bcj2_block_of_an_archive_walks_from_its_own_points() {
        let bytes = fixture("bcj2-blocks");
        let archive = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
        assert_eq!(archive.blocks.len(), 3);
        let (starts, _) = block_starts(&archive).unwrap();
        let mut with_points = 0;
        for (key, &start) in starts.iter().enumerate() {
            let (block, s, whole) = bcj2_case(bytes, key);
            assert_eq!(s.main.start, start, "block {key}: MAIN first");
            let (main, sides) = bcj2_readers(bytes, 0);
            let mut w =
                sevenz_walk::Walker::with_sides(main, Some(sides), block.clone(), None).unwrap();
            let (all, points) = walked(&mut w);
            assert!(all == whole, "block {key} from its start");
            with_points += usize::from(!points.is_empty());
            for point in &points {
                let at = point.stream.as_ref().unwrap().tar_pos as usize;
                let (main, sides) = bcj2_readers(bytes, point.bit / 8);
                let mut w =
                    sevenz_walk::Walker::with_sides(main, Some(sides), block.clone(), Some(point))
                        .unwrap();
                assert!(walked(&mut w).0 == whole[at..], "block {key} from {at}");
            }
        }
        // The two blocks of code have points; the text one is too small.
        assert_eq!(with_points, 2);
    }

    /// BCJ2 blocks as 7-Zip writes them, its Ultra chain included: the four
    /// streams are found by the coders and packed streams that feed BCJ2,
    /// MAIN lies first in the archive, and a walk from the start and from
    /// every restart point of MAIN gives what sevenz-rust2's decoder gives.
    /// From a point, MAIN is never read before it, and CALL, JUMP and RC are
    /// read from their starts again and must read as they did.
    #[test]
    fn a_bcj2_block_walks_from_every_main_point() {
        for (name, resets) in [
            ("bcj2-resets", true),
            ("bcj2-link", true),
            ("bcj2-ultra", false),
            ("bcj2", false),
        ] {
            let bytes = fixture(name);
            let (_dir, _storage, opened) = opened(bytes);
            let unit = opened.units.iter().find(|u| u.key == 0).unwrap();
            let mut whole = Whole(Vec::new());
            let mut worker = opened.format.worker(1).unwrap();
            worker.extract(unit, &mut whole).unwrap();
            let whole = whole.0;

            let archive = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
            assert_eq!(lzma2_stream(&archive, 0).unwrap_err(), Unmapped::Bcj2);
            let s = bcj2_stream(&archive, 0).unwrap();
            let l = &s.layout;
            assert_eq!(l.size, whole.len() as u64, "{name}");
            // 7-Zip lays MAIN out first, then RC, CALL and JUMP.
            assert!(
                s.main.start < l.rc.start
                    && l.rc.start < l.call.span.start
                    && l.call.span.start < l.jump.span.start,
                "{name}: {s:?}"
            );
            let dict =
                lzma2::dict_size(archive.blocks[0].coders[s.main.coder].properties()[0]).unwrap();
            let map = lzma2::map(
                &mut io::Cursor::new(bytes),
                s.main.start,
                s.main.len,
                s.main.output,
                &mut lzma2::Budget::default(),
            )
            .unwrap();
            assert_eq!(!map.points.is_empty(), resets, "{name}");
            let first = archive.stream_map.block_first_file_index[0];
            let block = || sevenz_walk::Block {
                start: s.main.start,
                len: s.main.len,
                output: l.size,
                dict,
                filter: None,
                bcj2: Some(l.clone()),
                points: map.points.clone(),
                files: unit
                    .items
                    .iter()
                    .zip(&archive.files[first..])
                    .map(|(item, f)| sevenz_walk::File {
                        item: item.clone(),
                        crc: f.has_crc.then_some(f.crc as u32),
                    })
                    .collect(),
            };
            // One reader type for MAIN and the others: the others are
            // never held to a floor.
            let open = |b: &[u8], floor: u64| Floor {
                inner: io::Cursor::new(b.to_vec()),
                floor,
            };
            let sides = |b: &[u8]| -> [Floor<io::Cursor<Vec<u8>>>; 3] {
                std::array::from_fn(|_| open(b, 0))
            };
            let mut w =
                sevenz_walk::Walker::with_sides(open(bytes, 0), Some(sides(bytes)), block(), None)
                    .unwrap();
            let (all, points) = walked(&mut w);
            assert!(all == whole, "{name}: from the start");
            assert_eq!(points.len(), map.points.len(), "{name}");
            for (point, at) in points.iter().zip(&map.points) {
                assert_eq!(point.bit, (s.main.start + at.packed) * 8, "{name}");
                let tar_pos = point.stream.as_ref().unwrap().tar_pos;
                // Every target put back adds to the output.
                assert!(tar_pos >= at.output, "{name}");
                let reader = Floor {
                    inner: io::Cursor::new(bytes.to_vec()),
                    floor: point.bit / 8,
                };
                let mut w = sevenz_walk::Walker::with_sides(
                    reader,
                    Some(sides(bytes)),
                    block(),
                    Some(point),
                )
                .unwrap();
                let (rest, _) = walked(&mut w);
                assert!(rest == whole[tar_pos as usize..], "{name}: at {tar_pos}");

                // RC, CALL or JUMP reading other bytes up to the point than
                // the run that saved it read: the CRC-32 the point keeps of
                // each (the last 4 of each 12 bytes at the window's end) no
                // longer matches, and the resume is refused as such.
                for side in 0..3 {
                    let mut wrong = point.clone();
                    let window = &mut wrong.stream.as_mut().unwrap().window;
                    let at = window.len() - 36 + 12 * side + 8;
                    window[at] ^= 0x01;
                    let resumed = sevenz_walk::Walker::with_sides(
                        open(bytes, 0),
                        Some(sides(bytes)),
                        block(),
                        Some(&wrong),
                    );
                    match resumed {
                        Err(e) => assert!(
                            e.is::<sevenz_walk::ReadChanged>(),
                            "{name}: at {tar_pos}, side {side}: {e:#}"
                        ),
                        Ok(_) => panic!("{name}: at {tar_pos}, side {side} was taken"),
                    }
                }
            }
        }
    }

    /// Refuses every read before `floor`, as an archive whose front is
    /// already freed would.
    struct Floor<R> {
        inner: R,
        floor: u64,
    }

    impl<R: Read + Seek> Read for Floor<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.inner.stream_position()? < self.floor {
                return Err(io::Error::other("a read before the restart point"));
            }
            self.inner.read(buf)
        }
    }

    impl<R: Seek> Seek for Floor<R> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    /// Everything a walk hands out, in order, and the resume points it
    /// passes.
    fn walked(
        w: &mut sevenz_walk::Walker<impl Read + Seek>,
    ) -> (Vec<u8>, Vec<crate::journal::Resume>) {
        use super::super::targz::Event;
        let (mut bytes, mut points) = (Vec::new(), Vec::new());
        loop {
            match w.next(70_000).unwrap() {
                Event::Data(d) => bytes.extend(d),
                Event::Entry {
                    link: Some(target), ..
                } => bytes.extend(target),
                Event::Point => points.push(w.point().unwrap()),
                Event::End => return (bytes, points),
                Event::Entry { .. } | Event::FileEnd => {}
            }
        }
    }

    /// The walker's output is the block decoder's, from the start and from
    /// every restart point, and a point's reader is never asked for what
    /// lies before it.
    #[test]
    fn the_walker_matches_the_block_decoder_from_every_restart_point() {
        for name in [
            "resets",
            "dense",
            "one-piece",
            "solid-lzma2",
            "bcj-resets",
            "arm64-resets",
            "delta-resets",
        ] {
            let bytes = fixture(name);
            let (_dir, _storage, opened) = opened(bytes);
            let unit = opened.units.iter().find(|u| u.key == 0).unwrap();
            let mut whole = Whole(Vec::new());
            let mut worker = opened.format.worker(1).unwrap();
            worker.extract(unit, &mut whole).unwrap();
            let whole = whole.0;

            let archive = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
            let s = lzma2_stream(&archive, 0).unwrap();
            let dict = lzma2::dict_size(archive.blocks[0].coders[s.coder].properties()[0]).unwrap();
            let budget = &mut lzma2::Budget::default();
            let map = lzma2::map(
                &mut io::Cursor::new(bytes),
                s.start,
                s.len,
                s.output,
                budget,
            )
            .unwrap();
            let first = archive.stream_map.block_first_file_index[0];
            let block = || sevenz_walk::Block {
                start: s.start,
                len: s.len,
                output: s.output,
                dict,
                filter: s.filter,
                bcj2: None,
                points: map.points.clone(),
                files: unit
                    .items
                    .iter()
                    .zip(&archive.files[first..])
                    .map(|(item, f)| sevenz_walk::File {
                        item: item.clone(),
                        crc: f.has_crc.then_some(f.crc as u32),
                    })
                    .collect(),
            };

            let mut w = sevenz_walk::Walker::new(io::Cursor::new(bytes), block(), None).unwrap();
            let (all, points) = walked(&mut w);
            assert!(all == whole, "{name}: from the start");
            assert_eq!(points.len(), map.points.len(), "{name}");
            for (point, at) in points.iter().zip(&map.points) {
                assert_eq!(point.bit, (s.start + at.packed) * 8, "{name}");
                let tar_pos = point.stream.as_ref().unwrap().tar_pos;
                assert_eq!(tar_pos, at.output, "{name}");

                let reader = Floor {
                    inner: io::Cursor::new(bytes),
                    floor: point.bit / 8,
                };
                let mut w = sevenz_walk::Walker::new(reader, block(), Some(point)).unwrap();
                let (rest, _) = walked(&mut w);
                assert!(rest == whole[tar_pos as usize..], "{name}: at {tar_pos}");

                // What the space check is told about the rest of the block
                // from here, worked out without decoding, is what the walk
                // measures.
                let mut w =
                    sevenz_walk::Walker::new(io::Cursor::new(bytes), block(), Some(point)).unwrap();
                let measured = sevenz_walk::measure(&mut w, point.bit / 8);
                assert_eq!(
                    block().profile(Some(*at)).key(),
                    measured,
                    "{name}: at {tar_pos}"
                );
            }
            let mut w = sevenz_walk::Walker::new(io::Cursor::new(bytes), block(), None).unwrap();
            let measured = sevenz_walk::measure(&mut w, s.start);
            assert_eq!(
                block().profile(None).key(),
                measured,
                "{name}: from the start"
            );

            // A map that has a real reset chunk at the right archive byte
            // but an output offset one byte off. One byte short, the
            // decoder has already read the whole LZMA chunk before it, so
            // the archive position alone looks right. The walk hands out
            // every point before it and refuses this one.
            use super::super::targz::Event;
            for (k, at) in map.points.iter().enumerate() {
                for shift in [-1i64, 1] {
                    let mut wrong = block();
                    wrong.points[k].output = at.output.checked_add_signed(shift).unwrap();
                    let mut w =
                        sevenz_walk::Walker::new(io::Cursor::new(bytes), wrong, None).unwrap();
                    let mut handed = Vec::new();
                    let refused = loop {
                        match w.next(70_000) {
                            Ok(Event::Point) => handed.push(w.point().unwrap().bit / 8),
                            Ok(Event::End) => break false,
                            Ok(_) => {}
                            Err(_) => break true,
                        }
                    };
                    let what = format!("{name}: point {k} moved by {shift}");
                    assert!(refused, "{what}: the walk ended");
                    assert!(
                        !handed.contains(&(s.start + at.packed)),
                        "{what}: the point was handed out"
                    );
                    // With a filter the packed bytes are checked when
                    // LZMA2's output reaches a point, which can be before
                    // the filter's output reaches the point before it.
                    let least = if s.filter.is_some() {
                        k.saturating_sub(1)
                    } else {
                        k
                    };
                    assert!((least..=k).contains(&handed.len()), "{what}");
                }
            }
        }
    }

    /// 7-Zip stores a block that starts in data it cannot compress, and the
    /// chunk that resets the dictionary is then an uncompressed one.
    #[test]
    fn an_uncompressed_chunk_can_be_a_restart_point() {
        let bytes = fixture("dense");
        let archive = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
        let s = lzma2_stream(&archive, 0).unwrap();
        let map = lzma2::map(
            &mut io::Cursor::new(bytes),
            s.start,
            s.len,
            s.output,
            &mut lzma2::Budget::default(),
        )
        .unwrap();
        let controls: Vec<u8> = map
            .points
            .iter()
            .map(|p| bytes[(s.start + p.packed) as usize])
            .collect();
        assert!(matches!(
            controls[..],
            [0xE0..=0xFF, 0xE0..=0xFF, 0xE0..=0xFF, 0x01]
        ));
    }

    #[test]
    fn a_block_without_a_map_says_why() {
        let mut cases = vec![("lzma", "LZMA", Unmapped::Lzma)];
        // The two that only open with their decoder built in.
        if coder_supported(sevenz_rust2::EncoderMethod::ID_PPMD) {
            cases.push(("ppmd", "PPMD", Unmapped::OtherMethod));
        }
        if coder_supported(sevenz_rust2::EncoderMethod::ID_AES256_SHA256) {
            cases.push(("encrypted", "LZMA2 AES256_SHA256", Unmapped::Encrypted));
        }
        for (name, method, why) in cases {
            let report = report(fixture(name), &mut lzma2::Budget::default());
            assert_eq!(report.method, method, "{name}");
            assert_eq!(report.restarts, Restarts::Unmapped(why), "{name}");
            assert!(report.packed > 0 && report.unpacked > report.packed);
        }
        // A filter in front of LZMA2 is searched like LZMA2 alone. This one
        // was written on one thread, in one piece.
        let report = report(fixture("filter"), &mut lzma2::Budget::default());
        assert_eq!(report.method, "BCJ_X86 LZMA2");
        assert!(matches!(
            report.restarts,
            Restarts::Mapped { points: 0, .. }
        ));
    }

    /// Blocks with a BCJ, ARM64 or Delta filter in front of LZMA2 written
    /// on several threads have restart points, as LZMA2 alone does.
    #[test]
    fn a_filtered_block_has_restart_points() {
        for (name, method) in [
            ("bcj-resets", "BCJ_X86 LZMA2"),
            ("arm64-resets", "BCJ_ARM64 LZMA2"),
            ("delta-resets", "DELTA LZMA2"),
            // BCJ2's MAIN stream, which a restart frees.
            ("bcj2-resets", "BCJ2 LZMA2 LZMA LZMA"),
        ] {
            let report = report(fixture(name), &mut lzma2::Budget::default());
            assert_eq!(report.method, method, "{name}");
            assert!(
                matches!(report.restarts, Restarts::Mapped { points: 2.., .. }),
                "{name}: {:?}",
                report.restarts
            );
        }
    }

    /// A block whose chunk headers do not hold together is reported as such
    /// and nothing more: `check` still answers.
    #[test]
    fn damaged_or_endless_chunk_headers_are_not_mapped() {
        let good = fixture("dense");
        let archive = Archive::read(&mut io::Cursor::new(good), &Password::empty()).unwrap();
        let s = lzma2_stream(&archive, 0).unwrap();
        let budget = &mut lzma2::Budget::default();
        let map = lzma2::map(&mut io::Cursor::new(good), s.start, s.len, s.output, budget).unwrap();

        let invalid = Restarts::Unmapped(Unmapped::Invalid);
        for point in &map.points {
            let mut bytes = good.to_vec();
            bytes[(s.start + point.packed) as usize] = 0x03;
            assert_eq!(report(&bytes, budget).restarts, invalid);
        }
        // A chunk header where the stream's end marker was.
        let mut bytes = good.to_vec();
        bytes[(s.start + s.len - 1) as usize] = 0x80;
        assert_eq!(report(&bytes, budget).restarts, invalid);
        // A dictionary reset turned into a chunk that needs what came
        // before it: one point fewer, and still a valid stream.
        let mut bytes = good.to_vec();
        let at = (s.start + map.points[3].packed) as usize;
        assert_eq!(bytes[at], 0x01);
        bytes[at] = 0x02;
        assert!(matches!(
            report(&bytes, budget).restarts,
            Restarts::Mapped { points: 3, .. }
        ));

        let too_long = Restarts::Unmapped(Unmapped::TooLong);
        assert_eq!(report(good, &mut lzma2::Budget::of(3)).restarts, too_long);
    }

    /// Through a job, as the command line asks: the block with data is
    /// reported, the unit of folders is not, and a block this small is not
    /// among the large ones.
    #[test]
    fn a_job_reports_its_blocks() {
        use crate::session::{self, State};

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("a.7z");
        fs::write(&path, fixture("resets")).unwrap();
        let (primary, paths) = session::locate(&path).unwrap();
        let reads = Arc::default();
        let output = session::Output::Default;
        let Ok(State::Fresh(job, _)) =
            session::open(&primary, &paths, output, None, false, None, &reads)
        else {
            panic!("a fresh archive");
        };
        assert!(job.units.len() > 1);
        let all = job.block_restarts(0, &|| false);
        assert_eq!(all.len(), 1);
        assert!(matches!(
            all[0].restarts,
            Restarts::Mapped { points: 2, widest, estimated: false } if widest == 1 << 20
        ));
        assert!(job.large_block_restarts(&|| false).is_empty());

        // A caller that ends the walk gets the part that was read, marked
        // as a part: the block is 275,717 bytes, a little more than a read.
        let stopped = |after: u32| {
            let asked = std::cell::Cell::new(0);
            let all = job.block_restarts(0, &|| asked.replace(asked.get() + 1) >= after);
            assert_eq!((all.len(), &all[0].method[..]), (1, "LZMA2"));
            assert_eq!(all[0].unpacked, 2_240_025);
            all[0].restarts
        };
        let none = Restarts::Partial {
            points: 0,
            output: 0,
        };
        assert_eq!(stopped(0), none);
        let Restarts::Partial { points, output } = stopped(1) else {
            panic!("one read does not reach the block's end");
        };
        assert!(points <= 2 && output > 0 && output < 2_240_025);
        assert!(output > points << 20, "{points} points in {output} bytes");
        assert!(matches!(stopped(2), Restarts::Mapped { points: 2, .. }));
    }

    /// A walk ended part way never passes for the whole: the count is of
    /// the part, no spacing is given, and the block is not called free of
    /// restart points because none was reached.
    #[test]
    fn a_stopped_walk_is_reported_as_partial() {
        let stop = || true;
        for name in ["resets", "dense", "one-piece"] {
            let mut budget = lzma2::Budget::default().until(&stop);
            let report = report(fixture(name), &mut budget);
            let none = Restarts::Partial {
                points: 0,
                output: 0,
            };
            assert_eq!(report.restarts, none, "{name}");
            assert!(report.packed > 0 && report.unpacked > report.packed);
        }
        // What is not searched says why, read or not.
        let mut budget = lzma2::Budget::default().until(&stop);
        assert_eq!(
            report(fixture("lzma"), &mut budget).restarts,
            Restarts::Unmapped(Unmapped::Lzma)
        );
    }

    #[test]
    fn numbers_read_as_7z_writes_them() {
        let read = |bytes: &[u8]| number(&mut &bytes[..]).unwrap();
        assert_eq!(read(&[0x7F]), 0x7F);
        assert_eq!(read(&[0x81, 0x23]), 0x123);
        assert_eq!(read(&[0xC1, 0x23, 0x45]), 0x14523);
        assert_eq!(read(&[0xFF, 1, 2, 3, 4, 5, 6, 7, 8]), 0x0807060504030201);
    }

    /// The method is named when the decoder has a name for it, and its bytes
    /// when it doesn't, and only a fresh run claims nothing was modified.
    #[test]
    fn an_unsupported_method_says_what_and_whether_anything_was_touched() {
        let lzs = &[0x04, 0xF7, 0x11, 0x05];
        let fresh = format!("{:#}", unsupported_method(lzs, true));
        assert!(fresh.contains("the LZS compression method"), "{fresh}");
        assert!(fresh.contains("Nothing was modified"), "{fresh}");

        assert!(fresh.contains("7-Zip ZS can extract it"), "{fresh}");

        let resumed = format!("{:#}", unsupported_method(lzs, false));
        assert!(!resumed.contains("Nothing was modified"), "{resumed}");
        assert!(
            resumed
                .contains("Run `hatchzip restore` on it, then 7-Zip ZS can extract what is left"),
            "{resumed}"
        );

        let deflate64 = format!("{:#}", unsupported_method(&[0x04, 0x01, 0x09], true));
        assert!(deflate64.contains("; 7-Zip can extract it"), "{deflate64}");

        let unknown = format!("{:#}", unsupported_method(&[0x1F, 0x2E], true));
        assert!(unknown.contains("1F 2E"), "{unknown}");
        assert!(
            unknown.contains("7-Zip, or the program that created it, can extract it"),
            "{unknown}"
        );
    }

    /// What a fresh run says when it cannot read the header, in plain words.
    fn refusal(bytes: &[u8]) -> anyhow::Error {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("a.7z");
        fs::write(&path, bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let Err(e) = open(&storage, None, None, None) else {
            panic!("opened");
        };
        e
    }

    fn assert_plain(message: &str) {
        for debug in ["(", "{", "[", "..", "\"\""] {
            assert!(!message.contains(debug), "{message}");
        }
    }

    #[test]
    fn a_file_without_the_7z_signature_says_so_plainly() {
        let mut bytes = b"PK\x03\x04 not a 7z archive".to_vec();
        bytes.resize(64, 0);
        let e = format!("{:#}", refusal(&bytes));
        assert!(e.contains("not a 7z archive"), "{e}");
        assert!(e.contains("Nothing was modified"), "{e}");
        assert_plain(&e);
    }

    #[test]
    fn a_truncated_archive_says_it_was_cut_short_and_what_to_do() {
        let whole = fixture("dense");
        let e = refusal(&whole[..whole.len() / 2]);
        assert!(super::super::reads_cut_short(&e), "{e:#}");
        assert!(e.is::<super::super::Damaged>(), "{e:#}");
        let e = format!("{e:#}");
        assert!(
            e.contains(
                "it was cut short, like a download that stopped early or a split set missing \
                 its later parts. Nothing was modified; download it again, or put every part \
                 of the set next to it"
            ),
            "{e}"
        );
        assert_plain(&e);
    }

    #[test]
    fn sevenz_errors_are_described_without_their_debug_form() {
        use sevenz_rust2::Error as E;
        let method = describe(&E::UnsupportedCompressionMethod("LZS".into()));
        assert!(method.contains("compression method LZS"), "{method}");
        assert!(method.contains("7-Zip ZS can extract it"), "{method}");
        assert_plain(&method);
        let method = describe(&E::UnsupportedCompressionMethod("DEFLATE64".into()));
        assert!(method.contains("; 7-Zip can extract it"), "{method}");
        let method = describe(&E::UnsupportedCompressionMethod("[31, 46]".into()));
        assert!(
            method.contains("7-Zip, or the program that created it, can extract it"),
            "{method}"
        );

        for e in [
            E::ChecksumVerificationFailed,
            E::NextHeaderCrcMismatch,
            E::MaybeBadPassword(io::Error::from(io::ErrorKind::InvalidData)),
            E::Io(io::Error::other(E::ChecksumVerificationFailed), "".into()),
        ] {
            assert_eq!(describe(&e), "damaged or the password is wrong");
        }
        let eof = E::Io(io::Error::from(io::ErrorKind::UnexpectedEof), "".into());
        assert_eq!(describe(&eof), "cut off");
        assert_eq!(
            describe(&E::BadSignature(*b"PK\x03\x04\0\0")),
            "not a 7z archive"
        );

        let os = io::Error::from_raw_os_error(2);
        let text = os.to_string();
        assert_eq!(describe(&E::Io(os, "".into())), text);
    }

    /// sevenz-rust2 finds the header of an archive with a blank start header
    /// by searching the end of the file, where a block's data can pass for
    /// one, so where the header lies is unknown.
    #[test]
    fn a_blank_start_header_is_refused() {
        let dir = std::env::temp_dir().join(format!("hatchzip-blank-7z-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blank.7z");
        let mut bytes = b"7z\xBC\xAF\x27\x1C\x00\x04".to_vec();
        bytes.resize(64, 0);
        fs::write(&path, &bytes).unwrap();
        let storage = Storage::open(&path, false).unwrap();
        let err = header_starts(&mut storage.reader(None)).unwrap_err();
        assert!(err.to_string().contains("start header"), "{err:#}");
        drop(storage);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 7-Zip's archive of nothing holds nothing; the same bytes with a
    /// start header that fails its CRC, or that points at a header, are
    /// not taken for one.
    #[test]
    fn only_a_whole_start_header_pointing_nowhere_holds_nothing() {
        let dir = std::env::temp_dir().join(format!("hatchzip-empty-7z-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut empty = b"7z\xBC\xAF\x27\x1C\x00\x04\x8D\x9B\xD5\x0F".to_vec();
        empty.resize(32, 0);
        let mut bad_crc = empty.clone();
        bad_crc[8] ^= 1;
        let mut pointing = empty.clone();
        pointing[20] = 1;
        let crc = crc32fast::hash(&pointing[12..]).to_le_bytes();
        pointing[8..12].copy_from_slice(&crc);
        for (name, bytes, want) in [
            ("empty", &empty, true),
            ("bad-crc", &bad_crc, false),
            ("pointing", &pointing, false),
            ("short", &empty[..31].to_vec(), false),
        ] {
            let path = dir.join(format!("{name}.7z"));
            fs::write(&path, bytes).unwrap();
            let storage = Storage::open(&path, false).unwrap();
            assert_eq!(holds_nothing(&mut storage.reader(None)), want, "{name}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A BCJ2 block whose CALL unpack size is inflated to the full block size
    /// (passing sevenz-rust2's per-coder `<= block output` check while MAIN
    /// remains mapped) is rejected by `bcj2_stream` and falls back to
    /// whole-block decoding instead of splitting the block.
    #[test]
    fn a_bcj2_block_with_mismatched_call_size_falls_back_to_whole_block() {
        let bytes = fixture("bcj2-resets");
        let orig = Archive::read(&mut io::Cursor::new(bytes), &Password::empty()).unwrap();
        let before = bcj2_stream(&orig, 0).unwrap();
        let block_size = orig.blocks[0].get_unpack_size();
        let call_coder = orig.blocks[0]
            .coders
            .iter()
            .enumerate()
            .find(|&(i, c)| {
                c.encoder_method_id() == sevenz_rust2::EncoderMethod::ID_LZMA
                    && orig.blocks[0].get_unpack_size_at_index(i) == before.layout.call.unpack
            })
            .map(|(i, _)| i)
            .expect("CALL coder");

        // Decode the fixture's LZMA-encoded header so we can rewrite CALL's
        // unpack size to `block_size` while keeping MAIN and its packed data intact.
        let header_at = SIGNATURE_HEADER_SIZE as usize
            + u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
        let mut cur = io::Cursor::new(&bytes[header_at..]);
        let mut tag = [0u8; 2];
        cur.read_exact(&mut tag).unwrap();
        assert_eq!(tag, [ENCODED_HEADER, PACK_INFO]);
        let pack_pos = number(&mut cur).unwrap();
        assert_eq!(number(&mut cur).unwrap(), 1);
        let mut id = [0u8];
        cur.read_exact(&mut id).unwrap();
        assert_eq!(id[0], 0x09);
        let pack_len = number(&mut cur).unwrap();
        let enc = &bytes[header_at..];
        let lzma_at = enc
            .windows(4)
            .position(|w| w == [0x03, 0x01, 0x01, 0x05])
            .unwrap();
        let props = &enc[lzma_at + 4..lzma_at + 9];
        assert_eq!(enc[lzma_at + 9], 0x0C);
        let unpack_len = number(&mut io::Cursor::new(&enc[lzma_at + 10..])).unwrap();
        let packed_at = (SIGNATURE_HEADER_SIZE + pack_pos) as usize;
        let mut header = Vec::new();
        lzma_rust2::LzmaReader::new_with_props(
            &bytes[packed_at..packed_at + pack_len as usize],
            unpack_len,
            props[0],
            u32::from_le_bytes(props[1..5].try_into().unwrap()),
            None,
        )
        .unwrap()
        .read_to_end(&mut header)
        .unwrap();

        // Locate kCodersUnpackSize (0x0C) whose 4 numbers match the block's
        // coder unpack sizes, then replace CALL's size with `block_size`.
        let want: Vec<u64> = (0..4)
            .map(|i| orig.blocks[0].get_unpack_size_at_index(i))
            .collect();
        let span = (0..header.len())
            .find_map(|pos| {
                if header[pos] != 0x0C {
                    return None;
                }
                let mut r = io::Cursor::new(&header[pos + 1..]);
                let mut ranges = Vec::with_capacity(4);
                for &expected in &want {
                    let start = pos + 1 + r.position() as usize;
                    if number(&mut r).ok()? != expected {
                        return None;
                    }
                    ranges.push(start..pos + 1 + r.position() as usize);
                }
                Some(ranges[call_coder].clone())
            })
            .expect("kCodersUnpackSize");
        let mut encoded = [0xFFu8; 9];
        encoded[1..9].copy_from_slice(&block_size.to_le_bytes());
        header.splice(span, encoded);

        let mut bad = bytes[..packed_at].to_vec();
        bad.extend_from_slice(&header);
        bad[12..20].copy_from_slice(&pack_pos.to_le_bytes());
        bad[20..28].copy_from_slice(&(header.len() as u64).to_le_bytes());
        bad[28..32].copy_from_slice(&crc32fast::hash(&header).to_le_bytes());
        let start_crc = crc32fast::hash(&bad[12..32]).to_le_bytes();
        bad[8..12].copy_from_slice(&start_crc);

        let parsed = Archive::read(&mut io::Cursor::new(&bad), &Password::empty()).unwrap();
        assert_eq!(
            parsed.blocks[0].get_unpack_size_at_index(call_coder),
            block_size
        );
        assert_eq!(bcj2_stream(&parsed, 0).unwrap_err(), Unmapped::Invalid);

        // Before the corruption, the block maps and splits; after, it falls
        // back to whole-block decoding (`solid_unit` is `None`).
        let (_d1, _s1, good_open) = opened(bytes);
        let mut good_unit = good_open.units.iter().find(|u| u.key == 0).unwrap().clone();
        good_unit.items[0].size = crate::engine::stream_threshold();
        assert!(good_open.format.solid_unit(&good_unit).is_some());

        let (_d2, _s2, bad_open) = opened(&bad);
        let mut bad_unit = bad_open.units.iter().find(|u| u.key == 0).unwrap().clone();
        bad_unit.items[0].size = crate::engine::stream_threshold();
        assert!(bad_open.format.solid_unit(&bad_unit).is_none());
        let restarts = bad_open
            .format
            .restarts(&bad_unit, &mut lzma2::Budget::default())
            .unwrap();
        assert_eq!(restarts.restarts, Restarts::Unmapped(Unmapped::Invalid));
    }
}
