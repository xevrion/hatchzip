//! RAR archives: one `.rar` file or a volume set (`name.part1.rar`,
//! `name.part2.rar`, ... or `name.rar`, `name.r00`, ...).
//!
//! A RAR archive that is not solid stores its files one after another, each
//! header followed by the file's data, much like tar. So every file is a
//! unit: the headers of every volume are read here, files are extracted from
//! the last one first, and after each batch the archive is truncated to the
//! header of the lowest file in it. A volume is deleted once every file that
//! starts in it or reaches into it is out. A file split over several volumes
//! belongs to the volume it starts in, so its later pieces only go once all
//! of it is committed. What is left is always a prefix of the set whose
//! headers are untouched, which UnRAR still reads.
//!
//! Decoding is UnRAR's, through its C interface. UnRAR finds a file only by
//! reading every header before it, so a batch is decoded on one thread,
//! lowest file first, by one archive handle that walks forward. A helper
//! thread turns UnRAR's data callback into the reader the engine's sinks
//! take. A stored file that lies whole in one volume is plain bytes at a
//! known offset, so the engine can stream it and free its space as it goes,
//! as it does for tar.
//!
//! A solid archive compresses every file against the ones before it and
//! decodes only front to back. It is one unit. A RAR 5 one that does not fit
//! next to its archive is extracted as a stream, from the front, and freed
//! behind the decoder, whose state the patched UnRAR saves between two files
//! (see `solid` and `snapshot`). What that cannot do is extracted only while
//! the archive is kept.
//!
//! An archive made with "Encrypt file names" (`rar -hp`) encrypts its
//! headers too. They are decrypted here with the password (see `crypt`), so
//! the same parser reads them, and every offset is the real one on disk:
//! a file starts at the IV or salt in front of its header, which is where a
//! truncation cuts.

mod crypt;
#[cfg(rar_snapshot)]
pub(super) mod snapshot;
// Without the patched UnRAR only its refusals are used.
#[cfg_attr(not(rar_snapshot), allow(dead_code))]
mod solid;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsString, c_int, c_uint};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use unrar_ng_sys as native;

use super::accounted::Accounted;
use super::bound_volume::VolumeBinding;
use super::storage::{Part, Reader, Storage, volume_path};
use super::{
    Codec, Damaged, Format, Item, Kind, MissingVolume, Opened, PasswordCheck, PasswordNeeded,
    Proof, Sink, SolidStream, Stream, Unit, UnitDamaged, Worker, WrongChecksum, WrongPassword,
    is_symlink_mode, safe_path,
};
use crate::journal::Resume;
use crate::{engine, platform};

pub use super::RAR as NAME;

const SIG5: &[u8] = b"Rar!\x1A\x07\x01\x00";
const SIG4: &[u8] = b"Rar!\x1A\x07\x00";

/// RAR 5 headers are at most 2 MiB by the format's own limit.
const MAX_HEADER: u64 = 2 << 20;

/// UnRAR refuses a larger dictionary unless asked, and decoding with one
/// takes that much memory. RAR 7 can write up to 64 GB.
const MAX_DICT: u64 = 4 << 30;

/// The service headers that hold nothing `cleanup` compares: the archive
/// comment, the quick open copy of the headers, recovery data, permissions
/// and Unix owners. NTFS streams (`STM`) are data no file holds.
const SERVICES: [&str; 5] = ["CMT", "QO", "RR", "ACL", "UOW"];

/// UnRAR keeps a password to this many characters, terminator included.
const MAX_PASSWORD: usize = 128;

/// Room for the longest name UnRAR reads (`MAXPATHSIZE`).
const NAME_ROOM: usize = 0x10000;

/// Something this build can't extract, as opposed to damage. Refused before
/// anything is touched, like damage, but reported as what it is.
#[derive(Debug)]
struct Unsupported(String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

fn unsupported(why: impl Into<String>) -> anyhow::Error {
    Unsupported(why.into()).into()
}

/// A volume's bytes end before what its headers say is there: a header
/// that runs past the end of the file, data longer than what is left, or
/// no end of archive header after the last one. Only raised where the end
/// is the file's own, not where a resumed run cut it.
#[derive(Debug)]
struct Cut(&'static str);

impl std::fmt::Display for Cut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Cut {}

fn cut(why: &'static str) -> anyhow::Error {
    Cut(why).into()
}

/// The volume at this position does not belong with the ones before it:
/// another set's volume under this set's name. Its message says how.
#[derive(Debug)]
struct Mismatch(usize, String);

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Mismatch {}

fn mismatch(v: usize, why: String) -> anyhow::Error {
    Mismatch(v, why).into()
}

/// The RAR 5 password check value of an encrypted file: 64 bits derived from
/// the password with PBKDF2, so a wrong password is caught without decoding.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Check {
    /// Log2 of the PBKDF2 iteration count.
    count: u8,
    salt: [u8; 16],
    value: [u8; 8],
}

impl Check {
    /// What UnRAR's `CryptData::SetKey50` derives: PBKDF2-HMAC-SHA256 run 32
    /// iterations past the key, folded into 8 bytes.
    fn matches(&self, password: &str) -> bool {
        let mut derived = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(
            rar_password(password).as_bytes(),
            &self.salt,
            (1u32 << self.count) + 32,
            &mut derived,
        );
        let mut folded = [0u8; 8];
        for (i, b) in derived.iter().enumerate() {
            folded[i % 8] ^= b;
        }
        folded == self.value
    }
}

/// The password as UnRAR uses it: cut to `MAX_PASSWORD - 1` wide characters,
/// which are UTF-16 units on Windows and code points elsewhere.
fn rar_password(password: &str) -> String {
    let mut wide = wide(password);
    wide.truncate(MAX_PASSWORD - 1);
    wide_to_string(&wide)
}

/// What the headers of one file say, in one volume. A file that spans
/// volumes has one of these in each.
#[derive(PartialEq)]
struct Header {
    volume: usize,
    /// Where the header begins in the joined archive.
    start: u64,
    /// Where the data in this volume begins, and how long it is.
    data: u64,
    packed: u64,
    name: String,
    rar5: bool,
    dir: bool,
    size: u64,
    before: bool,
    after: bool,
    encrypted: bool,
    check: Option<Check>,
    link: bool,
    /// A RAR 5 redirection record: its type and the name it redirects to,
    /// as stored.
    redirect: Option<(u64, Vec<u8>)>,
    solid: bool,
    stored: bool,
    crc: Option<u32>,
    dict: u64,
    /// A compression version UnRAR knows.
    known: bool,
    /// Compressed with RAR 7's algorithm, whose decoder is not saved.
    rar7: bool,
    /// A RAR 5 header's BLAKE2sp hash of its data, which stands in for the
    /// CRC-32.
    blake2: bool,
    mode: Option<u32>,
    mtime: Option<SystemTime>,
    /// The header's bytes after its size, decrypted. What UnRAR reads of it
    /// that the fields above leave out, such as a RAR 5 file's IV, its
    /// encryption flags and a hash record, is in here, so two headers that
    /// are equal say the same to UnRAR.
    raw: Vec<u8>,
}

#[derive(Default)]
struct Parsed {
    headers: Vec<Header>,
    /// Every other header, where it begins in the joined archive and its
    /// bytes as read and checked: the main and end headers, which carry the
    /// volume flags, service headers and, in RAR 4, its `0x7A` and `0x7B`
    /// blocks. UnRAR reads them on the way to a file's pieces.
    others: Vec<(u64, Vec<u8>)>,
    /// Where every header read lies in the joined archive as it is stored,
    /// encrypted or not, by its volume.
    places: Vec<(usize, Range<u64>)>,
    /// How far each volume's first headers reach in it, up to the end of its
    /// main header, by its number.
    heads: HashMap<usize, u64>,
    /// What lies before this place is freed: see [`solid::Start`].
    start: Option<solid::Start>,
    /// Where everything known lies, in the joined archive: the signatures,
    /// the headers, the files' data and the services in [`SERVICES`].
    spans: Vec<Range<u64>>,
    /// Some volume says the archive is solid.
    solid: bool,
    /// The last volume read says more volumes follow.
    more: bool,
    /// Some volume is RAR 4, whose encrypted files have no check value.
    rar4: bool,
    /// Whether the first volume's headers are encrypted. UnRAR refuses a
    /// set whose volumes differ, and so does HatchZip.
    encrypted_headers: Option<bool>,
    /// The password is known to be right: it matched the check value of
    /// the archive encryption header, or a header decrypted with it passed
    /// its checksum. Until then, a header that fails is a wrong password;
    /// from then on, it is damage.
    proven: bool,
    /// Header keys derived so far, by salt (and iteration count). The
    /// derivation is slow on purpose, and the volumes of a set, or every
    /// header of a RAR 4 archive, name the same salt.
    keys5: HashMap<([u8; 16], u8), [u8; 32]>,
    keys4: Keys4,
}

/// RAR 4 header keys and IVs, by salt.
type Keys4 = HashMap<[u8; 8], ([u8; 16], [u8; 16])>;

impl Parsed {
    fn agree(&mut self, v: usize, encrypted: bool) -> Result<()> {
        match self.encrypted_headers {
            None => self.encrypted_headers = Some(encrypted),
            Some(first) if first != encrypted => {
                return Err(mismatch(
                    v,
                    format!(
                        "volume {} {} encrypted file names, and the first volume {}",
                        v.saturating_add(1),
                        if encrypted { "has" } else { "does not have" },
                        if first { "does" } else { "does not" }
                    ),
                ));
            }
            Some(_) => {}
        }
        Ok(())
    }
}

/// One file, joined from its pieces in every volume it spans.
struct File {
    /// The volumes it starts and ends in.
    first: usize,
    last: usize,
    /// Its first header, in the joined archive.
    start: u64,
    /// Where its data lies in each volume, in order.
    pieces: Vec<(u64, u64)>,
    name: String,
    rar5: bool,
    dir: bool,
    size: u64,
    encrypted: bool,
    check: Option<Check>,
    link: bool,
    redirect: Option<(u64, Vec<u8>)>,
    solid: bool,
    stored: bool,
    crc: Option<u32>,
    /// Every one of its headers records a CRC-32, which UnRAR checks.
    crc_each: bool,
    /// Every one of them records a CRC-32 or a BLAKE2sp hash.
    summed: bool,
    dict: u64,
    known: bool,
    rar7: bool,
    mode: Option<u32>,
    mtime: Option<SystemTime>,
}

impl File {
    /// The name as it is extracted. RAR 5 separates folders with `/` only,
    /// so a `\` is part of a name, which Windows can't hold; WinRAR writes
    /// it as `_` there, and so does HatchZip everywhere, so the output is
    /// the same on every system. RAR 4 names use `\`.
    fn path_name(&self) -> String {
        clean_name(&self.name, self.rar5)
    }

    fn reference(&self) -> Option<(u64, &[u8])> {
        match &self.redirect {
            Some((kind @ (4 | 5), name))
                if !self.dir && matches!(self.pieces.as_slice(), [(_, 0)]) =>
            {
                Some((*kind, name))
            }
            _ => None,
        }
    }

    fn item(&self) -> Result<Item> {
        let path = safe_path(&self.path_name()).ok_or_else(|| {
            anyhow!(
                "'{}' would be written outside the destination folder; extraction refused",
                crate::one_line(&self.name)
            )
        })?;
        let (kind, size) = match self.symlink() {
            _ if self.dir => (Kind::Dir, 0),
            Some(Symlink::Named(target)) => (Kind::Symlink, target.len() as u64),
            Some(Symlink::InData) => (Kind::Symlink, self.size),
            None => (Kind::File, self.size),
        };
        Ok(Item {
            path,
            size,
            kind,
            mode: self.mode,
            mtime: self.mtime,
        })
    }

    /// The symbolic link this file is, if it is one HatchZip makes. The
    /// engine gets it as tar's links, the target as the item's data, and
    /// makes it at the end under the same rules. A RAR 5 link names its
    /// target in its redirection record: type 1 is a Unix link, type 2 a
    /// Windows one, whose `\` becomes `/` as UnRAR turns it on Unix
    /// (`ExtractUnixLink50`). A RAR 4 link is a Unix file whose mode says
    /// so, and its data, stored as it is, is the target
    /// (`ExtractUnixLink30`).
    ///
    /// Not hard links, file copies or junctions (types 4, 5 and 3), not a
    /// Windows link to an absolute path (`\??\` in front, `/??/` since
    /// RAR 5.1), which UnRAR 7 makes on Unix without that marker, as a
    /// path relative to the link, and not an encrypted RAR 4 link or one
    /// split across volumes: those are refused when the archive is opened.
    fn symlink(&self) -> Option<Symlink> {
        if !self.link || self.dir {
            return None;
        }
        if self.rar5 {
            let (kind @ (1 | 2), name) = self.redirect.as_ref()? else {
                return None;
            };
            if *kind == 2 && (name.starts_with(b"\\??\\") || name.starts_with(b"/??/")) {
                return None;
            }
            let target: Vec<u8> = if *kind == 2 {
                name.iter()
                    .map(|&b| if b == b'\\' { b'/' } else { b })
                    .collect()
            } else {
                name.clone()
            };
            return (!target.is_empty()).then_some(Symlink::Named(target));
        }
        let whole = matches!(self.pieces.as_slice(), [(_, packed)] if *packed == self.size);
        (!self.encrypted && whole && self.size > 0 && self.size <= MAX_LINK && self.crc.is_some())
            .then_some(Symlink::InData)
    }

    /// The redirection type UnRAR reports for this file, which
    /// [`check_with_unrar`] compares.
    fn redirect_type(&self) -> c_uint {
        match (&self.redirect, self.symlink()) {
            (Some((kind, _)), _) => c_uint::try_from(*kind).unwrap_or(c_uint::MAX),
            (None, Some(_)) => 1,
            (None, None) => 0,
        }
    }

    /// Whether UnRAR's name for this file extracts to the same place.
    fn same_name(&self, unrar: &str) -> bool {
        // UnRAR reports names with the separator of the system it runs on,
        // `\` on Windows; the headers always use `/` in RAR 5.
        let unrar = unrar.replace(std::path::MAIN_SEPARATOR, "/");
        let ours = safe_path(&self.path_name());
        ours.is_some() && ours == safe_path(&clean_name(&unrar, self.rar5))
    }

    /// Whether UnRAR's header for this file, the first piece of it, agrees
    /// with HatchZip's on what extraction relies on besides the name: how
    /// big its data is in the archive and once decoded, its checksum, and
    /// whether it is a folder, encrypted or solid.
    fn same_header(&self, h: &native::HeaderDataEx) -> bool {
        let wide = |low: c_uint, high: c_uint| u64::from(low) | u64::from(high) << 32;
        let (flags, hash_type, crc) = (h.flags, h.hash_type, h.file_crc);
        let is = |flag: c_uint| flags & flag != 0;
        let sizes = self.dir
            || (wide(h.unp_size, h.unp_size_high) == self.size
                && Some(wide(h.pack_size, h.pack_size_high)) == self.pieces.first().map(|p| p.1));
        // UnRAR's CRC field shares its room with BLAKE2 hashes.
        let crc = hash_type != native::RAR_HASH_CRC32 || self.crc.is_none_or(|c| c == crc);
        is(native::RHDF_DIRECTORY) == self.dir
            && is(native::RHDF_ENCRYPTED) == self.encrypted
            && is(native::RHDF_SOLID) == self.solid
            && sizes
            && crc
    }
}

#[derive(Debug, PartialEq)]
enum Symlink {
    /// RAR 5: the target, from the header.
    Named(Vec<u8>),
    /// RAR 4: the target is the file's data.
    InData,
}

/// The most data a RAR 4 link may have: UnRAR makes no link of one with
/// more (`MAXPATHSIZE` in `ExtractUnixLink30`), and HatchZip refuses it.
const MAX_LINK: u64 = 0x10000;

impl File {
    /// Whether UnRAR reads the same link as HatchZip: the same redirection
    /// type and, in RAR 5, the same name. UnRAR writes its separator for
    /// `/` on Windows, so both are compared with `/`.
    fn same_redirect(&self, s: &Session) -> bool {
        if s.header.redir_type != self.redirect_type() {
            return false;
        }
        let Some((_, ours)) = &self.redirect else {
            return true;
        };
        let theirs = wide_to_string(&s.redir);
        let ours = String::from_utf8_lossy(ours);
        let slashes = |t: &str| t.replace(['\\', std::path::MAIN_SEPARATOR], "/");
        // UnRAR cuts a name longer than its buffer.
        ours.len() < NAME_ROOM / 2 && slashes(&theirs) == slashes(&ours)
    }
}

fn clean_name(name: &str, rar5: bool) -> String {
    if rar5 {
        name.replace('\\', "_")
    } else {
        name.to_string()
    }
}

struct Rar {
    storage: Arc<Storage>,
    password: Option<String>,
    volumes: Option<Arc<SelectedVolumes>>,
    files: Arc<Vec<File>>,
    solid: bool,
    /// A solid archive that can be freed as it is extracted, or why it
    /// can't be extracted in place.
    stream: Option<solid::Solid>,
    refusal: Option<String>,
    rar4: bool,
    /// Every file header as the archive was opened and checked, compared
    /// with what the volumes hold before a failure is taken for damage.
    headers: Vec<Header>,
    /// Every other header as the archive was opened ([`Parsed::others`]),
    /// compared the same way.
    others: Vec<(u64, Vec<u8>)>,
    /// See [`Parsed::spans`].
    spans: Vec<Range<u64>>,
    /// Which file each volume's name named when the archive was opened:
    /// see [`VolumeId`].
    ids: Vec<Option<VolumeId>>,
}

/// How a volume is known again during a run. Where the file system keeps
/// a file's number, by the number and its volume. Elsewhere (FAT, exFAT,
/// network shares, FUSE, unknown file systems), a number can change between
/// opens, so the volume is recognized by its first bytes and fingerprints,
/// as a selected volume is ([`VolumeBinding`]).
#[derive(Clone)]
enum VolumeId {
    Number { file: u64, volume: u64 },
    Content(Arc<VolumeBinding>),
}

/// Which file is at `path` now, by file ID and volume. Size and times are
/// left out: the run itself shortens a volume.
fn file_at(path: &Path) -> Option<(u64, u64)> {
    platform::path_identity(path)
        .ok()
        .map(|i| (i.file, i.volume))
}

/// Which file volume `v` is now: the one its name names, or for an archive
/// handed over open, the one its descriptor holds, which no name can change.
fn volume_at(storage: &Storage, v: usize) -> Option<(u64, u64)> {
    match storage.held_volume(v) {
        Some(file) => file
            .and_then(|f| platform::file_identity(&f))
            .ok()
            .map(|i| (i.file, i.volume)),
        None => storage.parts().get(v).and_then(|p| file_at(&p.path)),
    }
}

/// Which file volume `v` is, by a number where the file system keeps them
/// and by its content where it does not.
fn volume_id(storage: &Storage, v: usize) -> Option<VolumeId> {
    let keeps = storage.keeps_file_numbers().ok().flatten() == Some(true);
    if keeps {
        let (file, volume) = volume_at(storage, v)?;
        return Some(VolumeId::Number { file, volume });
    }
    let file = match storage.held_volume(v) {
        Some(file) => file.ok()?,
        None if storage.is_held() => return None,
        None if v == 0 => storage.first_file().ok()?,
        None => std::fs::File::open(&storage.parts().get(v)?.path).ok()?,
    };
    Some(VolumeId::Content(Arc::new(
        VolumeBinding::capture(&file).ok()?,
    )))
}

/// Whether volume `v` still holds what `id` recorded: the same number and
/// volume where those are kept, or content that matches the recorded start
/// where file numbers can change.
fn volume_matches(storage: &Storage, v: usize, id: &VolumeId) -> bool {
    match id {
        VolumeId::Number { file, volume } => volume_at(storage, v) == Some((*file, *volume)),
        VolumeId::Content(binding) => {
            let file = match storage.held_volume(v) {
                Some(file) => file.ok(),
                None if storage.is_held() => None,
                None => storage
                    .parts()
                    .get(v)
                    .and_then(|p| std::fs::File::open(&p.path).ok()),
            };
            file.is_some_and(|file| binding.matches(&file, u64::MAX).unwrap_or(false))
        }
    }
}

/// [`volume_id`] for every volume of the set, refused if the first volume's
/// name no longer leads to the file the run holds open. Followed through a
/// link, which a command that only reads the archive may be given. An
/// archive handed over open is read by UnRAR through its descriptors, so
/// its names lead nowhere and are not asked.
fn volume_ids(storage: &Storage) -> Result<Vec<Option<VolumeId>>> {
    let parts = storage.parts();
    let ids: Vec<_> = (0..parts.len()).map(|v| volume_id(storage, v)).collect();
    if storage.is_held() {
        return Ok(ids);
    }
    // A system that can't say which file a handle is says nothing here.
    let named = std::fs::File::open(&parts[0].path);
    match ids.first() {
        Some(Some(VolumeId::Content(binding))) => {
            if !named.is_ok_and(|f| binding.matches(&f, u64::MAX).unwrap_or(false)) {
                bail!(replaced(storage.primary()));
            }
        }
        _ => {
            if let Ok(held) = storage.first_identity() {
                let named = named.and_then(|f| platform::file_identity(&f));
                if !named.is_ok_and(|n| (n.file, n.volume) == (held.file, held.volume)) {
                    bail!(replaced(storage.primary()));
                }
            }
        }
    }
    Ok(ids)
}

/// Whether every volume still has the identity recorded before the set was
/// read.
fn volumes_same(storage: &Storage, ids: &[Option<VolumeId>]) -> bool {
    ids.len() == storage.parts().len()
        && ids
            .iter()
            .enumerate()
            .all(|(v, id)| id.as_ref().is_none_or(|id| volume_matches(storage, v, id)))
}

fn replaced(path: &Path) -> String {
    format!(
        "a volume of {} was replaced while it was being read. Nothing was modified. Run the \
         command again once no other program changes the volumes",
        path.display()
    )
}

/// Lets the test suite replace a volume after the set's headers were
/// parsed and before UnRAR checks it, with a copy that holds the same
/// bytes: `HATCHZIP_RAR_SWAP=<volume file name>`. Only in a debug build,
/// never in an extraction that keeps the archive, and only to a volume in
/// the system's temporary folder, as [`flip_after_open`].
fn swap_after_parse(storage: &Storage) {
    if !cfg!(debug_assertions) || storage.protected() {
        return;
    }
    let Some(name) = std::env::var_os("HATCHZIP_RAR_SWAP") else {
        return;
    };
    let Some(part) = storage
        .parts()
        .iter()
        .find(|p| p.path.file_name() == Some(&name))
    else {
        return;
    };
    let temp = std::env::temp_dir().canonicalize();
    let at_path = part.path.canonicalize();
    if !matches!((&temp, &at_path), (Ok(t), Ok(p)) if p.starts_with(t)) {
        return;
    }
    let mut copy = part.path.clone().into_os_string();
    copy.push(".swap");
    let copy = PathBuf::from(copy);
    let _ = std::fs::copy(&part.path, &copy).and_then(|_| std::fs::rename(&copy, &part.path));
}

/// `point` is where a run stopped inside a unit. In a solid set everything
/// before it is gone, so nothing there is read. One inside a big stored file
/// is the engine's, which reads that file itself: its headers are all there.
pub fn open(
    storage: &Arc<Storage>,
    resuming: bool,
    password: Option<&str>,
    point: Option<&Resume>,
) -> Result<Opened> {
    let point = point.filter(|p| p.stream.is_some());
    let start = point
        .map(|p| solid::Start::of(p, storage.parts()))
        .transpose()?;
    let end = storage
        .current_len_from(start.as_ref().map_or(0, |s| s.volume))
        .context("reading the volumes")?;
    let volumes: Vec<_> = storage
        .parts()
        .iter()
        .take_while(|p| p.start < end)
        .collect();
    if volumes.is_empty() {
        if resuming {
            // Nothing of the set is left, so every file is out and only the
            // cleanup is left to do.
            return Ok(Opened {
                name: NAME,
                format: Box::new(Rar {
                    storage: storage.clone(),
                    password: password.map(str::to_string),
                    volumes: None,
                    files: Arc::default(),
                    solid: false,
                    stream: None,
                    refusal: None,
                    rar4: false,
                    headers: Vec::new(),
                    others: Vec::new(),
                    spans: Vec::new(),
                    ids: Vec::new(),
                }),
                units: Vec::new(),
                tail_start: end,
            });
        }
        bail!("{} is empty", storage.primary().display());
    }

    // Which file each name names, before anything of the set is read, so a
    // volume replaced while it is read is not taken for the one that was.
    let ids = volume_ids(storage)?;
    let mut reader = storage.reader(None);
    let mut parsed = Parsed {
        start: start.clone(),
        ..Parsed::default()
    };
    for (v, part) in volumes.iter().enumerate() {
        // Every file that starts in a volume before the point is out, so
        // nothing in it is needed, and nothing it holds now is trusted.
        if start.as_ref().is_some_and(|s| v < s.volume) {
            parsed.more = true;
            continue;
        }
        // Volumes of an older, longer set with the same name can follow the
        // last one. They are not part of this set, and extracting it would
        // delete them.
        if v > 0 && !parsed.more {
            bail!(
                "{} follows the last volume of the set, so it belongs to another one. Move it \
                 out of the folder and try again",
                part.path.display()
            );
        }
        let live = (end - part.start).min(part.len);
        if let Err(e) = parse_volume(&mut reader, v, part, live, password, &mut parsed) {
            // Front ends ask for a password on these, so they stay as they are.
            if e.is::<PasswordNeeded>() || e.is::<WrongPassword>() {
                return Err(e);
            }
            if e.is::<Cut>() {
                return Err(Damaged(anyhow!(cut_short(&part.path, resuming))).into());
            }
            if let Some(m) = e.downcast_ref::<Mismatch>() {
                let path = &volumes[m.0].path;
                return Err(Damaged(anyhow!(another_set(path, m, resuming))).into());
            }
            let e = if e.is::<Unsupported>() {
                e
            } else {
                anyhow::Error::new(Damaged(e))
            };
            return Err(e.context(format!("reading {}", part.path.display())));
        }
    }
    if parsed.more && !resuming {
        if let Some(expected) = volume_path(storage.primary(), volumes.len()) {
            let mut missing = MissingVolume::new(expected);
            missing.goes_on = storage.is_held() && storage.parts().len() == 1;
            return Err(missing.into());
        }
        bail!(
            "{} is not the whole set: the last volume found says more follow. Put every volume \
             in one folder",
            volumes.last().expect("checked above").path.display()
        );
    }

    let files = files(&parsed.headers, resuming).map_err(|e| {
        let e = match e.downcast_ref::<Mismatch>() {
            Some(m) => anyhow!(another_set(&volumes[m.0].path, m, resuming)),
            None => e,
        };
        anyhow::Error::new(Damaged(e))
    })?;
    refuse_unsupported(&files, resuming)?;
    refuse_bad_links(storage, &files)?;
    let solid = parsed.solid || files.iter().any(|f| f.solid);
    if start.is_some() && !solid {
        bail!(
            "the journal of {} says it is a solid RAR, which it is not. The archive will not be \
             modified",
            storage.primary().display()
        );
    }

    let mixed_names = !storage.is_held()
        && storage.parts().iter().enumerate().skip(1).any(|(i, p)| {
            super::storage::spelling_volume_path(storage.primary(), i).as_ref() != Some(&p.path)
        });
    let selected = (storage.selected_volumes() || mixed_names)
        .then(|| SelectedVolumes::new(storage.parts()))
        .transpose()?
        .map(Arc::new);
    swap_after_parse(storage);
    check_with_unrar(storage, &files, password, selected.as_ref(), start.as_ref())?;
    // UnRAR opened the volumes by their names; they must still name the
    // files whose headers were parsed.
    if !volumes_same(storage, &ids) {
        bail!(replaced(storage.primary()));
    }

    let mut units = Vec::with_capacity(files.len());
    if solid {
        // Decoded front to back as one stream; see `solid`.
        if let Some(first) = files.first() {
            units.push(Unit {
                // A resumed run goes on with the unit it began.
                start: start.as_ref().map_or(first.start, |s| s.unit),
                key: 0,
                items: files.iter().map(File::item).collect::<Result<_>>()?,
                encrypted: files.iter().any(|f| f.encrypted),
            });
        }
    } else {
        for (i, f) in files.iter().enumerate() {
            units.push(Unit {
                start: f.start,
                key: i,
                items: vec![f.item()?],
                encrypted: f.encrypted,
            });
        }
    }

    // A reverse extraction can always recheck an uncommitted reference:
    // its target is earlier, so the target header is still there on resume.
    if files.iter().any(|f| f.reference().is_some()) {
        let mut earlier = std::collections::HashMap::new();
        for (f, item) in files
            .iter()
            .zip(units.iter_mut().flat_map(|u| &mut u.items))
        {
            if let Some((kind, raw)) = f.reference() {
                let name =
                    std::str::from_utf8(raw).context("invalid UTF-8 in a RAR file reference")?;
                let target = safe_path(&clean_name(name, true))
                    .filter(|_| !name.starts_with(['/', '\\']))
                    .ok_or_else(|| {
                        anyhow!(
                            "'{}' refers outside the destination folder",
                            crate::one_line(&f.name)
                        )
                    })?;
                let &(size, mode) = earlier.get(&target).ok_or_else(|| anyhow!(
                    "'{}' refers to '{}', which is not an earlier regular file in this RAR archive",
                    crate::one_line(&f.name), crate::one_line(&target)
                ))?;
                // Even a hard link may need to be copied on this drive.
                if platform::mode_hides(mode) {
                    bail!(
                        "'{}' needs owner read permission to make links or copies. The archive was not modified",
                        crate::one_line(&target)
                    );
                }
                item.size = size;
                item.kind = if kind == 4 {
                    Kind::HardLink(target)
                } else {
                    Kind::FileCopy(target)
                };
            } else if item.kind == Kind::File {
                earlier.insert(item.path.clone(), (item.size, item.mode));
            }
        }
    }
    let files = Arc::new(files);
    let (stream, refusal) = match units.first().filter(|_| solid) {
        None => (None, None),
        Some(unit) => match solid::open(
            storage,
            &files,
            unit,
            &parsed,
            &ids,
            password,
            point,
            selected.clone(),
        )? {
            Ok(stream) => (Some(stream), None),
            Err(why) => (None, Some(why)),
        },
    };

    Ok(Opened {
        name: NAME,
        format: Box::new(Rar {
            storage: storage.clone(),
            password: password.map(str::to_string),
            volumes: selected,
            files,
            solid,
            stream,
            refusal,
            rar4: parsed.rar4,
            headers: parsed.headers,
            others: parsed.others,
            spans: parsed.spans,
            ids,
        }),
        units,
        // There is no central index, and every volume carries its own
        // headers, so nothing needs saving.
        tail_start: end,
    })
}

/// A volume that ends before its headers say it does. Only a fresh run
/// found it before touching anything; a resumed one already cut what it
/// extracted, so it says what lets the run go on instead.
fn cut_short(path: &Path, resuming: bool) -> String {
    let next = match resuming {
        false => "Download it again. Nothing was modified",
        true => "Put a whole copy of it in its place and run the same command again",
    };
    format!(
        "{} is cut short, like a download that stopped early. {next}",
        path.display()
    )
}

/// A volume from another set, found by what its headers say. As with
/// [`cut_short`], only a fresh run can say nothing was modified.
fn another_set(path: &Path, why: &Mismatch, resuming: bool) -> String {
    let next = match resuming {
        false => "put the right volume in its place. Nothing was modified",
        true => "put the right volume in its place and run the same command again",
    };
    format!("{} belongs to another set ({why}); {next}", path.display())
}

/// What this build can't extract, refused before anything is touched. A
/// resumed run already cut what it extracted, so only a fresh one can say
/// the archive was not modified; what is left opens in other tools once
/// `restore` gives it an end.
fn refuse_unsupported(files: &[File], resuming: bool) -> Result<()> {
    let next = |tool: &str| {
        if resuming {
            format!("Run `hatchzip restore` on it, then {tool} can extract what is left")
        } else {
            format!("The archive was not modified; {tool} can extract it")
        }
    };
    if let Some(f) = files
        .iter()
        .find(|f| f.link && f.symlink().is_none() && f.reference().is_none())
    {
        bail!(
            "'{}' is a junction, an unsupported file reference, a Windows link to an absolute \
             path, or an encrypted or split RAR 4 link. RAR archives with those are not \
             supported yet; other symbolic links are. {}",
            f.name,
            next("WinRAR or unrar")
        );
    }
    if let Some(f) = files.iter().find(|f| !f.known) {
        bail!(
            "'{}' is compressed with a RAR version this build of HatchZip cannot decode. {}",
            f.name,
            next("the latest WinRAR or unrar")
        );
    }
    if let Some(f) = files.iter().find(|f| f.dict > MAX_DICT) {
        bail!(
            "'{}' is compressed with a {} GB dictionary, which needs that much memory to extract. \
             HatchZip extracts RAR archives with dictionaries of up to 4 GB. {}",
            f.name,
            f.dict >> 30,
            next("WinRAR 7 or unrar 7, on a computer with that much memory,")
        );
    }
    Ok(())
}

/// A link whose target the engine could not make at the end, refused now,
/// before anything is touched, as tar's are ([`engine::link_target`]): by
/// the end the archive bytes it came from are gone. A RAR 4 target is read
/// from the volume for this. One that fails its CRC-32 is left to the
/// extraction, which reports it as damage, so `--skip-damaged` can go
/// past it.
fn refuse_bad_links(storage: &Storage, files: &[File]) -> Result<()> {
    let mut reader = storage.reader(None);
    for f in files {
        let target = match f.symlink() {
            None => continue,
            Some(Symlink::Named(target)) => target,
            Some(Symlink::InData) => match read_link4(&mut reader, f)? {
                Some(target) => target,
                None => continue,
            },
        };
        engine::link_target(Some(target)).with_context(|| {
            format!(
                "'{}' is a symbolic link that cannot be made, so the archive was not modified",
                f.name
            )
        })?;
    }
    Ok(())
}

/// The target of a RAR 4 link ([`Symlink::InData`]), or `None` if it fails
/// the file's CRC-32.
fn read_link4(reader: &mut Reader, f: &File) -> Result<Option<Vec<u8>>> {
    let (at, len) = f.pieces[0];
    reader.seek(SeekFrom::Start(at))?;
    let mut target = vec![0; len as usize];
    reader
        .read_exact(&mut target)
        .with_context(|| format!("reading the target of '{}'", f.name))?;
    Ok((f.crc == Some(crc32fast::hash(&target))).then_some(target))
}

/// Joins the per-volume headers of files that span volumes into one entry
/// per file, with the volumes it starts and ends in.
fn files(headers: &[Header], resuming: bool) -> Result<Vec<File>> {
    let mut files: Vec<File> = Vec::new();
    let mut open: Option<usize> = None;
    for h in headers {
        if h.before {
            let Some(at) = open.take() else {
                return Err(mismatch(
                    h.volume,
                    format!(
                        "volume {} starts with the rest of '{}', but the volume before it does \
                         not end with its start",
                        h.volume.saturating_add(1),
                        h.name
                    ),
                ));
            };
            let f = &mut files[at];
            if f.name != h.name || f.last + 1 != h.volume {
                return Err(mismatch(
                    h.volume,
                    format!("the volumes do not line up at '{}'", h.name),
                ));
            }
            f.last = h.volume;
            f.pieces.push((h.data, h.packed));
            f.crc_each &= h.crc.is_some();
            f.summed &= h.crc.is_some() || h.blake2;
            if h.after {
                open = Some(at);
            }
            continue;
        }
        if open.is_some() {
            return Err(mismatch(
                h.volume,
                format!("the volumes do not line up before '{}'", h.name),
            ));
        }
        files.push(File {
            first: h.volume,
            last: h.volume,
            start: h.start,
            pieces: vec![(h.data, h.packed)],
            name: h.name.clone(),
            rar5: h.rar5,
            dir: h.dir,
            size: h.size,
            encrypted: h.encrypted,
            check: h.check.clone(),
            link: h.link,
            redirect: h.redirect.clone(),
            solid: h.solid,
            stored: h.stored,
            crc: h.crc,
            crc_each: h.crc.is_some(),
            summed: h.crc.is_some() || h.blake2,
            dict: h.dict,
            known: h.known,
            rar7: h.rar7,
            mode: h.mode,
            mtime: h.mtime,
        });
        if h.after {
            open = Some(files.len() - 1);
        }
    }
    // A resumed run reads only what is left, which ends where the last
    // commit cut it; never inside a file it still has to extract.
    if open.is_some() && !resuming {
        bail!("the last volume ends in the middle of a file; a volume is missing");
    }
    Ok(files)
}

// -- Headers --------------------------------------------------------------

struct Volume<'a> {
    r: &'a mut Reader,
    /// Where the volume begins in the joined archive.
    start: u64,
    /// Its original length, and how much of it is still there.
    len: u64,
    live: u64,
}

impl Volume<'_> {
    fn read(&mut self, at: u64, n: u64) -> Result<Vec<u8>> {
        if at.checked_add(n).is_none_or(|e| e > self.live) {
            return Err(cut("a header runs past the end of the volume"));
        }
        self.r.seek(SeekFrom::Start(self.start + at))?;
        let mut buf = vec![0; n as usize];
        self.r.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Whether `pos` is past what is left. Only a resumed run's last volume
    /// ends early, at a header, where an earlier run cut it.
    fn ended(&self, pos: u64) -> Result<bool> {
        if pos < self.live {
            return Ok(false);
        }
        if self.live < self.len {
            return Ok(true);
        }
        Err(cut("the volume has no end of archive header"))
    }
}

fn parse_volume(
    reader: &mut Reader,
    v: usize,
    part: &Part,
    live: u64,
    password: Option<&str>,
    out: &mut Parsed,
) -> Result<()> {
    let mut vol = Volume {
        r: reader,
        start: part.start,
        len: part.len,
        live,
    };
    let sig = vol.read(0, 8.min(live))?;
    if sig.starts_with(SIG5) {
        out.spans.push(part.start..part.start + 8);
        parse5(&mut vol, v, password, out)
    } else if sig.starts_with(SIG4) {
        out.spans.push(part.start..part.start + 7);
        out.rar4 = true;
        parse4(&mut vol, v, password, out)
    } else {
        bail!("not a RAR volume (no signature at its start)")
    }
}

/// What reading the header at `pos` gave. While the password is not proven,
/// a header that fails to decrypt into a valid one means a wrong password;
/// a read that failed is still an error of its own.
fn decrypted<T>(read: Result<T>, encrypted: bool, out: &mut Parsed) -> Result<T> {
    match read {
        Ok(r) => {
            out.proven |= encrypted;
            Ok(r)
        }
        Err(e) if encrypted && !out.proven && !e.is::<io::Error>() => Err(WrongPassword.into()),
        Err(e) => Err(e),
    }
}

/// The password as RAR 4 derives its keys from it: UnRAR's wide characters,
/// cut to their low 16 bits, little-endian.
// `WCHAR` is `u32` on ARM Android, where the cast is a no-op, and `i32` or
// `u16` elsewhere.
#[allow(clippy::unnecessary_cast)]
fn utf16_raw(password: &str) -> Vec<u8> {
    wide(&rar_password(password))
        .iter()
        .flat_map(|&c| {
            let c = c as u32;
            [c as u8, (c >> 8) as u8]
        })
        .collect()
}

/// Reads a RAR5 variable length integer: seven bits a byte, low first.
fn vint(b: &[u8], at: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *b.get(*at).ok_or_else(|| anyhow!("a header is cut short"))?;
        *at += 1;
        if shift < 64 {
            v |= u64::from(byte & 0x7F) << shift;
        }
        if byte & 0x80 == 0 {
            return Ok(v);
        }
    }
    bail!("a header holds an oversized number")
}

fn u32le(b: &[u8], at: usize) -> Result<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes(s.try_into().expect("four bytes")))
        .ok_or_else(|| anyhow!("a header is cut short"))
}

fn u16le(b: &[u8], at: usize) -> Result<u16> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes(s.try_into().expect("two bytes")))
        .ok_or_else(|| anyhow!("a header is cut short"))
}

fn unknown_encryption() -> anyhow::Error {
    // Also met while `restore` rewrites a header, so it makes no claim about
    // whether the archive was touched.
    unsupported(
        "this RAR archive uses an encryption method this build of HatchZip cannot decode; the \
         latest WinRAR or unrar can extract it",
    )
}

/// One RAR 5 header as stored at `pos`, checked against its checksum: the
/// size field and the header after it, which the checksum covers, where the
/// header proper starts in those bytes, and where its data begins. With
/// `key`, the header is encrypted, behind its IV and padded to whole AES
/// blocks, as UnRAR's `ReadHeader50` reads it.
fn read5(vol: &mut Volume, pos: u64, key: Option<&[u8; 32]>) -> Result<(Vec<u8>, usize, u64)> {
    let size_of = |head: &[u8]| -> Result<(u32, usize, u64)> {
        let crc = u32le(head, 0)?;
        let mut at = 4;
        let size = vint(head, &mut at)?;
        if size == 0 || size > MAX_HEADER {
            bail!("a header has an impossible size");
        }
        Ok((crc, at, size))
    };
    let (crc, block, at, data_at) = match key {
        None => {
            let peek = vol.read(pos, 16.min(vol.live - pos))?;
            // Fewer bytes than a whole size field can take are left: one
            // that does not parse from them is cut off, not damaged.
            let (crc, at, size) = size_of(&peek).map_err(|e| match peek.len() < 16 {
                true => cut("a header runs past the end of the volume"),
                false => e,
            })?;
            let block = vol.read(pos + 4, (at - 4) as u64 + size)?;
            (crc, block, at - 4, pos + at as u64 + size)
        }
        Some(key) => {
            let iv = vol.read(pos, crypt::BLOCK)?;
            let mut first = vol.read(pos + crypt::BLOCK, crypt::BLOCK)?;
            crypt::decrypt5(key, &iv, &mut first);
            let (crc, at, size) = size_of(&first)?;
            let len = at as u64 + size;
            let padded = len.next_multiple_of(crypt::BLOCK);
            let mut plain = vol.read(pos + crypt::BLOCK, padded)?;
            crypt::decrypt5(key, &iv, &mut plain);
            plain.truncate(len as usize);
            plain.drain(..4);
            (crc, plain, at - 4, pos + crypt::BLOCK + padded)
        }
    };
    if crc32fast::hash(&block) != crc {
        bail!("a header fails its checksum");
    }
    Ok((block, at, data_at))
}

fn parse5(vol: &mut Volume, v: usize, password: Option<&str>, out: &mut Parsed) -> Result<()> {
    let mut pos = 8u64;
    let mut saw_main = false;
    // Set by the archive encryption header: every header after it is
    // encrypted with this key.
    let mut key: Option<[u8; 32]> = None;
    loop {
        if vol.ended(pos)? {
            return Ok(());
        }
        let read = read5(vol, pos, key.as_ref());
        let (block, at, data_at) = decrypted(read, key.is_some(), out)?;
        let body = &block[at..];
        let mut p = 0;
        let kind = vint(body, &mut p)?;
        let flags = vint(body, &mut p)?;
        let extra = if flags & 1 != 0 {
            vint(body, &mut p)?
        } else {
            0
        };
        let data = if flags & 2 != 0 {
            vint(body, &mut p)?
        } else {
            0
        };
        let next = data_at
            .checked_add(data)
            .filter(|&n| n <= vol.len)
            .ok_or_else(|| cut("a header's data runs past the end of the volume"))?;
        let extra_at = usize::try_from(extra)
            .ok()
            .and_then(|e| body.len().checked_sub(e))
            .filter(|&e| e >= p)
            .ok_or_else(|| anyhow!("a header's extra area is larger than the header"))?;
        // The archive encryption header comes first, right after the
        // signature, or not at all.
        if pos == 8 {
            out.agree(v, kind == 4)?;
        }
        if kind != 2 {
            out.others.push((vol.start + pos, block.clone()));
        }
        out.places.push((v, vol.start + pos..vol.start + data_at));
        // A service header is laid out like a file's.
        let service = kind == 3
            && file5(v, flags, &body[p..extra_at], &body[extra_at..])
                .is_ok_and(|h| SERVICES.contains(&h.name.as_str()));
        if matches!(kind, 1 | 2 | 4 | 5) {
            out.spans.push(vol.start + pos..vol.start + data_at);
        } else if service {
            out.spans.push(vol.start + pos..vol.start + next);
        }
        match kind {
            1 => {
                let archive = vint(body, &mut p)?;
                // The first volume omits its number, which is zero.
                let number = if archive & 2 != 0 {
                    vint(&body[..extra_at], &mut p)?
                } else {
                    0
                };
                if number != v as u64 {
                    return Err(mismatch(
                        v,
                        format!(
                            "this is volume {} of its set, found in position {}",
                            u128::from(number) + 1,
                            v.saturating_add(1)
                        ),
                    ));
                }
                saw_main = true;
                out.solid |= archive & 4 != 0;
                out.heads.insert(v, data_at);
                // Everything between the main header and the point is
                // freed, and the quick open record copies headers from
                // there. UnRAR passes over it too ([`Session::begin`]).
                if let Some(start) = out.start.as_ref().filter(|s| s.volume == v) {
                    if start.offset < data_at {
                        bail!("the journal's resume point is inside the volume's first headers");
                    }
                    pos = start.offset;
                    continue;
                }
                // A run that resumes reads what is left of a volume it
                // already checked whole.
                if let Some(qo) = quick_open_offset(&body[extra_at..])
                    && vol.live == vol.len
                {
                    check_quick_open(vol, pos.saturating_add(qo), key.as_ref(), password, out)?;
                }
            }
            2 => {
                let mut h = file5(v, flags, &body[p..extra_at], &body[extra_at..])?;
                h.raw = body.to_vec();
                h.start = vol.start + pos;
                h.data = vol.start + data_at;
                h.packed = data;
                // What a link or a copy leads to is in the header, so data
                // under one is no file's, as under a folder.
                if !h.dir && h.redirect.is_none() {
                    out.spans.push(vol.start + data_at..vol.start + next);
                }
                out.headers.push(h);
            }
            4 => {
                if pos != 8 {
                    bail!("an archive encryption header is out of place");
                }
                let (salt, count, check) = archive_crypt5(&body[p..extra_at])?;
                let Some(password) = password else {
                    return Err(PasswordNeeded.into());
                };
                if let Some(check) = check {
                    if !check.matches(password) {
                        return Err(WrongPassword.into());
                    }
                    out.proven = true;
                }
                let k = *out
                    .keys5
                    .entry((salt, count))
                    .or_insert_with(|| crypt::key5(&rar_password(password), &salt, count));
                key = Some(k);
            }
            5 => {
                let end = vint(body, &mut p)?;
                if !saw_main {
                    bail!("the volume has no main header");
                }
                out.more = end & 1 != 0;
                return Ok(());
            }
            _ => {}
        }
        pos = next;
    }
}

/// UnRAR's `RawRead::GetV`: like [`vint`], but a number cut short by the end
/// of `b` reads as 0, as do bytes past 64 bits.
fn getv(b: &[u8], p: &mut usize) -> u64 {
    let mut v = 0u64;
    let mut shift = 0;
    while *p < b.len() && shift < 64 {
        let byte = b[*p];
        *p += 1;
        v = v.wrapping_add(u64::from(byte & 0x7F) << shift);
        if byte & 0x80 == 0 {
            return v;
        }
        shift += 7;
    }
    0
}

/// Where a RAR 5 main header's locator record puts the quick open record,
/// counted from the main header.
fn quick_open_offset(extra: &[u8]) -> Option<u64> {
    let quick_open = |(kind, _, offset)| (kind == QUICK_OPEN).then_some(offset);
    locator_offsets(extra)
        .into_iter()
        .rev()
        .find_map(quick_open)
}

/// The flags of a locator record that say which offsets it holds, in order.
const QUICK_OPEN: u64 = 1;
const RECOVERY: u64 = 2;

/// The archive flag of a RAR 5 main header that says the volume has a
/// recovery record.
const HAS_RECOVERY: u64 = 8;

/// The offsets other than 0 in the locator records of a RAR 5 main header's
/// extra area, each with its flag and the bytes it takes there. Read as
/// UnRAR's `ProcessExtra50` reads them, so both find the same ones.
fn locator_offsets(extra: &[u8]) -> Vec<(u64, std::ops::Range<usize>, u64)> {
    let mut found = Vec::new();
    let mut p = 0;
    while extra.len() - p >= 2 {
        let size = getv(extra, &mut p) as i64;
        let left = extra.len() - p;
        if size <= 0 || left == 0 || size as u64 > left as u64 {
            break;
        }
        let next = p + size as usize;
        let kind = getv(extra, &mut p);
        if p > next {
            break;
        }
        if kind == 1 {
            let flags = getv(extra, &mut p);
            for flag in [QUICK_OPEN, RECOVERY] {
                if flags & flag != 0 {
                    let from = p;
                    let offset = getv(extra, &mut p);
                    if offset != 0 {
                        found.push((flag, from..p, offset));
                    }
                }
            }
        }
        p = next;
    }
    found
}

/// UnRAR reads the copies of headers RAR keeps in a quick open record in
/// place of the headers themselves, and HatchZip reads the archive's own.
/// If a copy differed, UnRAR would decode different bytes than the ones
/// HatchZip frees file by file, and could need some already gone. So every
/// copy has to match what it stands for, byte for byte.
///
/// `at` is where the main header says the record is, which UnRAR follows
/// whether or not the headers lead there. The record is read as UnRAR's
/// `QuickOpen` reads it, and anything it can't be sure of is refused.
fn check_quick_open(
    vol: &mut Volume,
    at: u64,
    key: Option<&[u8; 32]>,
    password: Option<&str>,
    out: &mut Parsed,
) -> Result<()> {
    let unreadable = || {
        anyhow!(
            "the quick open record of this RAR archive cannot be read, so it cannot be checked \
             against the headers it copies. The archive was not modified"
        )
    };
    // Past the end UnRAR finds nothing either.
    if at >= vol.len {
        return Ok(());
    }
    let (block, h, data_at) = read5(vol, at, key).map_err(|_| unreadable())?;
    let body = &block[h..];
    let mut p = 0;
    let kind = vint(body, &mut p)?;
    let flags = vint(body, &mut p)?;
    let extra = if flags & 1 != 0 {
        vint(body, &mut p)?
    } else {
        0
    };
    if flags & 2 != 0 {
        vint(body, &mut p)?;
    }
    let extra_at = usize::try_from(extra)
        .ok()
        .and_then(|e| body.len().checked_sub(e))
        .filter(|&e| e >= p)
        .ok_or_else(unreadable)?;
    if kind != 3 {
        return Ok(());
    }
    let service = file5(0, flags, &body[p..extra_at], &body[extra_at..])?;
    if service.name != "QO" {
        return Ok(());
    }

    // UnRAR reads as much as the record's unpacked size says, from where
    // its data begins.
    const MAX_QUICK_OPEN: u64 = 256 << 20;
    if service.size > MAX_QUICK_OPEN {
        return Err(unreadable());
    }
    let n = service.size.min(vol.len - data_at.min(vol.len));
    let mut data = vol.read(data_at, n)?;
    if service.encrypted {
        // Without the password UnRAR leaves the record alone.
        let Some(password) = password else {
            return Ok(());
        };
        let c = crypt_record5(&body[extra_at..])?.ok_or_else(unreadable)?;
        let key = *out
            .keys5
            .entry((c.salt, c.count))
            .or_insert_with(|| crypt::key5(&rar_password(password), &c.salt, c.count));
        data.truncate(data.len() / crypt::BLOCK as usize * crypt::BLOCK as usize);
        crypt::decrypt5(&key, &c.iv, &mut data);
    }

    // Each copy: a CRC-32, the size of the rest, then flags, its offset back
    // from the record, its length and the bytes. UnRAR reads the first 7
    // bytes and then the rest, so a size that doesn't end within those 7,
    // a size of 0 (which decrypted padding reads as) or a copy running past
    // the data ends the record. A copy that fails its CRC is skipped.
    let mut p = 0;
    while data.len() - p >= 7 {
        let head = &data[p..p + 7];
        let crc = u32le(head, 0)?;
        let Some(size_len) = head[4..].iter().position(|b| b & 0x80 == 0).map(|i| i + 1) else {
            break;
        };
        let size = getv(&head[4..], &mut 0);
        let Some(end) = usize::try_from(size)
            .ok()
            .filter(|&s| s > 0 && s + size_len >= 3)
            .map(|s| p + 4 + size_len + s)
            .filter(|&e| e <= data.len())
        else {
            break;
        };
        let record = &data[p + 4..end];
        p = end;
        if crc32fast::hash(record) != crc {
            continue;
        }
        let mut q = size_len;
        let _flags = getv(record, &mut q);
        let offset = getv(record, &mut q);
        let len = getv(record, &mut q);
        if len > MAX_HEADER {
            continue;
        }
        // Bytes the record doesn't have read as zeros.
        let mut copy = record.get(q..).unwrap_or_default().to_vec();
        copy.resize(len as usize, 0);
        let same = at
            .checked_sub(offset)
            .and_then(|pos| vol.read(pos, len).ok())
            .is_some_and(|disk| disk == copy);
        if !same {
            bail!(
                "the quick open record of this RAR archive does not match the headers it copies, \
                 so UnRAR would read different files than HatchZip. The archive was not modified"
            );
        }
    }
    Ok(())
}

/// How the data of a RAR 5 file or service header is encrypted.
struct DataCrypt {
    count: u8,
    salt: [u8; 16],
    iv: [u8; 16],
}

/// The encryption record in the extra area of a RAR 5 file or service
/// header, if it has one.
fn crypt_record5(extra: &[u8]) -> Result<Option<DataCrypt>> {
    let mut e = 0;
    while e < extra.len() {
        let len = usize::try_from(vint(extra, &mut e)?).unwrap_or(usize::MAX);
        let end = e
            .checked_add(len)
            .filter(|&end| end <= extra.len())
            .ok_or_else(|| anyhow!("a header's extra record runs past its end"))?;
        let kind = vint(extra, &mut e)?;
        // The type is part of the record, so it has to end inside it too.
        if e > end {
            bail!("a header's extra record runs past its end");
        }
        if kind == 1 {
            let record = &extra[e..end];
            let (_, count, salt, p) = crypt_start5(record)?;
            let iv: [u8; 16] = record
                .get(p..p + 16)
                .ok_or_else(|| anyhow!("a header is cut short"))?
                .try_into()
                .expect("16 bytes");
            return Ok(Some(DataCrypt { count, salt, iv }));
        }
        e = end;
    }
    Ok(None)
}

fn file5(v: usize, hflags: u64, b: &[u8], extra: &[u8]) -> Result<Header> {
    let mut p = 0;
    let flags = vint(b, &mut p)?;
    let size = vint(b, &mut p)?;
    let attr = vint(b, &mut p)?;
    let mtime = if flags & 2 != 0 {
        let t = u32le(b, p)?;
        p += 4;
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::from(t)))
    } else {
        None
    };
    let crc = if flags & 4 != 0 {
        let c = u32le(b, p)?;
        p += 4;
        Some(c)
    } else {
        None
    };
    let info = vint(b, &mut p)?;
    let host = vint(b, &mut p)?;
    let n = usize::try_from(vint(b, &mut p)?).unwrap_or(usize::MAX);
    let name = b
        .get(p..p.saturating_add(n))
        .ok_or_else(|| anyhow!("a header is cut short"))?;
    if flags & 8 != 0 {
        bail!("an entry has no recorded size");
    }
    let dir = flags & 1 != 0;
    let mode = (host == 1).then_some(attr as u32);

    // Compression information: the algorithm's version in bits 0 to 5 (0 is
    // RAR 5, 1 is RAR 7), solid in bit 6, the method in bits 7 to 9 (0 is
    // stored), and the dictionary in bits 10 and up, as UnRAR reads it.
    let version = info & 0x3F;
    let dict = if dir || version > 1 {
        0
    } else {
        let base = 0x20000u64 << ((info >> 10) & if version == 0 { 0x0F } else { 0x1F });
        if version == 1 {
            base + base / 32 * ((info >> 15) & 0x1F)
        } else {
            base
        }
    };

    let (mut encrypted, mut check, mut link) = (false, None, is_symlink_mode(mode));
    let mut redirect = None;
    let mut blake2 = false;
    let mut e = 0;
    while e < extra.len() {
        let len = usize::try_from(vint(extra, &mut e)?).unwrap_or(usize::MAX);
        let end = e
            .checked_add(len)
            .filter(|&end| end <= extra.len())
            .ok_or_else(|| anyhow!("a header's extra record runs past its end"))?;
        let kind = vint(extra, &mut e)?;
        // The type is part of the record, so it has to end inside it too.
        if e > end {
            bail!("a header's extra record runs past its end");
        }
        match kind {
            1 => {
                encrypted = true;
                check = crypt5(&extra[e..end])?;
            }
            // A hash record: its type, 0 for BLAKE2sp, then the 32 bytes.
            2 => {
                let mut at = e;
                blake2 = vint(extra, &mut at)? == 0 && end.checked_sub(at) == Some(32);
            }
            5 => {
                link = true;
                redirect = redirect5(&extra[e..end])?;
            }
            _ => {}
        }
        e = end;
    }
    Ok(Header {
        volume: v,
        start: 0,
        data: 0,
        packed: 0,
        name: String::from_utf8_lossy(name).into_owned(),
        rar5: true,
        dir,
        size,
        before: hflags & 8 != 0,
        after: hflags & 0x10 != 0,
        encrypted,
        check,
        link,
        redirect,
        solid: info & 0x40 != 0,
        stored: (info >> 7) & 7 == 0,
        crc,
        dict,
        known: version <= 1,
        rar7: version == 1,
        blake2,
        mode,
        mtime,
        raw: Vec::new(),
    })
}

/// A RAR 5 file's redirection record: its type and the name it redirects
/// to. UnRAR ignores a record with an empty name, and so does HatchZip:
/// the file stays a link it refuses.
fn redirect5(r: &[u8]) -> Result<Option<(u64, Vec<u8>)>> {
    let mut p = 0;
    let kind = vint(r, &mut p)?;
    let _flags = vint(r, &mut p)?;
    let n = usize::try_from(vint(r, &mut p)?).unwrap_or(usize::MAX);
    let name = p
        .checked_add(n)
        .and_then(|end| r.get(p..end))
        .ok_or_else(|| anyhow!("a header's redirection record runs past its end"))?;
    Ok((!name.is_empty()).then(|| (kind, name.to_vec())))
}

/// The encryption record of a RAR 5 file: its password check value, if it
/// has a valid one.
fn crypt5(r: &[u8]) -> Result<Option<Check>> {
    let (flags, count, salt, p) = crypt_start5(r)?;
    // Then the 16 bytes of the AES initialization vector.
    check_value5(r, p + 16, flags, count, salt)
}

/// The archive encryption header of RAR 5, which comes before every
/// encrypted header: the salt and iteration count of their key, and the
/// password check value, if it has a valid one. It has no IV of its own;
/// every header after it carries one.
fn archive_crypt5(r: &[u8]) -> Result<([u8; 16], u8, Option<Check>)> {
    let (flags, count, salt, p) = crypt_start5(r)?;
    Ok((salt, count, check_value5(r, p, flags, count, salt)?))
}

/// What a file's encryption record and the archive encryption header begin
/// with: their flags, the log2 of the PBKDF2 iteration count, and the salt,
/// then where the rest begins.
fn crypt_start5(r: &[u8]) -> Result<(u64, u8, [u8; 16], usize)> {
    let mut p = 0;
    let version = vint(r, &mut p)?;
    let flags = vint(r, &mut p)?;
    let count = *r.get(p).ok_or_else(|| anyhow!("a header is cut short"))?;
    p += 1;
    // UnRAR's limits: encryption version 0, at most 2^24 iterations.
    if version > 0 || count > 24 {
        return Err(unknown_encryption());
    }
    let salt: [u8; 16] = r
        .get(p..p + 16)
        .ok_or_else(|| anyhow!("a header is cut short"))?
        .try_into()
        .expect("16 bytes");
    Ok((flags, count, salt, p + 16))
}

/// The password check value at `p`, present when bit 0 of `flags` is set.
fn check_value5(
    r: &[u8],
    p: usize,
    flags: u64,
    count: u8,
    salt: [u8; 16],
) -> Result<Option<Check>> {
    let cut = || anyhow!("a header is cut short");
    if flags & 1 == 0 {
        return Ok(None);
    }
    let value: [u8; 8] = r
        .get(p..p + 8)
        .ok_or_else(cut)?
        .try_into()
        .expect("8 bytes");
    let sum = r.get(p + 8..p + 12).ok_or_else(cut)?;
    // The value carries a checksum of its own, so damage to it is not taken
    // for a wrong password; UnRAR ignores a value that fails it.
    if Sha256::digest(value)[..4] != *sum {
        return Ok(None);
    }
    Ok(Some(Check { count, salt, value }))
}

/// One RAR 4 header as stored at `pos`, checked against its checksum, and
/// where it ends. With `crypt`, the password in 16-bit units and the keys
/// derived so far, the header is encrypted, behind its salt and padded to
/// whole AES blocks, as UnRAR's `ReadHeader15` reads it.
fn read4(vol: &mut Volume, pos: u64, crypt: Option<(&[u8], &mut Keys4)>) -> Result<(Vec<u8>, u64)> {
    let size_of = |head: &[u8]| -> Result<u64> {
        let size = u64::from(u16le(head, 5)?);
        if size < 7 {
            bail!("a header has an impossible size");
        }
        Ok(size)
    };
    let (block, end) = match crypt {
        None => {
            let size = size_of(&vol.read(pos, 7)?)?;
            (vol.read(pos, size)?, pos + size)
        }
        Some((password, keys)) => {
            let salt: [u8; 8] = vol.read(pos, 8)?.try_into().expect("eight bytes");
            let (key, iv) = *keys
                .entry(salt)
                .or_insert_with(|| crypt::key4(password, &salt));
            let at = pos + 8;
            let mut first = vol.read(at, crypt::BLOCK)?;
            crypt::decrypt4(&key, &iv, &mut first);
            let size = size_of(&first)?;
            let padded = size.next_multiple_of(crypt::BLOCK);
            let mut plain = vol.read(at, padded)?;
            crypt::decrypt4(&key, &iv, &mut plain);
            plain.truncate(size as usize);
            (plain, at + padded)
        }
    };
    if u32::from(u16le(&block, 0)?) != crc32fast::hash(&block[2..]) & 0xFFFF {
        bail!("a header fails its checksum");
    }
    Ok((block, end))
}

fn parse4(vol: &mut Volume, v: usize, password: Option<&str>, out: &mut Parsed) -> Result<()> {
    let mut pos = 7u64;
    let mut saw_main = false;
    // Set by a main header that says the headers are encrypted: the password
    // as RAR 4 derives keys from it.
    let mut encrypted: Option<Vec<u8>> = None;
    loop {
        if vol.ended(pos)? {
            return Ok(());
        }
        let read = read4(
            vol,
            pos,
            encrypted.as_deref().map(|pw| (pw, &mut out.keys4)),
        );
        let (block, end) = decrypted(read, encrypted.is_some(), out)?;
        let kind = block[2];
        let flags = u16le(&block, 3)?;
        let data = match kind {
            // File and service headers: the packed size, and its high half
            // for large files.
            0x74 | 0x7A => {
                let high = if flags & 0x100 != 0 {
                    u64::from(u32le(&block, 32)?) << 32
                } else {
                    0
                };
                u64::from(u32le(&block, 7)?) | high
            }
            _ if flags & 0x8000 != 0 => u64::from(u32le(&block, 7)?),
            _ => 0,
        };
        let next = end
            .checked_add(data)
            .filter(|&n| n <= vol.len)
            .ok_or_else(|| cut("a header's data runs past the end of the volume"))?;
        if kind != 0x74 {
            out.others.push((vol.start + pos, block.clone()));
        }
        // 0x7A is a service header, laid out like a file's; 0x75, 0x76, 0x78
        // and 0x79 are what RAR 2 had for a comment, a signature and
        // recovery data.
        let service = matches!(kind, 0x75 | 0x76 | 0x78 | 0x79)
            || kind == 0x7A
                && file4(v, flags, &block).is_ok_and(|h| SERVICES.contains(&h.name.as_str()));
        if matches!(kind, 0x73 | 0x74 | 0x7B) {
            out.spans.push(vol.start + pos..vol.start + end);
        } else if service {
            out.spans.push(vol.start + pos..vol.start + next);
        }
        match kind {
            0x73 => {
                if saw_main {
                    bail!("the volume has a second main header");
                }
                let hp = flags & 0x80 != 0;
                out.agree(v, hp)?;
                if hp {
                    let Some(password) = password else {
                        return Err(PasswordNeeded.into());
                    };
                    encrypted = Some(utf16_raw(password));
                }
                saw_main = true;
                out.solid |= flags & 0x08 != 0;
            }
            0x74 => {
                let mut h = file4(v, flags, &block)?;
                h.raw = block.to_vec();
                h.start = vol.start + pos;
                h.data = vol.start + end;
                h.packed = data;
                if !h.dir {
                    out.spans.push(vol.start + end..vol.start + next);
                }
                out.headers.push(h);
            }
            0x7B => {
                if !saw_main {
                    bail!("the volume has no main header");
                }
                out.more = flags & 1 != 0;
                return Ok(());
            }
            _ => {}
        }
        pos = next;
    }
}

fn file4(v: usize, flags: u16, b: &[u8]) -> Result<Header> {
    let host = b
        .get(15)
        .copied()
        .ok_or_else(|| anyhow!("a header is cut short"))?;
    let unp = u64::from(u32le(b, 11)?);
    let crc = u32le(b, 16)?;
    let method = b
        .get(25)
        .copied()
        .ok_or_else(|| anyhow!("a header is cut short"))?;
    let n = usize::from(u16le(b, 26)?);
    let attr = u32le(b, 28)?;
    let (high, at) = if flags & 0x100 != 0 {
        (u64::from(u32le(b, 36)?) << 32, 40)
    } else {
        (0, 32)
    };
    let raw = b
        .get(at..at + n)
        .ok_or_else(|| anyhow!("a header is cut short"))?;
    let name = if flags & 0x200 != 0 {
        decode_name(raw)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    let dir = flags & 0xE0 == 0xE0;
    let mode = (host == 3).then_some(attr);
    Ok(Header {
        volume: v,
        start: 0,
        data: 0,
        packed: 0,
        name,
        rar5: false,
        dir,
        size: unp | high,
        before: flags & 1 != 0,
        after: flags & 2 != 0,
        encrypted: flags & 4 != 0,
        check: None,
        link: is_symlink_mode(mode),
        redirect: None,
        solid: flags & 0x10 != 0,
        stored: method == 0x30,
        crc: Some(crc),
        // At most 4 MB in RAR 4.
        dict: 0,
        known: true,
        rar7: false,
        blake2: false,
        mode,
        // The times are DOS local times, which can't be placed on the
        // timeline without the zone the archive was made in.
        mtime: None,
        raw: Vec::new(),
    })
}

/// RAR4 stores a name as a plain form (OEM on Windows, UTF-8 elsewhere), a
/// NUL, and a compact encoding of the Unicode one, as UnRAR's
/// `EncodeFileName::Decode` reads it.
fn decode_name(raw: &[u8]) -> String {
    let Some(nul) = raw.iter().position(|&b| b == 0) else {
        return String::from_utf8_lossy(raw).into_owned();
    };
    let (plain, enc) = (&raw[..nul], &raw[nul + 1..]);
    let Some((&high, enc)) = enc.split_first() else {
        return String::from_utf8_lossy(plain).into_owned();
    };
    let high = u16::from(high) << 8;
    let mut out: Vec<u16> = Vec::new();
    let (mut i, mut flags, mut bits) = (0, 0u8, 0u8);
    while i < enc.len() {
        if bits == 0 {
            flags = enc[i];
            i += 1;
            bits = 8;
            if i >= enc.len() {
                break;
            }
        }
        bits -= 2;
        match (flags >> bits) & 3 {
            0 => {
                out.push(u16::from(enc[i]));
                i += 1;
            }
            1 => {
                out.push(u16::from(enc[i]) | high);
                i += 1;
            }
            2 => {
                let Some(pair) = enc.get(i..i + 2) else { break };
                out.push(u16::from_le_bytes([pair[0], pair[1]]));
                i += 2;
            }
            // A run copied from the plain form at the same position as the
            // character it gives, which is not where the previous run ended
            // once another opcode has given a character.
            _ => {
                let len = enc[i];
                i += 1;
                let fix = if len & 0x80 != 0 {
                    let Some(&fix) = enc.get(i) else { break };
                    i += 1;
                    Some(fix)
                } else {
                    None
                };
                for _ in 0..(len & 0x7F) + 2 {
                    let Some(&b) = raw.get(out.len()) else { break };
                    out.push(match fix {
                        Some(fix) => u16::from(b.wrapping_add(fix)) | high,
                        None => u16::from(b),
                    });
                }
            }
        }
    }
    if out.is_empty() {
        return String::from_utf8_lossy(plain).into_owned();
    }
    String::from_utf16_lossy(&out)
}

/// What restore writes over bytes of the archive, and where.
type Patches = Vec<(u64, Vec<u8>)>;

/// What ends a restored set: an end of archive header, in the format of the
/// volume `keep` falls in, saying no volume follows. Everything below `keep`
/// is untouched files with their headers, but for the main header of a RAR 5
/// volume that points at records the extraction cut off: the patches returned
/// with the end header clear those offsets, see [`clear_locator`].
///
/// A volume made with "Encrypt file names" gets its end header encrypted
/// the way every other header of it is, so it needs `password`, which the
/// caller has already proven by reading the headers with it. It is only
/// used here, and never written anywhere.
pub fn closing(storage: &Storage, keep: u64, password: Option<&str>) -> Result<(Vec<u8>, Patches)> {
    let part = storage
        .parts()
        .iter()
        .rev()
        .find(|p| p.start < keep)
        .ok_or_else(|| anyhow!("nothing of the archive is left to restore"))?;
    // The signature and the first header's type and flags; every volume
    // left holds at least its main header.
    let mut head = [0u8; 16];
    let mut r = storage.reader(None);
    r.seek(SeekFrom::Start(part.start))?;
    r.read_exact(&mut head)?;
    let sig = &head[..8];
    let encrypted = if sig.starts_with(SIG5) {
        let mut at = 12;
        vint(&head, &mut at).and_then(|_| vint(&head, &mut at))? == 4
    } else {
        sig.starts_with(SIG4) && u16le(&head, 10)? & 0x80 != 0
    };
    let password = match (encrypted, password) {
        (false, _) => None,
        (true, Some(p)) => Some(p),
        (true, None) => return Err(PasswordNeeded.into()),
    };
    if sig.starts_with(SIG5) {
        // Size 3: type 5, no header flags, no end flags.
        let body = [3u8, 5, 0, 0];
        let mut out = crc32fast::hash(&body).to_le_bytes().to_vec();
        out.extend(body);
        let mut vol = Volume {
            r: &mut r,
            start: part.start,
            len: part.len,
            live: (keep - part.start).min(part.len),
        };
        let Some(password) = password else {
            return Ok((out, clear_locator(&mut vol, 8, None)?));
        };
        let (salt, count) = archive_key5(&mut vol, password)?;
        let key = crypt::key5(&rar_password(password), &salt, count);
        let iv: [u8; 16] = random()?;
        out.resize(crypt::BLOCK as usize, 0);
        crypt::encrypt5(&key, &iv, &mut out);
        // The main header comes right after the archive encryption header.
        let main = read5(&mut vol, 8, None)?.2;
        let patches = clear_locator(&mut vol, main, Some(&key))?;
        Ok(([&iv[..], &out].concat(), patches))
    } else if sig.starts_with(SIG4) {
        let mut b = vec![0, 0, 0x7B, 0x00, 0x40, 7, 0];
        let crc = (crc32fast::hash(&b[2..]) & 0xFFFF) as u16;
        b[..2].copy_from_slice(&crc.to_le_bytes());
        let Some(password) = password else {
            return Ok((b, Vec::new()));
        };
        let salt: [u8; 8] = random()?;
        let (key, iv) = crypt::key4(&utf16_raw(password), &salt);
        b.resize(crypt::BLOCK as usize, 0);
        crypt::encrypt4(&key, &iv, &mut b);
        Ok(([&salt[..], &b].concat(), Vec::new()))
    } else {
        bail!("{} is not a RAR volume", part.path.display())
    }
}

/// A RAR 5 main header can say where the volume's quick open and recovery
/// records are, which lie behind its files and are cut off before them.
/// UnRAR follows the offset of a quick open record that is gone and reports
/// "Unexpected end of archive", although every file is there. This is the
/// patch that writes 0, no record, over each offset past the end of what is
/// left, in as many bytes as it had, so that no header moves. A volume cut
/// anywhere has lost its recovery record, so the flag that says it has one
/// is cleared too. `pos` is where the main header is, and `key` its key if
/// it is encrypted.
fn clear_locator(vol: &mut Volume, pos: u64, key: Option<&[u8; 32]>) -> Result<Patches> {
    let (mut block, at, _) = read5(vol, pos, key)?;
    let mut p = at;
    if vint(&block, &mut p)? != 1 {
        return Ok(Vec::new());
    }
    let flags = vint(&block, &mut p)?;
    let extra = match flags & 1 {
        0 => 0,
        _ => vint(&block, &mut p)?,
    };
    if flags & 2 != 0 {
        vint(&block, &mut p)?;
    }
    let archive_flags_at = p;
    let archive_flags = vint(&block, &mut p)?;
    let extra_at = usize::try_from(extra)
        .ok()
        .and_then(|e| block.len().checked_sub(e))
        .filter(|&e| e >= p)
        .ok_or_else(|| anyhow!("a header's extra area is larger than the header"))?;
    let stale: Vec<_> = locator_offsets(&block[extra_at..])
        .into_iter()
        .filter(|(_, _, offset)| pos.saturating_add(*offset) >= vol.live)
        .collect();
    let no_recovery = archive_flags & HAS_RECOVERY != 0 && vol.live < vol.len;
    if stale.is_empty() && !no_recovery {
        return Ok(Vec::new());
    }
    if no_recovery {
        // The flag is in the lowest seven bits, so in the number's lowest
        // byte, which stays as long as it was.
        block[archive_flags_at] &= !(HAS_RECOVERY as u8);
    }
    for (_, bytes, _) in stale {
        let field = &mut block[extra_at + bytes.start..extra_at + bytes.end];
        let last = field.len() - 1;
        field[..last].fill(0x80);
        field[last] = 0;
    }
    let mut out = crc32fast::hash(&block).to_le_bytes().to_vec();
    out.extend(block);
    if let Some(key) = key {
        let iv: [u8; 16] = random()?;
        out.resize(out.len().next_multiple_of(crypt::BLOCK as usize), 0);
        crypt::encrypt5(key, &iv, &mut out);
        out = [&iv[..], &out].concat();
    }
    Ok(vec![(vol.start + pos, out)])
}

/// The salt and iteration count of the header key in the archive encryption
/// header of a RAR 5 volume, right after its signature, with `password`
/// checked against its check value where it has one.
fn archive_key5(vol: &mut Volume, password: &str) -> Result<([u8; 16], u8)> {
    let (block, at, _) = read5(vol, 8, None)?;
    let body = &block[at..];
    let mut p = 0;
    let kind = vint(body, &mut p)?;
    let flags = vint(body, &mut p)?;
    let extra = if flags & 1 != 0 {
        vint(body, &mut p)?
    } else {
        0
    };
    if flags & 2 != 0 {
        vint(body, &mut p)?;
    }
    let extra_at = usize::try_from(extra)
        .ok()
        .and_then(|e| body.len().checked_sub(e))
        .filter(|&e| e >= p)
        .ok_or_else(|| anyhow!("a header's extra area is larger than the header"))?;
    if kind != 4 {
        bail!("the volume has no archive encryption header");
    }
    let (salt, count, check) = archive_crypt5(&body[p..extra_at])?;
    if check.is_some_and(|c| !c.matches(password)) {
        return Err(WrongPassword.into());
    }
    Ok((salt, count))
}

/// Bytes from the system's random source, for the IV or salt in front of a
/// header restore encrypts. RAR itself puts fresh ones in front of every
/// header.
fn random<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| anyhow!("reading random bytes from the system: {e}"))?;
    Ok(b)
}

// -- Decoding -------------------------------------------------------------

impl Format for Rar {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(RarWorker {
            fmt: self,
            session: None,
        }))
    }

    fn serial(&self) -> bool {
        true
    }

    /// A stored file that lies whole in one volume, with a CRC-32 to check
    /// it by, is bytes the engine can read and free itself.
    fn stream(&self, unit: &Unit) -> Result<Option<Stream>> {
        let f = &self.files[unit.key];
        if self.solid || f.dir || f.link || f.encrypted || !f.stored || f.first != f.last {
            return Ok(None);
        }
        let (Some(crc), [(data, packed)]) = (f.crc, f.pieces.as_slice()) else {
            return Ok(None);
        };
        if *packed != f.size {
            return Ok(None);
        }
        Ok(Some(Stream {
            data_start: *data,
            packed: *packed,
            codec: Codec::Stored,
            crc: Some(crc),
        }))
    }

    fn accounted(&self, _units: &[Unit]) -> Result<Option<Accounted>> {
        Ok(Some(Accounted {
            spans: self.spans.clone(),
            attributes: false,
        }))
    }

    fn solid_unit(&self, _unit: &Unit) -> Option<&dyn SolidStream> {
        self.stream.as_ref().map(|s| s as &dyn SolidStream)
    }

    fn refuses_in_place(&self) -> Option<String> {
        self.refusal.clone()
    }

    /// UnRAR checks each file itself and reports data that fails its
    /// checksum or does not decode as `ERAR_BAD_DATA`, which is damage once
    /// HatchZip has read the file's headers and data itself
    /// ([`Rar::file_holds`]). Not in a solid archive, where every file
    /// after a damaged one is lost too; not in an encrypted file without a
    /// check value for the password, where a wrong password fails the same
    /// way; and not in a file any of whose headers lacks a CRC-32, such as
    /// a RAR 5 file with a BLAKE2 hash or none: UnRAR checks no checksum it
    /// does not have, so such a file whose data ended early, a volume cut
    /// short while the run was under way, can come out short with no error
    /// at all, and nothing tells that from damage. A file that comes out
    /// short without an error is never damage either ([`Chunks`]).
    fn damage_proof(&self, unit: &Unit) -> Option<Proof> {
        let f = self.files.get(unit.key)?;
        let proven = !f.encrypted || self.proves_password(f);
        // UnRAR reports data that ends early the same way as any other.
        (!self.solid && proven && f.crc_each).then_some(Proof { end: false })
    }

    fn skip_refusal(&self) -> Option<&'static str> {
        let encrypted = || self.files.iter().filter(|f| f.encrypted && !f.dir);
        if self.solid {
            Some(
                "this RAR archive is solid, so damage in one file leaves every file after it \
                 undecodable, and there is no file after it to go on to",
            )
        } else if self.rar4 && encrypted().next().is_some() {
            Some(
                "the archive is encrypted with RAR 4, which records no check value for the \
                 password, so in an encrypted file a wrong password cannot be told from damage",
            )
        } else if encrypted().any(|f| !self.proves_password(f)) {
            Some(
                "some encrypted files of this RAR archive carry no check value for the \
                 password, so in them a wrong password cannot be told from damage",
            )
        } else {
            None
        }
    }

    fn password_check(&self) -> PasswordCheck {
        let encrypted = || self.files.iter().filter(|f| f.encrypted && !f.dir);
        if !self.rar4 && encrypted().all(|f| f.check.is_some()) {
            PasswordCheck::Headers
        } else {
            PasswordCheck::WholeUnit
        }
    }

    fn prove_password(&self) -> Result<()> {
        let Some(password) = self.password.as_deref() else {
            return Err(PasswordNeeded.into());
        };
        let checks: HashSet<&Check> = self.files.iter().filter_map(|f| f.check.as_ref()).collect();
        if checks.iter().all(|c| c.matches(password)) {
            Ok(())
        } else {
            Err(WrongPassword.into())
        }
    }
}

impl Rar {
    /// The target of `files[index]`, a symbolic link ([`File::symlink`]),
    /// or the error its data reads as. A RAR 4 target is read from the
    /// volume and checked against the file's CRC-32, as UnRAR checks it;
    /// one that fails is damage, which `--skip-damaged` goes past.
    fn symlink_target(&self, index: usize) -> Result<Result<Vec<u8>, io::Error>> {
        let f = &self.files[index];
        match f.symlink() {
            Some(Symlink::Named(target)) => Ok(Ok(target)),
            Some(Symlink::InData) => Ok(read_link4(&mut self.storage.reader(None), f)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, WrongChecksum))),
            None => bail!("'{}' is not a symbolic link", f.name),
        }
    }

    /// The headers prove the password for the encrypted file `f`: RAR 5
    /// keeps a check value for it, which UnRAR compares before decoding.
    fn proves_password(&self, f: &File) -> bool {
        !self.rar4 && f.check.is_some()
    }

    /// Whether `files[index]`'s failure can only be in its data: every
    /// volume it spans is still in place with all of its data readable
    /// ([`volumes_read`]), and the headers UnRAR reads to find the file
    /// and its continuations still parse, to the same pieces of the same
    /// file, with every header of those volumes byte for byte as it was
    /// when the archive was opened. UnRAR goes on past a continuation
    /// header it could not find, and the file then fails its checksum as
    /// damage does.
    ///
    /// UnRAR opens the volumes by their names, and the headers are parsed
    /// again through the handles this run holds, so every name must still
    /// name the file it named when the archive was opened. A volume renamed
    /// over during the run is read by UnRAR and not by the handles.
    fn file_holds(&self, index: usize) -> bool {
        let f = &self.files[index];
        let parts = self.storage.parts();
        let same = (f.first..=f.last).all(|v| {
            self.ids
                .get(v)
                .and_then(|id| id.as_ref())
                .is_some_and(|was| volume_matches(&self.storage, v, was))
        });
        same && volumes_read(f, parts, Some(&self.storage)) && self.headers_hold(f)
    }

    /// Whether every piece of `files[index]` reads the same through the
    /// system's cache as past it ([`Storage::cache_agrees`]). Its headers
    /// are read past the cache by [`Self::headers_hold`].
    fn cache_agrees(&self, index: usize) -> io::Result<bool> {
        for &(at, len) in &self.files[index].pieces {
            if !self.storage.cache_agrees(at, len)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn headers_hold(&self, f: &File) -> bool {
        let start = self.stream.as_ref().and_then(solid::Solid::start);
        let needed = start.as_ref().map_or(0, |s| s.volume);
        let Ok(end) = self.storage.current_len_from(needed) else {
            return false;
        };
        let parts = self.storage.parts();
        let mut reader = self.storage.reader(None);
        let mut parsed = Parsed {
            start,
            ..Parsed::default()
        };
        for v in f.first..=f.last {
            let Some(part) = parts.get(v) else {
                return false;
            };
            let live = end.saturating_sub(part.start).min(part.len);
            let password = self.password.as_deref();
            if parse_volume(&mut reader, v, part, live, password, &mut parsed).is_err() {
                return false;
            }
        }
        // Field for field, every header of the file as it was checked when
        // the archive was opened: a header that still reads but says
        // something else, another CRC-32 for one, makes UnRAR fail data
        // that is fine.
        let theirs = |hs: &[Header]| -> Vec<u64> {
            hs.iter()
                .filter(|h| (f.first..=f.last).contains(&h.volume))
                .filter(|h| f.pieces.contains(&(h.data, h.packed)) && h.name == f.name)
                .map(|h| h.start)
                .collect()
        };
        let checked = theirs(&self.headers);
        // And every other header of those volumes, byte for byte, as far as
        // the archive still goes: a main or end header that says something
        // else, its volume flags for one, changes how UnRAR reads the set.
        // A run cuts the archive only at a file's header, so whatever
        // header is left before the cut is whole.
        let span = parts[f.first].start..(parts[f.last].start + parts[f.last].len).min(end);
        let around = |hs: &[(u64, Vec<u8>)]| -> Vec<(u64, Vec<u8>)> {
            hs.iter()
                .filter(|(at, _)| span.contains(at))
                .cloned()
                .collect()
        };
        checked.len() == f.pieces.len()
            && around(&self.others) == around(&parsed.others)
            && checked == theirs(&parsed.headers)
            && checked.iter().all(|&start| {
                let ours = self.headers.iter().find(|h| h.start == start);
                let now = parsed.headers.iter().find(|h| h.start == start);
                matches!((ours, now), (Some(a), Some(b)) if a == b)
            })
    }
}

struct RarWorker<'a> {
    fmt: &'a Rar,
    /// Open between units of one batch, positioned after the last one.
    session: Option<Session>,
}

impl Worker for RarWorker<'_> {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        if unit.encrypted && self.fmt.password.is_none() {
            return Err(PasswordNeeded.into());
        }
        let mut result = Ok(());
        for (i, item) in unit.items.iter().enumerate() {
            result = self.extract_one(unit.key + i, item, sink);
            if result.is_err() {
                break;
            }
        }
        if result.is_err() {
            // Wherever UnRAR stopped, the next unit starts from a fresh open.
            self.session = None;
        }
        result
    }
}

impl RarWorker<'_> {
    fn extract_one(&mut self, index: usize, item: &Item, sink: &mut dyn Sink) -> Result<()> {
        let fmt = self.fmt;
        flip_after_open(&fmt.storage);
        if matches!(item.kind, Kind::Dir | Kind::HardLink(_) | Kind::FileCopy(_)) {
            // Nothing to decode; the walk steps over its header later.
            return sink.item(item, &mut io::empty());
        }
        if item.kind == Kind::Symlink {
            // UnRAR never hands out a link's target, not even when it tests
            // the file, so it is read here. The walk steps over its header
            // later, as over a folder's.
            let target = fmt
                .symlink_target(index)
                .with_context(|| format!("reading the target of '{}'", item.path.display()))?;
            return match target {
                Ok(target) => sink.item(item, &mut target.as_slice()),
                Err(damaged) => sink.item(item, &mut Failing(Some(damaged))),
            };
        }
        // The second decoding of a file that failed is meant to read past
        // the system's cache (`Reads::from_disk`), but UnRAR opens the
        // volumes itself and reads through it. So the file's data is read
        // here through the cache and past it first: where the two agree,
        // UnRAR reads what the disk holds. Where they don't, or a read
        // can't go past the cache, the decoding proves nothing.
        let reads = fmt.storage.reads();
        if reads.to_disk() {
            let agrees = fmt.cache_agrees(index).with_context(|| {
                format!(
                    "reading '{}' from its volumes before decoding it a second time, so \
                     nothing was saved as damaged. Check that every volume is there and can be \
                     read, then run the command again",
                    item.path.display()
                )
            })?;
            if !agrees {
                reads.count_cache_answered();
            }
        }
        if super::storage::misread_cached_at().is_some() {
            // Closed before the test knob writes the byte, and opened again
            // after: UnRAR may hold a volume open in a way that keeps others
            // from writing to it.
            self.session = None;
        }
        let misread = misread_by_unrar(&fmt.storage, &fmt.files[index]);
        if self.session.as_ref().is_none_or(|s| s.next > index) {
            // Dropped first: only one handle may be open at a time.
            self.session = None;
            let f = &fmt.files[index];
            let password = fmt.password.as_deref();
            self.session = Some(match &fmt.stream {
                Some(stream) => stream.session()?,
                None => {
                    let (volume, next) = if fmt.solid {
                        (0, 0)
                    } else {
                        let next = fmt.files.iter().position(|g| g.first == f.first);
                        (f.first, next.unwrap_or(index))
                    };
                    let mode = native::RAR_OM_EXTRACT;
                    let volumes = fmt.volumes.as_ref();
                    Session::open(&fmt.storage, volume, mode, password, next, volumes)?
                }
            });
        }
        let session = self.session.as_mut().expect("opened above");
        let (tx, rx) = sync_channel::<Msg>(4);
        let decoded = thread::scope(|s| {
            let decoder = s.spawn(move || session.decode(index, fmt, tx));
            let mut data = Chunks {
                rx,
                buf: Vec::new(),
                at: 0,
                done: false,
                failed: false,
                size: fmt.files[index].size,
                got: 0,
            };
            // The sink may stop short of the end of the data; the rest is
            // read so the decoder finishes and checks its checksum.
            let sunk = sink.item(item, &mut data).and_then(|()| {
                io::copy(&mut data, &mut io::sink())?;
                Ok(())
            });
            let decoder_failed = data.failed;
            // Dropping the receiver makes the callback ask UnRAR to stop.
            drop(data);
            let decoded = decoder
                .join()
                .map_err(|_| anyhow!("the RAR decoder crashed"))?;
            match (sunk, decoded) {
                (Ok(()), r) => r,
                // The sink failed on what the decoder reported; the
                // decoder's error says more, such as a wrong password. Not
                // where the sink took it for damage, which it either went
                // past or reports as such.
                (Err(e), Err(d))
                    if decoder_failed && !engine::is_skipped(&e) && !engine::is_damage(&e) =>
                {
                    Err(d)
                }
                (Err(e), _) => Err(e),
            }
        });
        if misread.is_some() {
            self.session = None;
        }
        drop(misread);
        decoded
    }
}

/// Data that fails with the error it holds, as a link's target that fails
/// its checksum reads.
struct Failing(Option<io::Error>);

impl Read for Failing {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(self
            .0
            .take()
            .unwrap_or_else(|| io::Error::other("the link's target was already reported")))
    }
}

/// Lets the test suite have UnRAR read the wrong byte that
/// `HATCHZIP_MISREAD_CACHED` has the system's cache hold for every read
/// that does not go past it (see `storage::misread_cached`). UnRAR never
/// reads past the cache, so the byte is changed in its volume while UnRAR
/// decodes the file it is in, and changed back after. Only in a debug
/// build, never in an extraction that keeps the archive, and only to a
/// volume in the system's temporary folder, as [`flip_after_open`].
fn misread_by_unrar(storage: &Storage, f: &File) -> Option<Misread> {
    let at = super::storage::misread_cached_at()?;
    if storage.protected() || !f.pieces.iter().any(|&(d, n)| (d..d + n).contains(&at)) {
        return None;
    }
    let part = storage
        .parts()
        .iter()
        .find(|p| (p.start..p.start + p.len).contains(&at))?;
    let temp = std::env::temp_dir().canonicalize().ok()?;
    if !part.path.canonicalize().ok()?.starts_with(temp) {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&part.path)
        .ok()?;
    let mut byte = [0];
    let at = at - part.start;
    platform::read_exact_at(&file, &mut byte, at).ok()?;
    platform::write_all_at(&file, &[byte[0] ^ 0x55], at).ok()?;
    Some(Misread {
        path: part.path.clone(),
        at,
        byte: byte[0],
    })
}

struct Misread {
    path: PathBuf,
    at: u64,
    byte: u8,
}

impl Drop for Misread {
    fn drop(&mut self) {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(&self.path)
            .and_then(|f| platform::write_all_at(&f, &[self.byte], self.at));
    }
}

/// Lets the test suite change one byte of a volume once the archive was
/// opened and checked, as a failing disk, or another program, might:
/// `HATCHZIP_RAR_FLIP=<volume file name>:<offset>[:<header>]`, once per
/// process. With `<header>`, the offset of a RAR 5 header, that header's
/// CRC-32 is written anew, so the header still reads and only says
/// something else. Only in a debug build, never in an extraction that keeps
/// the archive, and only to a volume in the system's temporary folder,
/// where the tests make theirs, so it cannot reach an archive someone
/// keeps anywhere else.
fn flip_after_open(storage: &Storage) {
    if !cfg!(debug_assertions) || storage.protected() {
        return;
    }
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(knob) = std::env::var("HATCHZIP_RAR_FLIP").ok() else {
        return;
    };
    let mut fields = knob.split(':');
    let (Some(name), Some(Ok(at))) = (fields.next(), fields.next().map(str::parse::<usize>)) else {
        return;
    };
    let header = fields.next().and_then(|h| h.parse::<usize>().ok());
    if DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Some(part) = storage
        .parts()
        .iter()
        .find(|p| p.path.file_name().is_some_and(|n| n == name))
    else {
        return;
    };
    let temp = std::env::temp_dir().canonicalize();
    let at_path = part.path.canonicalize();
    if !matches!((&temp, &at_path), (Ok(t), Ok(p)) if p.starts_with(t)) {
        return;
    }
    let Ok(mut bytes) = std::fs::read(&part.path) else {
        return;
    };
    let Some(byte) = bytes.get_mut(at) else {
        return;
    };
    *byte ^= 0x55;
    if let Some(h) = header {
        let Some(mut p) = h.checked_add(4) else {
            return;
        };
        let Ok(size) = vint(&bytes, &mut p) else {
            return;
        };
        let end = usize::try_from(size).ok().and_then(|s| p.checked_add(s));
        let Some(sized) = end.and_then(|end| bytes.get(h + 4..end)) else {
            return;
        };
        let crc = crc32fast::hash(sized).to_le_bytes();
        bytes[h..h + 4].copy_from_slice(&crc);
    }
    // In place where the system lets another handle write while the run
    // holds the volume open; where it does not, as Windows does for the
    // first volume, a changed copy is renamed over it, and so it is with
    // `HATCHZIP_RAR_FLIP_RENAME` set. The tests check that the volume
    // changed; this says why it did not.
    let rename = std::env::var_os("HATCHZIP_RAR_FLIP_RENAME").is_some();
    let in_place = match rename {
        true => Err(io::Error::other("renamed over")),
        false => std::fs::OpenOptions::new()
            .write(true)
            .open(&part.path)
            .and_then(|mut f| io::Write::write_all(&mut f, &bytes)),
    };
    let written = in_place.or_else(|_| {
        let mut copy = part.path.clone().into_os_string();
        copy.push(".flip");
        let copy = PathBuf::from(copy);
        std::fs::write(&copy, &bytes).and_then(|()| std::fs::rename(&copy, &part.path))
    });
    if let Err(e) = written {
        eprintln!(
            "HATCHZIP_RAR_FLIP could not change {}: {e}",
            part.path.display()
        );
    }
}

/// What the decoder thread says about one file: its data, then the end.
enum Msg {
    Data(Vec<u8>),
    End(std::result::Result<(), Ended>),
}

/// How UnRAR failed a file.
struct Ended {
    said: String,
    /// It said the data is damaged (`ERAR_BAD_DATA`), which nothing else
    /// it reports means: a volume it could not open or read has codes of
    /// its own.
    damaged: bool,
}

/// The data of one file as the decoder thread sends it.
struct Chunks {
    rx: Receiver<Msg>,
    buf: Vec<u8>,
    at: usize,
    done: bool,
    /// The decoder reported an error.
    failed: bool,
    /// The size the headers record, and how much came so far. UnRAR checks
    /// no checksum a file does not have, so a file whose data ended early
    /// can end without an error. That is a failed read, never damage: no
    /// checksum says the data is wrong.
    size: u64,
    got: u64,
}

impl Read for Chunks {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.at == self.buf.len() {
            if self.done {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(Msg::Data(d)) => {
                    self.got += d.len() as u64;
                    if self.got > self.size {
                        self.done = true;
                        self.failed = true;
                        return Err(io::Error::other(format!(
                            "UnRAR handed out more of the file than the {} bytes its header \
                             records, so the archive did not read as it did when it was \
                             checked. Nothing was saved as damaged. Check that every volume \
                             is there and can be read, then run the command again",
                            self.size
                        )));
                    }
                    self.buf = d;
                    self.at = 0;
                }
                Ok(Msg::End(Ok(()))) if self.got != self.size => {
                    self.done = true;
                    self.failed = true;
                    return Err(io::Error::other(format!(
                        "UnRAR ended the file after {} of the {} bytes its header records, \
                         without an error, so part of it could not be read. Nothing was saved \
                         as damaged. Check that every volume is there and can be read, then \
                         run the command again",
                        self.got, self.size
                    )));
                }
                Ok(Msg::End(Ok(()))) => {
                    self.done = true;
                    return Ok(0);
                }
                Ok(Msg::End(Err(e))) => {
                    self.done = true;
                    self.failed = true;
                    return Err(match e.damaged {
                        true => io::Error::new(io::ErrorKind::InvalidData, UnitDamaged(e.said)),
                        false => io::Error::other(e.said),
                    });
                }
                Err(_) => {
                    self.done = true;
                    self.failed = true;
                    return Err(io::Error::other("the RAR decoder stopped early"));
                }
            }
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// UnRAR keeps some state in globals, its error code among them, and is not
/// documented as safe on several threads, so only one archive handle is open
/// at a time. A handle lives across calls and threads, which a `MutexGuard`
/// can't, hence a flag.
static BUSY: Mutex<bool> = Mutex::new(false);
static FREED: Condvar = Condvar::new();

struct Turn;

impl Turn {
    fn take() -> Self {
        let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        while *busy {
            busy = FREED.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        *busy = true;
        Turn
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *BUSY.lock().unwrap_or_else(|e| e.into_inner()) = false;
        FREED.notify_one();
    }
}

/// What the callback needs, at an address that stays put for as long as the
/// archive is open.
struct Shared {
    /// Where file data goes while a file is decoded.
    data: Mutex<Option<SyncSender<Msg>>>,
    password: Option<Vec<native::WCHAR>>,
    volumes: Option<Arc<SelectedVolumes>>,
    /// An archive handed over open, whose volumes UnRAR asks for by
    /// [`held_name`] and gets as descriptors.
    held: Option<Arc<Storage>>,
}

/// The callback message the patched UnRAR asks for a volume handed over
/// open with (`vendor/unrar-ng-sys/HATCHZIP.md`), and the prefix of the
/// names it asks it for; as in its `dll.hpp`. Defined here rather than taken
/// from the bindings, so the core also builds against the published
/// `unrar-ng-sys`, as `cargo install` does: that UnRAR never sends the
/// message, so a held RAR fails to open there, before anything is touched.
const UCM_OPENHELDW: c_uint = 200;
const RAR_HELD_PREFIX: &str = "\u{1}held\u{1}/";

/// The name UnRAR is given for volume `v`. A volume of an archive handed
/// over open has no path, so it gets a name UnRAR hands back through the
/// callback (`UCM_OPENHELDW`, vendor/unrar-ng-sys/HATCHZIP.md): the
/// reserved prefix and the volume's file name, from which UnRAR names the
/// volumes after it as it would a path.
fn held_name(storage: &Storage, v: usize) -> Result<PathBuf> {
    let part = &storage.parts()[v];
    if !storage.is_held() {
        return Ok(part.path.clone());
    }
    let name = part
        .path
        .file_name()
        .context("RAR volume has no file name")?;
    let mut held = OsString::from(RAR_HELD_PREFIX);
    held.push(name);
    Ok(PathBuf::from(held))
}

/// The descriptor of the volume UnRAR named `name`, for `UCM_OPENHELDW`:
/// one of the archive handed over open, by its file name, or -1 for a name
/// no volume has, or one emptied and deleted already, as a missing file is.
/// UnRAR may spell a later volume's extension in another case than the
/// folder does (`.R00` after `.RAR`), so case is the last resort.
fn held_descriptor(storage: &Storage, name: &str) -> c_int {
    let Some(name) = name.strip_prefix(RAR_HELD_PREFIX) else {
        return -1;
    };
    let parts = storage.parts();
    fn named(p: &Part) -> Option<&str> {
        p.path.file_name().and_then(|n| n.to_str())
    }
    let v = parts
        .iter()
        .position(|p| named(p) == Some(name))
        .or_else(|| {
            parts
                .iter()
                .position(|p| named(p).is_some_and(|n| n.eq_ignore_ascii_case(name)))
        });
    match v.and_then(|v| storage.held_volume(v)) {
        Some(Ok(file)) => platform::rar_descriptor(file),
        _ => -1,
    }
}

struct SelectedVolume {
    path: PathBuf,
    wide: Vec<native::WCHAR>,
}

struct SelectedVolumes(HashMap<OsString, SelectedVolume>);

impl SelectedVolumes {
    fn new(parts: &[Part]) -> Result<Self> {
        let mut volumes = HashMap::with_capacity(parts.len());
        for part in parts {
            let text = part.path.to_str().with_context(|| {
                format!("UnRAR could not represent the path {}", part.path.display())
            })?;
            let wide = wide(text);
            if wide.len() >= NAME_ROOM {
                bail!("{} is too long for UnRAR", part.path.display());
            }
            let name = part
                .path
                .file_name()
                .context("RAR volume has no file name")?;
            volumes.insert(
                name.to_os_string(),
                SelectedVolume {
                    path: part.path.clone(),
                    wide,
                },
            );
        }
        Ok(Self(volumes))
    }

    /// UnRAR reports the full path after opening a volume. In a different
    /// folder it can find a same-named file before asking for a path.
    fn change(&self, name: &Path, action: native::LPARAM, dst: *mut native::WCHAR) -> c_int {
        let Some(file_name) = name.file_name() else {
            return -1;
        };
        let volume = self.0.get(file_name).or_else(|| {
            let ask = file_name.to_str()?;
            self.0
                .iter()
                .find(|(k, _)| k.to_str().is_some_and(|k| k.eq_ignore_ascii_case(ask)))
                .map(|(_, v)| v)
        });
        let Some(volume) = volume else {
            return -1;
        };
        if action == native::RAR_VOL_NOTIFY {
            return if crate::fsutil::same_path(name, &volume.path) {
                1
            } else {
                -1
            };
        }
        if action != native::RAR_VOL_ASK {
            return -1;
        }
        // SAFETY: UnRAR provides a writable NAME_ROOM-wide buffer for ASK.
        // Every selected path is shorter than that and independent of dst.
        unsafe {
            std::ptr::copy_nonoverlapping(volume.wide.as_ptr(), dst, volume.wide.len());
            *dst.add(volume.wide.len()) = 0;
        }
        1
    }
}

/// One open UnRAR handle, walking the set forward.
struct Session {
    handle: *const native::Handle,
    shared: Box<Shared>,
    header: Box<native::HeaderDataEx>,
    /// UnRAR's `FileNameW` holds 1023 characters; this takes any name.
    name: Vec<native::WCHAR>,
    /// Where UnRAR writes a link's target, which it otherwise leaves out.
    redir: Vec<native::WCHAR>,
    /// The index in `Rar::files` of the file the next header read belongs
    /// to.
    next: usize,
    /// `None` for one opened while another waits between two files, which
    /// has the turn for both: see [`Session::beside`].
    _turn: Option<Turn>,
}

// SAFETY: the handle is only used by one thread at a time, through `&mut`,
// and UnRAR ties no state to the thread that opened it.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { native::RARCloseArchive(self.handle) };
    }
}

impl Session {
    /// Opens the set at volume `volume`.
    fn open(
        storage: &Arc<Storage>,
        volume: usize,
        mode: c_uint,
        password: Option<&str>,
        next: usize,
        volumes: Option<&Arc<SelectedVolumes>>,
    ) -> Result<Self> {
        let turn = Some(Turn::take());
        Self::open_in(turn, storage, volume, mode, password, next, volumes)
    }

    fn open_in(
        turn: Option<Turn>,
        storage: &Arc<Storage>,
        volume: usize,
        mode: c_uint,
        password: Option<&str>,
        next: usize,
        volumes: Option<&Arc<SelectedVolumes>>,
    ) -> Result<Self> {
        let path = &held_name(storage, volume)?;
        let name = platform::RarName::new(path).context("the volume's name")?;
        let shared = Box::new(Shared {
            data: Mutex::new(None),
            password: password.map(wide),
            volumes: volumes.cloned(),
            held: storage.is_held().then(|| storage.clone()),
        });
        let mut open = name.open_data(mode);
        open.callback = Some(callback);
        open.user_data = &*shared as *const Shared as native::LPARAM;
        let handle = unsafe { native::RAROpenArchiveEx(&open) };
        let result = open.open_result;
        if handle.is_null() || result != 0 {
            if !handle.is_null() {
                unsafe { native::RARCloseArchive(handle) };
            }
            return Err(failure(result as c_int, false)).with_context(|| {
                format!(
                    "UnRAR could not open {}",
                    storage.parts()[volume].path.display()
                )
            });
        }
        Ok(Self {
            handle,
            shared,
            header: Box::default(),
            name: vec![0; NAME_ROOM],
            redir: vec![0; NAME_ROOM],
            next,
            _turn: turn,
        })
    }

    fn read_header(&mut self) -> c_int {
        let h = &mut *self.header;
        h.comment_buffer = std::ptr::null_mut();
        h.comment_buffer_size = 0;
        self.redir[0] = 0;
        h.redir_name = self.redir.as_mut_ptr();
        h.redir_name_size = self.redir.len() as c_uint;
        h.file_name_ex = self.name.as_mut_ptr();
        h.file_name_ex_size = self.name.len() as c_uint;
        // UnRAR writes the header, so the pointer comes from a unique borrow
        // even though the binding declares it const.
        unsafe { native::RARReadHeaderEx(self.handle, std::ptr::addr_of_mut!(*h).cast_const()) }
    }

    fn entry_name(&self) -> String {
        wide_to_string(&self.name)
    }

    fn process(&mut self, op: c_int) -> c_int {
        unsafe { native::RARProcessFileW(self.handle, op, std::ptr::null(), std::ptr::null()) }
    }

    fn skip(&mut self) -> Result<()> {
        match self.process(native::RAR_SKIP) {
            native::ERAR_SUCCESS => Ok(()),
            s => Err(failure(s, false)).context("reading past a file"),
        }
    }

    /// Reads headers up to the one of `files[index]`, checking the name of
    /// every file on the way, and leaves that header current.
    fn seek(&mut self, index: usize, files: &[File]) -> Result<()> {
        loop {
            let status = self.read_header();
            if status == native::ERAR_END_ARCHIVE {
                bail!("the archive ends before '{}'", files[index].name);
            }
            if status != native::ERAR_SUCCESS {
                return Err(failure(status, false)).context("reading the headers");
            }
            // The rest of a file that began in an earlier volume.
            let flags = self.header.flags;
            if flags & native::RHDF_SPLITBEFORE != 0 {
                self.skip()?;
                continue;
            }
            let name = self.entry_name();
            let Some(f) = files.get(self.next) else {
                bail!("the archive changed while it was being read: found '{name}'");
            };
            if !f.same_name(&name) {
                bail!(
                    "the archive changed while it was being read: expected '{}', found '{name}'",
                    f.name
                );
            }
            if !f.same_header(&self.header) {
                bail!(
                    "the archive changed while it was being read: the header of '{}' is not what \
                     it was",
                    f.name
                );
            }
            if self.next == index {
                return Ok(());
            }
            self.skip()?;
            self.next += 1;
        }
    }

    /// Decodes `files[index]` and sends its data, then the outcome.
    fn decode(&mut self, index: usize, fmt: &Rar, tx: SyncSender<Msg>) -> Result<()> {
        let (files, rar4) = (&fmt.files, fmt.rar4);
        let result = self.seek(index, files).and_then(|()| {
            *self.shared.data.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
            let status = self.process(native::RAR_TEST);
            *self.shared.data.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.next += 1;
            match status {
                native::ERAR_SUCCESS => Ok(()),
                // RAR 4 has no password check value: a wrong password shows
                // as data that fails its checksum.
                native::ERAR_BAD_DATA if rar4 && files[index].encrypted => {
                    Err(WrongPassword.into())
                }
                native::ERAR_BAD_DATA
                    if !(files[index].encrypted && files[index].check.is_none()) =>
                {
                    match fmt.file_holds(index) {
                        true => Err(BadData.into()),
                        false => Err(anyhow!(
                            "{} (UnRAR error {}), and part of the file could not be read from \
                             its volumes: one is no longer where it was, is shorter, failed a \
                             read, or holds other headers than it did when the archive was \
                             opened. So this says nothing about the file, and nothing was saved \
                             as damaged. Check that every volume is there and can be read, then \
                             run the command again",
                            describe(native::ERAR_BAD_DATA),
                            native::ERAR_BAD_DATA
                        )),
                    }
                }
                s => Err(failure(
                    s,
                    files[index].encrypted && files[index].check.is_none(),
                )),
            }
        });
        let said = result.as_ref().map(|_| ()).map_err(|e| Ended {
            said: format!("{e:#}"),
            damaged: e.chain().any(|c| c.is::<BadData>()),
        });
        // If the reader is gone it stopped on its own error, which it reports.
        let _ = tx.send(Msg::End(said));
        result.with_context(|| format!("decoding '{}'", files[index].name))
    }
}

extern "C" fn callback(
    msg: c_uint,
    user: native::LPARAM,
    p1: native::LPARAM,
    p2: native::LPARAM,
) -> c_int {
    // SAFETY: `user` is the address of the `Shared` its session keeps alive
    // for as long as the archive is open.
    let shared = unsafe { &*(user as *const Shared) };
    match msg {
        native::UCM_PROCESSDATA => {
            let sender = shared.data.lock().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = sender.as_ref() else {
                return 1;
            };
            // A slice may not be made from a null pointer, even an empty one,
            // and an empty chunk carries nothing to pass on.
            if p1 == 0 || p2 <= 0 {
                return 1;
            }
            // SAFETY: UnRAR passes its own output buffer and the number of
            // bytes in it, valid until this callback returns.
            let data = unsafe { std::slice::from_raw_parts(p1 as *const u8, p2 as usize) };
            match tx.send(Msg::Data(data.to_vec())) {
                Ok(()) => 1,
                // The reader is gone: stop.
                Err(_) => -1,
            }
        }
        native::UCM_CHANGEVOLUMEW if shared.volumes.is_some() && p1 != 0 => {
            let dst = p1 as *mut native::WCHAR;
            let mut len = 0;
            // SAFETY: Both ASK and NOTIFY provide a terminated wide string.
            // NOTIFY need not allocate NAME_ROOM, so stop at the terminator.
            while len < NAME_ROOM && unsafe { *dst.add(len) } != 0 {
                len += 1;
            }
            if len == NAME_ROOM {
                return -1;
            }
            let name = unsafe { std::slice::from_raw_parts(dst, len) };
            let text = platform::decode_rar_path(name);
            match (text, shared.volumes.as_ref()) {
                (Some(text), Some(volumes)) => volumes.change(Path::new(&text), p2, dst),
                _ => -1,
            }
        }
        // Ordinary sibling discovery has no alternate location to offer.
        native::UCM_CHANGEVOLUME | native::UCM_CHANGEVOLUMEW => {
            if p2 == native::RAR_VOL_NOTIFY {
                1
            } else {
                -1
            }
        }
        // Wide only: UnRAR asks for that first, and it carries any
        // character on every system.
        native::UCM_NEEDPASSWORDW => match &shared.password {
            Some(pw) => {
                let room = usize::try_from(p2).unwrap_or(0);
                if room == 0 {
                    return -1;
                }
                let n = pw.len().min(room - 1);
                let dst = p1 as *mut native::WCHAR;
                unsafe {
                    std::ptr::copy_nonoverlapping(pw.as_ptr(), dst, n);
                    *dst.add(n) = 0;
                }
                1
            }
            None => -1,
        },
        native::UCM_NEEDPASSWORD => -1,
        UCM_OPENHELDW => {
            let Some(storage) = shared.held.as_ref() else {
                return 0;
            };
            if p1 == 0 || p2 == 0 {
                return 0;
            }
            let src = p1 as *const native::WCHAR;
            let mut len = 0;
            // SAFETY: UnRAR passes its own terminated wide name.
            while len < NAME_ROOM && unsafe { *src.add(len) } != 0 {
                len += 1;
            }
            let name = unsafe { std::slice::from_raw_parts(src, len) };
            let fd = match platform::decode_rar_path(name) {
                Some(name) if len < NAME_ROOM => held_descriptor(storage, &name),
                _ => -1,
            };
            // SAFETY: P2 is the address of UnRAR's int for the descriptor.
            unsafe { *(p2 as *mut c_int) = fd };
            1
        }
        // Includes UCM_LARGEDICT: such files are refused when the archive
        // is opened, and a 0 here refuses any other.
        _ => 0,
    }
}

fn wide(s: &str) -> Vec<native::WCHAR> {
    if std::mem::size_of::<native::WCHAR>() == 2 {
        s.encode_utf16().map(|u| u as native::WCHAR).collect()
    } else {
        s.chars().map(|c| c as native::WCHAR).collect()
    }
}

// `WCHAR` is `u32` on ARM Android, where the casts are no-ops.
#[allow(clippy::unnecessary_cast)]
fn wide_to_string(w: &[native::WCHAR]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    if std::mem::size_of::<native::WCHAR>() == 2 {
        let units: Vec<u16> = w[..end].iter().map(|&c| c as u32 as u16).collect();
        String::from_utf16_lossy(&units)
    } else {
        w[..end]
            .iter()
            .map(|&c| char::from_u32(c as u32).unwrap_or('\u{FFFD}'))
            .collect()
    }
}

fn describe(code: c_int) -> &'static str {
    match code {
        native::ERAR_BAD_DATA => "the data is damaged or fails its checksum",
        native::ERAR_BAD_ARCHIVE => "the archive is damaged",
        native::ERAR_UNKNOWN_FORMAT => "the archive uses a format UnRAR does not know",
        native::ERAR_EOPEN => "a volume could not be opened",
        native::ERAR_EREAD => "a read failed",
        native::ERAR_NO_MEMORY => "not enough memory",
        native::ERAR_MISSING_PASSWORD => "a password is required",
        native::ERAR_BAD_PASSWORD => "incorrect password",
        native::ERAR_EREFERENCE => "a file refers to one that is not in the archive",
        native::ERAR_LARGE_DICT => "the dictionary is larger than 4 GB",
        _ => "an unknown error",
    }
}

/// `encrypted` is a file whose password nothing but its data can prove.
fn failure(code: c_int, encrypted: bool) -> anyhow::Error {
    match code {
        native::ERAR_MISSING_PASSWORD => PasswordNeeded.into(),
        native::ERAR_BAD_PASSWORD => WrongPassword.into(),
        native::ERAR_BAD_DATA if encrypted => {
            anyhow!("the data is damaged or fails its checksum, or the password is incorrect")
        }
        c => anyhow!("{} (UnRAR error {c})", describe(c)),
    }
}

/// Whether every volume `f` spans is still a file at its place, and every
/// byte of `f`'s pieces in it reads. UnRAR built as a library is silent: a
/// read the system fails is ignored, the data ends there, and the file
/// then fails its checksum as `ERAR_BAD_DATA`, just as damage does. So does
/// a volume that is gone or replaced, by a folder for one, once UnRAR has
/// opened the next volume itself. Neither says anything about the file, so
/// its pieces are read here once more, outside UnRAR, before its failure
/// is taken for damage.
///
/// An archive handed over open (`storage`) is read through its descriptors.
/// Those are shared with UnRAR, which reads them from where it left them,
/// so these reads go by offset and leave that place alone.
fn volumes_read(f: &File, parts: &[Part], storage: Option<&Storage>) -> bool {
    let Some(parts) = parts.get(f.first..=f.last) else {
        return false;
    };
    let mut buf = vec![0; 1 << 20];
    parts.iter().enumerate().all(|(i, p)| {
        let held = storage.and_then(|s| s.held_volume(f.first + i));
        let Ok(file) = held.unwrap_or_else(|| std::fs::File::open(&p.path)) else {
            return false;
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return false;
        }
        let end = p.start + p.len;
        f.pieces
            .iter()
            .filter(|(at, _)| (p.start..end).contains(at))
            .all(|&(at, len)| {
                let mut from = at - p.start;
                let mut left = len;
                while left > 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    if platform::read_exact_at(&file, &mut buf[..n], from).is_err() {
                        return false;
                    }
                    from += n as u64;
                    left -= n as u64;
                }
                true
            })
    })
}

/// UnRAR said a file's data is damaged or fails its checksum while it
/// decoded it, with a password its headers proved if it is encrypted, and
/// every volume the file spans still in place ([`volumes_read`]). Never
/// for a header it could not read on the way to the file.
#[derive(Debug)]
struct BadData;

impl std::fmt::Display for BadData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (UnRAR error {})",
            describe(native::ERAR_BAD_DATA),
            native::ERAR_BAD_DATA
        )
    }
}

impl std::error::Error for BadData {}

/// Lists the set with UnRAR, continuations skipped, and checks that it reads
/// every file the way HatchZip does. Extraction finds each file by the name
/// UnRAR reports, and frees the archive by HatchZip's reading of the
/// headers. A file UnRAR reads differently, such as a legacy name in a code
/// page, would only be noticed halfway through, after volumes are gone.
fn check_with_unrar(
    storage: &Arc<Storage>,
    files: &[File],
    password: Option<&str>,
    volumes: Option<&Arc<SelectedVolumes>>,
    start: Option<&solid::Start>,
) -> Result<()> {
    // Only encrypted file names need the password here.
    let volume = start.map_or(0, |s| s.volume);
    let mut session = Session::open(storage, volume, native::RAR_OM_LIST, password, 0, volumes)?;
    if let Some(start) = start {
        session.begin(start)?;
    }
    for (i, f) in files.iter().enumerate() {
        if i > 0 {
            session.skip().context("UnRAR could not list the set")?;
        }
        let theirs = match session.read_header() {
            native::ERAR_SUCCESS => Some(session.entry_name()),
            native::ERAR_END_ARCHIVE => None,
            status => return Err(failure(status, false)).context("UnRAR could not list the set"),
        };
        if !theirs.as_ref().is_some_and(|n| f.same_name(n)) {
            bail!(
                "UnRAR reads the name of '{}' differently ({}), so it cannot be extracted \
                 reliably. The archive was not modified",
                f.name,
                theirs.map_or("missing".to_string(), |n| format!("'{n}'"))
            );
        }
        if !f.same_header(&session.header) || !f.same_redirect(&session) {
            bail!(
                "UnRAR reads the header of '{}' differently, so it cannot be extracted reliably. \
                 The archive was not modified",
                f.name
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{Fault, read_fault};

    /// Only a fresh run says nothing was modified; a resumed one says what
    /// lets it go on.
    #[test]
    fn a_resumed_run_does_not_claim_a_cut_or_mixed_volume_untouched() {
        let path = Path::new("set.part3.rar");
        let why = Mismatch(2, "this is volume 2 of its set, found in position 3".into());
        for resuming in [false, true] {
            let cut = cut_short(path, resuming);
            let other = another_set(path, &why, resuming);
            assert!(cut.starts_with("set.part3.rar is cut short"), "{cut}");
            assert!(
                other.starts_with("set.part3.rar belongs to another set (this is volume 2"),
                "{other}"
            );
            for e in [&cut, &other] {
                assert_eq!(e.contains("Nothing was modified"), !resuming, "{e}");
                assert_eq!(e.contains("run the same command again"), resuming, "{e}");
            }
        }
    }

    /// What a sink reads from the decoder thread once the decoder ended a
    /// file with `e`.
    fn read_after(e: anyhow::Error) -> io::Error {
        let (tx, rx) = sync_channel(2);
        let ended = Ended {
            said: format!("{e:#}"),
            damaged: e.chain().any(|c| c.is::<BadData>()),
        };
        tx.send(Msg::Data(vec![7; 3])).unwrap();
        tx.send(Msg::End(Err(ended))).unwrap();
        let mut data = Chunks {
            rx,
            buf: Vec::new(),
            at: 0,
            done: false,
            failed: false,
            size: 3,
            got: 0,
        };
        let mut got = [0; 8];
        assert_eq!(
            data.read(&mut got).unwrap(),
            3,
            "the data before the failure"
        );
        data.read(&mut got).unwrap_err()
    }

    /// Only data UnRAR calls damaged while it decodes a file is damage. A
    /// volume it could not open or read, memory it could not get, a header
    /// it could not read on the way to the file (the same code, from
    /// `RARReadHeaderEx`) or anything else stops the run as the error it
    /// is, with nothing saved as damaged and nothing cut.
    #[test]
    fn only_unrars_bad_data_code_is_damage() {
        let proof = Proof { end: true };
        let e = read_after(BadData.into());
        assert_eq!(read_fault(&e, proof), Some(Fault::UnitChecksum), "{e}");
        for code in [
            native::ERAR_BAD_DATA,
            native::ERAR_EREAD,
            native::ERAR_EOPEN,
            native::ERAR_BAD_ARCHIVE,
            native::ERAR_NO_MEMORY,
            native::ERAR_UNKNOWN_FORMAT,
            native::ERAR_ECREATE,
            native::ERAR_ECLOSE,
            native::ERAR_EWRITE,
            native::ERAR_SMALL_BUF,
            native::ERAR_EREFERENCE,
            native::ERAR_LARGE_DICT,
            native::ERAR_UNKNOWN,
        ] {
            for encrypted in [false, true] {
                let e = read_after(failure(code, encrypted));
                assert_eq!(read_fault(&e, proof), None, "UnRAR error {code}: {e}");
            }
        }
    }

    fn piece(volume: usize, data: u64, before: bool, after: bool, crc: Option<u32>) -> Header {
        Header {
            volume,
            start: data - 10,
            data,
            packed: 5,
            name: "a".into(),
            rar5: true,
            dir: false,
            size: 10,
            before,
            after,
            encrypted: false,
            check: None,
            link: false,
            redirect: None,
            solid: false,
            stored: true,
            crc,
            dict: 0,
            known: true,
            rar7: false,
            blake2: false,
            mode: None,
            mtime: None,
            raw: Vec::new(),
        }
    }

    /// A file is only as checked as its least checked header: one piece
    /// without a CRC-32 and UnRAR checks nothing there.
    #[test]
    fn every_piece_must_record_a_crc() {
        let both = [
            piece(0, 20, false, true, Some(1)),
            piece(1, 120, true, false, Some(1)),
        ];
        assert!(files(&both, false).unwrap()[0].crc_each);
        for missing in [0, 1] {
            let mut headers = [
                piece(0, 20, false, true, Some(1)),
                piece(1, 120, true, false, Some(1)),
            ];
            headers[missing].crc = None;
            let file = files(&headers, false).unwrap().remove(0);
            assert!(!file.crc_each && !file.summed, "piece {missing}");
            // A BLAKE2sp hash is a checksum too, only not a CRC-32.
            headers[missing].blake2 = true;
            let file = files(&headers, false).unwrap().remove(0);
            assert!(!file.crc_each && file.summed, "piece {missing}");
        }
    }

    fn spanning(first: usize, last: usize, pieces: Vec<(u64, u64)>) -> File {
        File {
            first,
            last,
            start: pieces[0].0,
            pieces,
            name: "a".into(),
            rar5: true,
            dir: false,
            size: 0,
            encrypted: false,
            check: None,
            link: false,
            redirect: None,
            solid: false,
            stored: true,
            crc: None,
            crc_each: false,
            summed: false,
            dict: 0,
            known: true,
            rar7: false,
            mode: None,
            mtime: None,
        }
    }

    /// Each refusal names a tool that extracts the archive, and only a
    /// fresh run says the archive was not modified.
    #[test]
    fn unsupported_files_name_a_tool_and_whether_anything_was_touched() {
        let hard_link = File {
            link: true,
            ..spanning(0, 0, vec![(0, 1)])
        };
        let new_version = File {
            known: false,
            ..spanning(0, 0, vec![(0, 1)])
        };
        let huge = File {
            dict: 8 << 30,
            ..spanning(0, 0, vec![(0, 1)])
        };
        for (f, tool) in [
            (hard_link, "WinRAR or unrar can extract"),
            (new_version, "the latest WinRAR or unrar can extract"),
            (
                huge,
                "WinRAR 7 or unrar 7, on a computer with that much memory, can extract",
            ),
        ] {
            let files = [f];
            let fresh = format!("{:#}", refuse_unsupported(&files, false).unwrap_err());
            assert!(fresh.contains("The archive was not modified"), "{fresh}");
            assert!(fresh.contains(&format!("{tool} it")), "{fresh}");

            let resumed = format!("{:#}", refuse_unsupported(&files, true).unwrap_err());
            assert!(!resumed.contains("not modified"), "{resumed}");
            assert!(
                resumed.contains("Run `hatchzip restore` on it"),
                "{resumed}"
            );
            assert!(
                resumed.contains(&format!("{tool} what is left")),
                "{resumed}"
            );
        }
        let e = unknown_encryption().to_string();
        assert!(
            e.contains("the latest WinRAR or unrar can extract it"),
            "{e}"
        );
    }

    /// RAR 5 redirection records: Unix and Windows links are symbolic
    /// links, a Windows target with `/`; a Windows link to an absolute path
    /// and everything else stays refused.
    #[test]
    fn rar5_redirections_become_symlinks_only_for_types_1_and_2() {
        let record = |kind: u8, name: &str| {
            let mut r = vec![kind, 0, name.len() as u8];
            r.extend_from_slice(name.as_bytes());
            redirect5(&r).unwrap()
        };
        let link = |kind: u8, name: &str| {
            let mut f = spanning(0, 0, vec![(0, 0)]);
            f.link = true;
            f.redirect = record(kind, name);
            f.symlink()
        };
        let named = |t: &str| Some(Symlink::Named(t.into()));
        assert_eq!(link(1, "../a.txt"), named("../a.txt"));
        assert_eq!(link(1, "a\\b"), named("a\\b"));
        assert_eq!(link(2, "sub\\b.txt"), named("sub/b.txt"));
        assert_eq!(link(2, "\\??\\C:\\x"), None);
        assert_eq!(link(2, "/??/C:/x"), None);
        for kind in [3, 4, 5, 9] {
            assert_eq!(link(kind, "a.txt"), None, "type {kind}");
        }
        assert_eq!(record(1, ""), None);
        assert!(redirect5(&[1, 0, 5, b'a']).is_err());
        let mut no_record = spanning(0, 0, vec![(0, 0)]);
        no_record.link = true;
        assert_eq!(no_record.symlink(), None);
    }

    /// A volume of a file that is gone, a folder or shorter than the
    /// file's piece in it makes a checksum failure say nothing about the
    /// file.
    #[test]
    fn a_missing_or_replaced_volume_is_never_damage() {
        let dir = tempfile::tempdir().unwrap();
        let part = |i: usize, start: u64, len: u64| {
            let path = dir.path().join(format!("set.part{}.rar", i + 1));
            std::fs::write(&path, vec![0; len as usize]).unwrap();
            Part { path, start, len }
        };
        let parts = vec![part(0, 0, 100), part(1, 100, 100), part(2, 200, 100)];
        let f = spanning(0, 1, vec![(60, 40), (120, 50)]);
        assert!(volumes_read(&f, &parts, None));
        // A volume the file does not span may be gone already.
        std::fs::remove_file(&parts[2].path).unwrap();
        assert!(volumes_read(&f, &parts, None));
        std::fs::write(&parts[1].path, vec![0; 60]).unwrap();
        assert!(!volumes_read(&f, &parts, None), "shorter than its piece");
        std::fs::remove_file(&parts[1].path).unwrap();
        assert!(!volumes_read(&f, &parts, None), "gone");
        std::fs::create_dir(&parts[1].path).unwrap();
        assert!(!volumes_read(&f, &parts, None), "a folder in its place");
    }

    /// A check value made by RAR 6.24 for the password "secret", copied from
    /// the encryption record of `crates/cli/tests/fixtures/rar/rar5-pw`.
    #[test]
    fn the_rar5_check_value_tells_right_from_wrong() {
        let record = fixture_record();
        let check = crypt5(&record)
            .unwrap()
            .expect("the fixture has a check value");
        assert!(check.matches("secret"));
        assert!(!check.matches("Secret"));
        assert!(!check.matches(""));
    }

    fn fixture_record() -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../cli/tests/fixtures/rar/rar5-pw/set.part1.rar");
        let bytes = std::fs::read(path).unwrap();
        // Find the first file header and return its encryption record.
        let mut pos = 8usize;
        loop {
            let mut at = pos + 4;
            let size = vint(&bytes, &mut at).unwrap() as usize;
            let body = &bytes[at..at + size];
            let mut p = 0;
            let kind = vint(body, &mut p).unwrap();
            let flags = vint(body, &mut p).unwrap();
            let extra = if flags & 1 != 0 {
                vint(body, &mut p).unwrap() as usize
            } else {
                0
            };
            let data = if flags & 2 != 0 {
                vint(body, &mut p).unwrap() as usize
            } else {
                0
            };
            if kind == 2 && extra > 0 {
                let ex = &body[body.len() - extra..];
                let mut e = 0;
                while e < ex.len() {
                    let len = vint(ex, &mut e).unwrap() as usize;
                    let end = e + len;
                    let k = vint(ex, &mut e).unwrap();
                    if k == 1 {
                        return ex[e..end].to_vec();
                    }
                    e = end;
                }
            }
            pos = at + size + data;
        }
    }

    #[test]
    fn rar5_names_keep_backslashes_as_part_of_the_name() {
        assert_eq!(
            clean_name("game/back\\slash.txt", true),
            "game/back_slash.txt"
        );
        assert_eq!(clean_name("game\\file.txt", false), "game\\file.txt");
    }

    /// An extra record whose type runs past the record's own length is
    /// damage, not a panic.
    #[test]
    fn an_extra_records_type_must_end_inside_it() {
        // Length 0, then a type byte that belongs to no record.
        assert!(crypt_record5(&[0x00, 0x01]).is_err());
        assert!(crypt_record5(&[0x00, 0x05]).is_err());
    }

    #[test]
    fn rar4_unicode_names_decode_as_unrar_reads_them() {
        // Written by RAR 6.24 for Linux: the plain form is UTF-8.
        let mut raw = "game\\naïve résumé\\日本語.txt".as_bytes().to_vec();
        raw.extend([0, 0x65, 0xC0, 0x05, 0xEF, b'v', b'e', 0, b' ', b'r', 0xE9]);
        raw.extend([b's', 0, b'u', b'm', 0xE9, b'\\', 0x68, 0xE5, 0x2C, 0x67]);
        raw.extend([0x9E, 0x8A, b'.', 0, b't', b'x', b't']);
        assert_eq!(decode_name(&raw), "game\\naïve résumé\\日本語.txt");
        // One character given by itself, then a run copied from the plain
        // form at the run's own position, not from where it starts.
        assert_eq!(decode_name(b"?abcd\0\x00\x30\xE9\x02"), "éabcd");
    }

    #[test]
    fn passwords_are_cut_where_unrar_cuts_them() {
        let long = "p".repeat(300);
        assert_eq!(rar_password(&long).len(), MAX_PASSWORD - 1);
        assert_eq!(rar_password("short"), "short");
    }
}
