//! A small ZIP writer: stored and deflate entries, ZIP64 where a size, an
//! offset or the entry count needs it.
//!
//! It is HatchZip's own rather than `zip::ZipWriter` because a pack that
//! removes its sources (`remove.rs`) has to write entries at offsets it
//! controls, cut back to a committed length after a crash and write the
//! central directory from a journal at the end.
//!
//! Sizes are patched into each local header once the entry is written, so
//! no entry has a data descriptor: a reader that walks local headers, and
//! in-place extraction, which frees the archive from its end, both find
//! every size where they look first.
//!
//! With a password, every file's data is encrypted as WinZip AES-256 (AE-2,
//! see `aes.rs`). Folders and links are not: like every name in a ZIP,
//! their names and a link's target stay readable.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::aes::{self, Encrypt, Password};

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const END64: u32 = 0x0606_4b50;
const LOCATOR64: u32 = 0x0706_4b50;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// The name is UTF-8. Nothing else is set: sizes are known before the next
/// entry starts, so bit 3 (data descriptor) stays clear.
pub(super) const FLAGS: u16 = 1 << 11;
/// With zero compressed bytes a completed entry always has CRC zero.
/// patch_local replaces this provisional value along with the sizes.
pub(super) const WRITING: u32 = u32::from_le_bytes(*b"HZwp");
/// Made on Unix (3), spec 6.3, so readers take the mode from the upper half
/// of the external attributes whatever system the archive was made on.
const MADE_BY: u16 = (3 << 8) | 63;

const ZIP64_TAG: u16 = 0x0001;
const TIME_TAG: u16 = 0x5455;
const NTFS_TAG: u16 = 0x000A;

const U32_MAX: u64 = 0xFFFF_FFFF;
const U16_MAX: u64 = 0xFFFF;

/// The fixed part of a local header and of a central record.
pub const LOCAL_FIXED: u64 = 30;
pub const CENTRAL_FIXED: u64 = 46;
/// The ZIP64 end record and locator plus the classic end record.
pub const END_RECORDS: u64 = 56 + 20 + 22;
/// The most extra data a header gets: ZIP64 sizes and offset, and the
/// larger of the two time fields, the NTFS one.
pub const EXTRA_MAX: u64 = 4 + 24 + 36;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Store,
    /// Deflate at this level, 1 to 9.
    Deflate(u32),
}

/// What an entry records besides its data.
pub struct Meta<'a> {
    /// The path inside the archive, `/` between components, no leading `/`.
    /// A folder's ends in `/`.
    pub name: &'a str,
    /// Unix mode, file type bits included.
    pub mode: u32,
    pub mtime: Option<SystemTime>,
}

/// An entry already written, as its central record will describe it.
pub(super) struct Record {
    name: Vec<u8>,
    pub(super) method: u16,
    dos_time: u16,
    dos_date: u16,
    unix_time: Option<u32>,
    /// The time as Windows counts it, for times the extended timestamp
    /// can't hold.
    ntfs_time: Option<u64>,
    pub(super) crc: u32,
    pub(super) compressed: u64,
    pub(super) size: u64,
    pub(super) offset: u64,
    external: u32,
    /// The local header carries a ZIP64 extra field with both sizes.
    pub(super) zip64_sizes: bool,
    /// The data is encrypted (AE-2): the headers name method 99 and carry
    /// `method` in the AES extra field, and the CRC is zero.
    pub(super) aes: bool,
}

/// What a journal keeps of an entry a run before this one wrote: enough to
/// write its central record again.
pub(super) struct Known<'a> {
    pub meta: Meta<'a>,
    pub method: u16,
    pub crc: u32,
    pub compressed: u64,
    pub size: u64,
    pub offset: u64,
    pub zip64_sizes: bool,
    pub aes: bool,
}

impl Record {
    pub(super) fn known(k: &Known) -> Self {
        let (dos_time, dos_date) = dos_time(k.meta.mtime);
        Self {
            name: k.meta.name.as_bytes().to_vec(),
            method: k.method,
            dos_time,
            dos_date,
            unix_time: unix_time(k.meta.mtime),
            ntfs_time: ntfs_time(k.meta.mtime),
            crc: k.crc,
            compressed: k.compressed,
            size: k.size,
            offset: k.offset,
            external: k.meta.mode << 16,
            zip64_sizes: k.zip64_sizes,
            aes: k.aes,
        }
    }
}

/// The most a raw deflate stream of `size` bytes can take at `level`.
/// Levels 2 to 9 stay within zlib's `deflateBound`, plus a little slack.
/// Level 1 is zlib-rs's `deflate_quick`, which writes fixed-code blocks
/// and grows incompressible data by up to 9 bits a byte where zlib's
/// bound allows less than 0.03%: 33,554,432 bytes of noise came out as
/// 35,389,397 there. Its bound is zlib-ng's `DEFLATE_QUICK_OVERHEAD` (an
/// eighth) on top of zlib's.
pub fn deflate_bound(size: u64, level: u32) -> u64 {
    let zlib = size + (size >> 12) + (size >> 14) + (size >> 25) + 7 + 16;
    if level <= 1 {
        zlib + (size >> 3) + 64
    } else {
        zlib
    }
}

/// Upper bound including both headers and the temporary deflate stream
/// that may be replaced by a stored copy.
pub(crate) fn entry_bound(name: usize, size: u64, method: Method, encrypted: bool) -> u64 {
    let data = match method {
        Method::Store => size,
        Method::Deflate(level) => deflate_bound(size, level),
    };
    let protection = if encrypted {
        aes::OVERHEAD + 2 * aes::EXTRA
    } else {
        0
    };
    LOCAL_FIXED + CENTRAL_FIXED + 2 * (name as u64 + EXTRA_MAX) + data + protection
}

/// Whether an entry of `size` bytes needs ZIP64 sizes in its local header.
/// That is decided before writing, so deflate's worst case counts, and
/// what encryption adds.
fn needs_zip64_sizes(size: u64, method: Method, encrypted: bool) -> bool {
    let data = match method {
        Method::Store => size,
        Method::Deflate(level) => deflate_bound(size, level),
    };
    data + if encrypted { aes::OVERHEAD } else { 0 } >= U32_MAX
}

const DOS_EPOCH: (u16, u16) = (0, (1 << 5) | 1);

/// The time as MS-DOS stores it: local wall-clock time in two-second steps,
/// 1980 to 2107. Outside that range it is clamped; the extended timestamp
/// beside it holds the real time for the readers that look, HatchZip's
/// among them.
fn dos_time(t: Option<SystemTime>) -> (u16, u16) {
    let Some((year, month, day, hour, minute, second)) = t.and_then(crate::platform::local_parts)
    else {
        return DOS_EPOCH;
    };
    if year < 1980 {
        return DOS_EPOCH;
    }
    if year > 2107 {
        return ((23 << 11) | (59 << 5) | 29, (127 << 9) | (12 << 5) | 31);
    }
    let time = (u16::from(hour) << 11) | (u16::from(minute) << 5) | (u16::from(second) / 2);
    let date = ((year - 1980) << 9) | (u16::from(month) << 5) | u16::from(day);
    (time, date)
}

/// Seconds since 1970 as the extended timestamp holds them. Info-ZIP and
/// the field's own description read them as signed 32 bits, so only 1970
/// to January 2038 goes here; HatchZip's reader would take up to 2106, but
/// other readers would see 1901.
fn unix_time(t: Option<SystemTime>) -> Option<u32> {
    let secs = t?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i32::try_from(secs).ok().map(|s| s as u32)
}

/// 100-nanosecond steps since 1601, as the NTFS extra field holds them,
/// for a time outside what the extended timestamp holds.
fn ntfs_time(t: Option<SystemTime>) -> Option<u64> {
    const SECS_FROM_1601_TO_1970: i64 = 11_644_473_600;
    if unix_time(t).is_some() {
        return None;
    }
    let secs = crate::fsutil::epoch_secs(t?)?.checked_add(SECS_FROM_1601_TO_1970)?;
    u64::try_from(secs).ok()?.checked_mul(10_000_000)
}

fn version_needed(method: u16, zip64: bool, dir: bool, encrypted: bool) -> u16 {
    if encrypted {
        aes::VERSION_NEEDED
    } else if zip64 {
        45
    } else if method == DEFLATED || dir {
        20
    } else {
        10
    }
}

/// Counts what passes through, so the compressed size is known without
/// asking the file where it is.
struct Counter<W> {
    inner: W,
    count: u64,
}

impl<W: Write> Write for Counter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The run was asked to stop between two reads.
#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for Stopped {}

/// A file was not what it was when it was opened: it grew or shrank while
/// it was read.
#[derive(Debug)]
pub(super) struct Changed(String);

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Changed {}

/// Reading a file being packed failed, as opposed to writing the archive.
#[derive(Debug)]
pub(super) struct SourceRead(io::Error);

impl std::fmt::Display for SourceRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for SourceRead {}

pub struct Writer {
    pub(super) checkpoint: Option<super::continuity::Head>,
    out: BufWriter<File>,
    /// Where the next byte goes.
    pos: u64,
    records: Vec<Record>,
    /// Every ZIP64 field is written whether needed or not, so the tests can
    /// check ZIP64 without writing 4 GiB.
    force_zip64: bool,
    /// Files are encrypted with it.
    password: Option<Password>,
}

impl Writer {
    pub fn new(file: File, force_zip64: bool) -> Self {
        Self {
            checkpoint: None,
            out: BufWriter::with_capacity(1 << 20, file),
            pos: 0,
            records: Vec::new(),
            force_zip64,
            password: None,
        }
    }

    /// Encrypts every file written from here on with `password`.
    pub fn protect(&mut self, password: Option<Password>) {
        self.password = password;
    }

    /// Goes on with an archive that holds `records` in the `pos` bytes it
    /// starts with, as a journal lists them.
    pub(super) fn resume(
        mut file: File,
        pos: u64,
        records: Vec<Record>,
        force_zip64: bool,
    ) -> io::Result<Self> {
        file.seek(SeekFrom::Start(pos))?;
        Ok(Self {
            checkpoint: None,
            out: BufWriter::with_capacity(1 << 20, file),
            pos,
            records,
            force_zip64,
            password: None,
        })
    }

    /// Where the next entry goes, and how many are written.
    pub(super) fn mark(&self) -> (u64, usize) {
        (self.pos, self.records.len())
    }

    pub(super) fn last(&self) -> Option<&Record> {
        self.records.last()
    }

    /// Drops every entry written since `mark` was taken. Their bytes stay
    /// until the next entry overwrites them or [`Self::settle`] cuts them.
    pub(super) fn rewind(&mut self, mark: (u64, usize)) -> io::Result<()> {
        self.pos = mark.0;
        self.records.truncate(mark.1);
        self.out.seek(SeekFrom::Start(mark.0))?;
        Ok(())
    }

    /// Puts the file's cursor back where the next entry goes, after the
    /// file was read through [`Self::settle`]'s handle.
    pub(super) fn reposition(&mut self) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(self.pos))?;
        Ok(())
    }

    /// Hands every byte so far to the system and cuts the file where the
    /// last entry ends. Nothing is flushed to disk here.
    pub(super) fn settle(&mut self) -> io::Result<&File> {
        self.out.flush()?;
        let file = self.out.get_ref();
        crate::platform::set_len_now(file, self.pos)?;
        Ok(file)
    }

    /// Writes the central directory and the end records after the last
    /// entry, cuts the file there and returns its length. The writer stays
    /// where it was, so the index can be cut off and written again. The
    /// entries from `first` on are listed ahead of the others.
    pub(super) fn index(&mut self, first: usize) -> io::Result<u64> {
        self.out.seek(SeekFrom::Start(self.pos))?;
        let len = self.write_index(first)?;
        self.out.flush()?;
        crate::platform::set_len_now(self.out.get_ref(), len)?;
        Ok(len)
    }

    /// The file, as far as it was handed to the system by [`Self::settle`]
    /// or [`Self::index`].
    pub(super) fn file(&self) -> &File {
        self.out.get_ref()
    }

    pub(super) fn into_file(self) -> io::Result<File> {
        self.out.into_inner().map_err(|e| e.into_error())
    }

    pub fn add_dir(&mut self, meta: &Meta) -> io::Result<()> {
        debug_assert!(meta.name.ends_with('/'));
        // 0x10: the MS-DOS folder attribute, which Windows tools go by.
        self.add_bytes(meta, &[], 0x10)
    }

    /// A symbolic link, its target the entry's data.
    pub fn add_link(&mut self, meta: &Meta, target: &str) -> io::Result<()> {
        self.add_bytes(meta, target.as_bytes(), 0)
    }

    fn add_bytes(&mut self, meta: &Meta, data: &[u8], dos_attr: u32) -> io::Result<()> {
        let size = data.len() as u64;
        let (dos_time, dos_date) = dos_time(meta.mtime);
        let record = Record {
            name: meta.name.as_bytes().to_vec(),
            method: STORED,
            dos_time,
            dos_date,
            unix_time: unix_time(meta.mtime),
            ntfs_time: ntfs_time(meta.mtime),
            crc: crc32fast::hash(data),
            compressed: size,
            size,
            offset: self.pos,
            external: (meta.mode << 16) | dos_attr,
            zip64_sizes: self.force_zip64,
            aes: false,
        };
        let data_start = self.write_local(&record)?;
        self.out.write_all(data)?;
        self.pos = data_start + size;
        self.records.push(record);
        Ok(())
    }

    /// Writes a regular file's entry, reading `src` to its end. `size` is
    /// what the file held when it was opened; a file that grows or shrinks
    /// while it is read is an error, since its header was sized for it.
    /// Deflate that comes out larger than the data is written again stored,
    /// as Info-ZIP does. That includes output past 4 GiB from a file whose
    /// header has no room for ZIP64 sizes, which a bound that held would
    /// never give. `read` hears how many bytes each read took, and
    /// `stop` is checked between reads.
    pub fn add_file(
        &mut self,
        meta: &Meta,
        src: &mut (impl Read + Seek),
        size: u64,
        method: Method,
        stop: &AtomicBool,
        read: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        let start = self.pos;
        let mut record = self.write_file(meta, src, size, method, stop, read)?;
        let overhead = if record.aes { aes::OVERHEAD } else { 0 };
        if method != Method::Store && record.compressed > size + overhead {
            // Overwritten in place. The bytes were counted once already.
            self.out.seek(SeekFrom::Start(start))?;
            self.pos = start;
            src.seek(SeekFrom::Start(0))?;
            record = self.write_file(meta, src, size, Method::Store, stop, &mut |_| {})?;
            // A resumed pack must never have to guess whether leftover
            // deflate bytes are the start of another local header.
            if self.checkpoint.is_some() {
                self.settle()?;
            }
        }
        self.records.push(record);
        Ok(())
    }

    fn write_file(
        &mut self,
        meta: &Meta,
        src: &mut dyn Read,
        size: u64,
        method: Method,
        stop: &AtomicBool,
        read: &mut dyn FnMut(u64),
    ) -> io::Result<Record> {
        let (dos_time, dos_date) = dos_time(meta.mtime);
        let password = self.password.clone();
        let mut record = Record {
            name: meta.name.as_bytes().to_vec(),
            method: match method {
                Method::Store => STORED,
                Method::Deflate(_) => DEFLATED,
            },
            dos_time,
            dos_date,
            unix_time: unix_time(meta.mtime),
            ntfs_time: ntfs_time(meta.mtime),
            crc: if self.checkpoint.is_some() {
                WRITING
            } else {
                0
            },
            compressed: 0,
            size,
            offset: self.pos,
            external: meta.mode << 16,
            zip64_sizes: self.force_zip64 || needs_zip64_sizes(size, method, password.is_some()),
            aes: password.is_some(),
        };
        let data_start = self.write_local(&record)?;

        let mut crc = crc32fast::Hasher::new();
        let counter = Counter {
            inner: &mut self.out,
            count: 0,
        };
        let out = match &password {
            None => Out::Plain(counter),
            Some(p) => Out::Aes(Box::new(Encrypt::new(counter, p)?)),
        };
        let (total, compressed) = match method {
            Method::Store => {
                let mut sink = out;
                let total = copy(src, &mut sink, &mut crc, stop, read)?;
                (total, sink.finish()?)
            }
            Method::Deflate(level) => {
                let mut enc =
                    flate2::write::DeflateEncoder::new(out, flate2::Compression::new(level));
                let total = copy(src, &mut enc, &mut crc, stop, read)?;
                (total, enc.finish()?.finish()?)
            }
        };
        if total != size {
            return Err(io::Error::other(Changed(format!(
                "'{}' changed while it was read ({size} bytes when opened, {total} read). Run \
                 the command again once nothing is writing to it",
                meta.name
            ))));
        }
        // Deflate past 4 GiB from a file below it is larger than the file,
        // so `add_file` writes it again stored and the header patched here
        // is overwritten. Stored data is never larger than the file.
        if !record.zip64_sizes && compressed >= U32_MAX && method == Method::Store {
            return Err(io::Error::other(format!(
                "'{}' came out larger than its header was sized for",
                meta.name
            )));
        }
        // AE-2 leaves the CRC out; see `aes.rs`.
        record.crc = if record.aes { 0 } else { crc.finalize() };
        record.size = total;
        record.compressed = compressed;
        if crate::engine::crash_due("pack-before-patch") {
            self.out.flush()?;
            std::process::abort();
        }
        self.patch_local(&record)?;
        self.pos = data_start + compressed;
        self.out.seek(SeekFrom::Start(self.pos))?;
        Ok(record)
    }

    /// Writes the local header at the current end, sizes and CRC as the
    /// record has them so far, and returns where the data starts.
    fn write_local(&mut self, r: &Record) -> io::Result<u64> {
        let h = Self::local_header(r, self.checkpoint)?;
        self.out.write_all(&h)?;
        Ok(r.offset + h.len() as u64)
    }

    /// Uncommitted entries have no central directory. Parse only the
    /// fields this writer emits, then reproduce the complete local header.
    pub(super) fn tail_record(
        fixed: &[u8; LOCAL_FIXED as usize],
        name: &str,
        mut extra: &[u8],
        offset: u64,
        checkpoint: Option<super::continuity::Head>,
    ) -> Option<Record> {
        let encoded = extra;
        let word = |at: usize| u16::from_le_bytes([fixed[at], fixed[at + 1]]);
        let long = |at: usize| u32::from_le_bytes(fixed[at..at + 4].try_into().unwrap());
        let zip64_sizes = long(18) == u32::MAX || long(22) == u32::MAX;
        let (size, compressed) = if zip64_sizes {
            let field = extra.get(..20)?;
            extra = &extra[20..];
            (
                u64::from_le_bytes(field[4..12].try_into().ok()?),
                u64::from_le_bytes(field[12..20].try_into().ok()?),
            )
        } else {
            (u64::from(long(22)), u64::from(long(18)))
        };
        let mut unix_time = None;
        let mut ntfs_time = None;
        if extra.starts_with(&TIME_TAG.to_le_bytes()) {
            unix_time = Some(u32::from_le_bytes(extra.get(5..9)?.try_into().ok()?));
            extra = &extra[9..];
        } else if extra.starts_with(&NTFS_TAG.to_le_bytes()) {
            ntfs_time = Some(u64::from_le_bytes(extra.get(12..20)?.try_into().ok()?));
            extra = extra.get(36..)?;
        }
        let aes = word(6) & 1 != 0;
        let method = if aes {
            u16::from_le_bytes(extra.get(9..11)?.try_into().ok()?)
        } else {
            word(8)
        };
        if !matches!(method, STORED | DEFLATED) {
            return None;
        }
        let record = Record {
            name: name.as_bytes().to_vec(),
            method,
            dos_time: word(10),
            dos_date: word(12),
            unix_time,
            ntfs_time,
            crc: long(14),
            compressed,
            size,
            offset,
            external: 0,
            zip64_sizes,
            aes,
        };
        let header = Self::local_header(&record, checkpoint).ok()?;
        let variable = if offset == 0 && checkpoint.is_some() {
            super::continuity::WIDTH
        } else {
            0
        };
        // The changing checkpoint slots have already been checked by the journal.
        let end = encoded.len().checked_sub(variable)?;
        (header[..30] == fixed[..]
            && header[30 + name.len()..header.len() - variable] == encoded[..end])
            .then_some(record)
    }

    pub(super) fn local_header(
        r: &Record,
        checkpoint: Option<super::continuity::Head>,
    ) -> io::Result<Vec<u8>> {
        let dir = r.name.ends_with(b"/");
        let mut extra = Vec::with_capacity(EXTRA_MAX as usize);
        if r.zip64_sizes {
            put16(&mut extra, ZIP64_TAG);
            put16(&mut extra, 16);
            put64(&mut extra, r.size);
            put64(&mut extra, r.compressed);
        }
        time_field(&mut extra, r);
        aes_field(&mut extra, r);
        if r.offset == 0
            && let Some(head) = checkpoint
        {
            super::continuity::extra(&mut extra, head);
        }
        let (csize, size) = if r.zip64_sizes {
            (U32_MAX, U32_MAX)
        } else {
            (r.compressed, r.size)
        };
        let mut h = Vec::with_capacity(LOCAL_FIXED as usize + r.name.len() + extra.len());
        put32(&mut h, LOCAL);
        put16(&mut h, version_needed(r.method, r.zip64_sizes, dir, r.aes));
        put16(&mut h, flags(r));
        put16(&mut h, header_method(r));
        put16(&mut h, r.dos_time);
        put16(&mut h, r.dos_date);
        put32(&mut h, r.crc);
        put32(&mut h, csize as u32);
        put32(&mut h, size as u32);
        put16(&mut h, len16(r.name.len())?);
        put16(&mut h, extra.len() as u16);
        h.extend_from_slice(&r.name);
        h.extend_from_slice(&extra);
        Ok(h)
    }

    /// Puts the CRC and sizes into a local header already written.
    fn patch_local(&mut self, r: &Record) -> io::Result<()> {
        let mut fixed = Vec::with_capacity(12);
        put32(&mut fixed, r.crc);
        if r.zip64_sizes {
            put32(&mut fixed, U32_MAX as u32);
            put32(&mut fixed, U32_MAX as u32);
        } else {
            put32(&mut fixed, r.compressed as u32);
            put32(&mut fixed, r.size as u32);
        }
        self.out.seek(SeekFrom::Start(r.offset + 14))?;
        self.out.write_all(&fixed)?;
        if r.zip64_sizes {
            let mut sizes = Vec::with_capacity(16);
            put64(&mut sizes, r.size);
            put64(&mut sizes, r.compressed);
            // Past the fixed part, the name and the extra field's own tag
            // and length: the ZIP64 field is always the first one.
            let at = r.offset + LOCAL_FIXED + r.name.len() as u64 + 4;
            self.out.seek(SeekFrom::Start(at))?;
            self.out.write_all(&sizes)?;
        }
        Ok(())
    }

    /// Writes the central directory and the end records after the last
    /// entry, cuts the file there, and hands it back unflushed to disk.
    pub fn finish(self) -> io::Result<File> {
        let (file, len) = self.finish_edit(Vec::new(), 0, &[])?;
        // A deflated entry written again stored can leave extra bytes.
        file.set_len(len)?;
        Ok(file)
    }

    /// The copied local records already occupy the beginning of the file.
    pub(crate) fn after_copies(file: File, pos: u64, zip64: bool) -> io::Result<Self> {
        Self::resume(file, pos, Vec::new(), zip64)
    }

    pub(crate) fn finish_edit(
        mut self,
        records: Vec<u8>,
        count: u64,
        comment: &[u8],
    ) -> io::Result<(File, u64)> {
        let len = self.write_directory(0, records, count, comment)?;
        let file = self.out.into_inner().map_err(|e| e.into_error())?;
        // Edit keeps its ownership trailer until verification finishes.
        Ok((file, len))
    }

    /// The central directory and the end records, written at the cursor,
    /// which is where the last entry ends. The entries from `first` on are
    /// listed ahead of the others. Returns where they end.
    fn write_index(&mut self, first: usize) -> io::Result<u64> {
        self.write_directory(first, Vec::new(), 0, &[])
    }

    fn write_directory(
        &mut self,
        first: usize,
        mut cd: Vec<u8>,
        copied: u64,
        comment: &[u8],
    ) -> io::Result<u64> {
        let cd_start = self.pos;
        let (others, listed_first) = self.records.split_at(first);
        for r in listed_first.iter().chain(others) {
            let dir = r.name.ends_with(b"/");
            let sizes64 = r.zip64_sizes || r.size >= U32_MAX || r.compressed >= U32_MAX;
            let offset64 = self.force_zip64 || r.offset >= U32_MAX;
            let mut extra = Vec::with_capacity(EXTRA_MAX as usize);
            if sizes64 || offset64 {
                let mut fields = Vec::with_capacity(24);
                if sizes64 {
                    put64(&mut fields, r.size);
                    put64(&mut fields, r.compressed);
                }
                if offset64 {
                    put64(&mut fields, r.offset);
                }
                put16(&mut extra, ZIP64_TAG);
                put16(&mut extra, fields.len() as u16);
                extra.extend_from_slice(&fields);
            }
            time_field(&mut extra, r);
            aes_field(&mut extra, r);
            let sat = |v: u64, wide: bool| if wide { U32_MAX as u32 } else { v as u32 };
            put32(&mut cd, CENTRAL);
            put16(&mut cd, MADE_BY);
            put16(
                &mut cd,
                version_needed(r.method, sizes64 || offset64, dir, r.aes),
            );
            put16(&mut cd, flags(r));
            put16(&mut cd, header_method(r));
            put16(&mut cd, r.dos_time);
            put16(&mut cd, r.dos_date);
            put32(&mut cd, r.crc);
            put32(&mut cd, sat(r.compressed, sizes64));
            put32(&mut cd, sat(r.size, sizes64));
            put16(&mut cd, len16(r.name.len())?);
            put16(&mut cd, extra.len() as u16);
            put16(&mut cd, 0); // comment
            put16(&mut cd, 0); // disk
            put16(&mut cd, 0); // internal attributes
            put32(&mut cd, r.external);
            put32(&mut cd, sat(r.offset, offset64));
            cd.extend_from_slice(&r.name);
            cd.extend_from_slice(&extra);
        }
        let cd_size = cd.len() as u64;
        let count = copied + self.records.len() as u64;
        let end64 =
            self.force_zip64 || count >= U16_MAX || cd_start >= U32_MAX || cd_size >= U32_MAX;
        let mut end = cd;
        if end64 {
            let end64_at = cd_start + cd_size;
            put32(&mut end, END64);
            put64(&mut end, 44); // what follows this field
            put16(&mut end, MADE_BY);
            put16(&mut end, 45);
            put32(&mut end, 0); // this disk
            put32(&mut end, 0); // disk with the directory
            put64(&mut end, count);
            put64(&mut end, count);
            put64(&mut end, cd_size);
            put64(&mut end, cd_start);
            put32(&mut end, LOCATOR64);
            put32(&mut end, 0);
            put64(&mut end, end64_at);
            put32(&mut end, 1); // disks in all
        }
        let sat16 = |v: u64| if end64 { 0xFFFF } else { v as u16 };
        let sat32 = |v: u64| if end64 { U32_MAX as u32 } else { v as u32 };
        put32(&mut end, END);
        put16(&mut end, 0);
        put16(&mut end, 0);
        put16(&mut end, sat16(count));
        put16(&mut end, sat16(count));
        put32(&mut end, sat32(cd_size));
        put32(&mut end, sat32(cd_start));
        put16(&mut end, len16(comment.len())?);
        end.extend_from_slice(comment);
        self.out.write_all(&end)?;
        Ok(cd_start + end.len() as u64)
    }
}

/// Copies `src` to its end into `sink`, adding what it reads to `crc`.
fn copy(
    src: &mut dyn Read,
    sink: &mut dyn Write,
    crc: &mut crc32fast::Hasher,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> io::Result<u64> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(Stopped));
        }
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io::Error::new(e.kind(), SourceRead(e))),
        };
        crc.update(&buf[..n]);
        sink.write_all(&buf[..n])?;
        total += n as u64;
        read(n as u64);
    }
}

fn time_field(extra: &mut Vec<u8>, r: &Record) {
    if let Some(t) = r.unix_time {
        put16(extra, TIME_TAG);
        put16(extra, 5);
        extra.push(1); // modification time only
        put32(extra, t);
    } else if let Some(t) = r.ntfs_time {
        put16(extra, NTFS_TAG);
        put16(extra, 32);
        put32(extra, 0); // reserved
        put16(extra, 1); // the times attribute
        put16(extra, 24);
        // Modification, access and creation; only the first is known.
        for _ in 0..3 {
            put64(extra, t);
        }
    }
}

/// The AES extra field of an encrypted entry: AE-2, AES-256, and the
/// method the data was compressed with.
fn aes_field(extra: &mut Vec<u8>, r: &Record) {
    if r.aes {
        put16(extra, aes::TAG);
        put16(extra, (aes::EXTRA - 4) as u16);
        put16(extra, 2);
        extra.extend_from_slice(b"AE");
        extra.push(3);
        put16(extra, r.method);
    }
}

/// Bit 0 marks an encrypted entry.
pub(super) fn flags(r: &Record) -> u16 {
    FLAGS | u16::from(r.aes)
}

pub(super) fn header_method(r: &Record) -> u16 {
    if r.aes { aes::METHOD } else { r.method }
}

/// Where a file's data goes: straight into the archive, or through AES.
enum Out<W: Write> {
    Plain(Counter<W>),
    Aes(Box<Encrypt<Counter<W>>>),
}

impl<W: Write> Out<W> {
    /// Ends the data and returns how many bytes it took in the archive.
    fn finish(self) -> io::Result<u64> {
        match self {
            Self::Plain(c) => Ok(c.count),
            Self::Aes(e) => Ok(e.finish()?.count),
        }
    }
}

impl<W: Write> Write for Out<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(c) => c.write(buf),
            Self::Aes(e) => e.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(c) => c.flush(),
            Self::Aes(e) => e.flush(),
        }
    }
}

fn len16(n: usize) -> io::Result<u16> {
    u16::try_from(n).map_err(|_| io::Error::other("a name is longer than ZIP allows"))
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn temp(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-writer-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &std::path::Path, method: Method, force_zip64: bool) -> std::path::PathBuf {
        write_with(dir, method, force_zip64, None)
    }

    /// Writes a folder, three files and a link, and reads them back through
    /// the zip crate, with `password` when they are encrypted.
    fn write_with(
        dir: &std::path::Path,
        method: Method,
        force_zip64: bool,
        password: Option<&str>,
    ) -> std::path::PathBuf {
        let srcs: [(&str, Vec<u8>); 3] = [
            ("text.txt", b"hello hello hello\n".repeat(5000)),
            ("empty", Vec::new()),
            // xorshift: deflate makes it larger, so it is stored instead.
            ("noise.bin", {
                let mut x = 0x9E37_79B9u32;
                (0..70_000)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        x as u8
                    })
                    .collect()
            }),
        ];
        let archive = dir.join(format!(
            "{method:?}-{force_zip64}-{}.zip",
            password.is_some()
        ));
        let mut w = Writer::new(File::create(&archive).unwrap(), force_zip64);
        w.protect(password.map(|p| Password::new(p).unwrap()));
        let stop = AtomicBool::new(false);
        let t = Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000));
        w.add_dir(&Meta {
            name: "d/",
            mode: 0o40750,
            mtime: t,
        })
        .unwrap();
        for (name, data) in &srcs {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            let mut f = File::open(&p).unwrap();
            let name = format!("d/{name}");
            let meta = Meta {
                name: &name,
                mode: 0o100640,
                mtime: t,
            };
            w.add_file(&meta, &mut f, data.len() as u64, method, &stop, &mut |_| {})
                .unwrap();
        }
        w.add_link(
            &Meta {
                name: "d/link",
                mode: 0o120777,
                mtime: t,
            },
            "text.txt",
        )
        .unwrap();
        w.finish().unwrap();

        let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        assert_eq!(zip.len(), 5);
        for (name, data) in &srcs {
            let name = format!("d/{name}");
            let mut e = match password {
                Some(p) => {
                    assert!(
                        zip.by_name(&name).is_err(),
                        "{name} opens without a password"
                    );
                    assert!(zip.by_name_decrypt(&name, b"wrong").is_err(), "{name}");
                    let bytes = Password::new(p).unwrap();
                    zip.by_name_decrypt(&name, bytes.as_bytes()).unwrap()
                }
                None => zip.by_name(&name).unwrap(),
            };
            assert_eq!(e.encrypted(), password.is_some(), "{name}");
            assert_eq!(e.unix_mode(), Some(0o100640));
            let mut got = Vec::new();
            e.read_to_end(&mut got).unwrap();
            assert!(got == *data, "{name} differs");
        }
        assert!(zip.by_name("d/").unwrap().is_dir());
        assert!(zip.by_name("d/link").unwrap().is_symlink());
        let noise = zip.index_for_name("d/noise.bin").unwrap();
        assert_eq!(
            zip.by_index_raw(noise).unwrap().compression(),
            zip::CompressionMethod::Stored
        );
        archive
    }

    #[test]
    fn the_zip_crate_reads_every_kind_of_entry() {
        let dir = temp("kinds");
        for method in [Method::Store, Method::Deflate(6)] {
            for zip64 in [false, true] {
                for password in [None, Some("caf\u{e9} secret")] {
                    write_with(&dir, method, zip64, password);
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Forced ZIP64 really writes the ZIP64 end records and fields.
    #[test]
    fn forced_zip64_writes_the_zip64_records() {
        let dir = temp("zip64");
        let archive = write(&dir, Method::Deflate(6), true);
        let bytes = std::fs::read(&archive).unwrap();
        assert!(bytes.windows(4).any(|w| w == END64.to_le_bytes()));
        assert!(bytes.windows(4).any(|w| w == LOCATOR64.to_le_bytes()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    /// The bound holds the worst deflate does at every level: noise, which
    /// no level shrinks, at sizes around the encoder's block lengths.
    #[test]
    fn deflate_stays_within_its_bound_at_every_level() {
        for len in [0, 1, 100, 65_535, 65_536, 1 << 20, 3 << 20] {
            let data = noise(len, len as u32 + 7);
            for level in 1..=9 {
                let mut enc =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(level));
                enc.write_all(&data).unwrap();
                let out = enc.finish().unwrap().len() as u64;
                let bound = deflate_bound(len as u64, level);
                assert!(out <= bound, "level {level}, {len} bytes: {out} > {bound}");
            }
        }
    }

    /// Past January 2038 the extended timestamp would read as 1901
    /// elsewhere, so the NTFS field holds the time instead.
    #[test]
    fn times_past_2038_go_in_the_ntfs_field() {
        let t = |secs| Some(UNIX_EPOCH + std::time::Duration::from_secs(secs));
        assert_eq!(unix_time(t(i32::MAX as u64)), Some(i32::MAX as u32));
        assert_eq!(ntfs_time(t(i32::MAX as u64)), None);
        assert_eq!(unix_time(t(i32::MAX as u64 + 1)), None);
        let ticks = ntfs_time(t(4_000_000_000)).unwrap();
        assert_eq!(
            crate::fsutil::from_filetime(ticks),
            Some(UNIX_EPOCH + std::time::Duration::from_secs(4_000_000_000))
        );
    }

    #[test]
    fn dos_times_clamp_to_their_range() {
        assert_eq!(dos_time(None), DOS_EPOCH);
        assert_eq!(dos_time(Some(UNIX_EPOCH)), DOS_EPOCH);
        let (_, date) = dos_time(Some(
            UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        ));
        assert_eq!(date >> 9, 2023 - 1980);
    }

    fn at(secs: u64) -> Option<SystemTime> {
        Some(UNIX_EPOCH + std::time::Duration::from_secs(secs))
    }

    fn add_data(w: &mut Writer, dir: &std::path::Path, meta: &Meta, data: &[u8], method: Method) {
        let p = dir.join("src");
        std::fs::write(&p, data).unwrap();
        let mut f = File::open(&p).unwrap();
        let stop = AtomicBool::new(false);
        w.add_file(meta, &mut f, data.len() as u64, method, &stop, &mut |_| {})
            .unwrap();
    }

    fn open(archive: &std::path::Path) -> zip::ZipArchive<File> {
        zip::ZipArchive::new(File::open(archive).unwrap()).unwrap()
    }

    /// Folders with nothing in them, nested ones included, are entries of
    /// their own and come back as folders.
    #[test]
    fn empty_folders_are_kept() {
        let dir = temp("empty-dirs");
        let archive = dir.join("a.zip");
        let mut w = Writer::new(File::create(&archive).unwrap(), false);
        for name in ["top/", "top/empty/", "top/a/", "top/a/b/", "top/a/b/c/"] {
            w.add_dir(&Meta {
                name,
                mode: 0o40755,
                mtime: at(1_700_000_000),
            })
            .unwrap();
        }
        add_data(
            &mut w,
            &dir,
            &Meta {
                name: "top/a/file",
                mode: 0o100644,
                mtime: at(1_700_000_000),
            },
            b"x",
            Method::Deflate(6),
        );
        w.finish().unwrap();

        let mut zip = open(&archive);
        assert_eq!(zip.len(), 6);
        for name in ["top/empty/", "top/a/b/c/"] {
            let e = zip.by_name(name).unwrap();
            assert!(e.is_dir(), "{name}");
            assert_eq!(e.size(), 0, "{name}");
            assert_eq!(e.unix_mode(), Some(0o40755), "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A link's target is its data, stored as it is, whether it points
    /// inside the folder, outside it, or nowhere.
    #[test]
    fn symlinks_are_kept_with_their_targets() {
        let dir = temp("links");
        let archive = dir.join("a.zip");
        let links = [
            ("l/inside", "../file"),
            ("l/outside", "../../elsewhere/x"),
            ("l/absolute", "/etc/hosts"),
            ("l/dangling", "missing"),
            ("l/folder", "sub/dir/"),
        ];
        let mut w = Writer::new(File::create(&archive).unwrap(), false);
        for (name, target) in links {
            w.add_link(
                &Meta {
                    name,
                    mode: 0o120755,
                    mtime: at(1_700_000_000),
                },
                target,
            )
            .unwrap();
        }
        w.finish().unwrap();

        let mut zip = open(&archive);
        assert_eq!(zip.len(), links.len());
        for (name, target) in links {
            let mut e = zip.by_name(name).unwrap();
            assert!(e.is_symlink(), "{name}");
            assert!(!e.is_dir(), "{name}");
            assert_eq!(e.unix_mode(), Some(0o120755), "{name}");
            assert_eq!(e.compression(), zip::CompressionMethod::Stored, "{name}");
            let mut got = String::new();
            e.read_to_string(&mut got).unwrap();
            assert_eq!(got, target, "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every kind of entry keeps its exact Unix mode, setuid and sticky
    /// bits included, and its modification time: to the second in the
    /// extended timestamp, to two seconds of local time in the DOS fields.
    #[test]
    fn unix_modes_and_mtimes_are_kept() {
        let dir = temp("modes");
        let archive = dir.join("a.zip");
        // Odd seconds, which the DOS fields can't hold.
        let entries: [(&str, u32, u64); 7] = [
            ("d/", 0o40711, 1_600_000_001),
            ("d/sticky/", 0o41777, 1_600_000_003),
            ("d/run", 0o100755, 1_700_000_005),
            ("d/secret", 0o100600, 1_700_000_007),
            ("d/readonly", 0o100444, 946_684_799),
            ("d/setuid", 0o104755, 1_234_567_891),
            ("d/link", 0o120777, 2_000_000_009),
        ];
        let mut w = Writer::new(File::create(&archive).unwrap(), false);
        for (name, mode, secs) in entries {
            let meta = Meta {
                name,
                mode,
                mtime: at(secs),
            };
            match mode >> 12 {
                0o4 => w.add_dir(&meta).unwrap(),
                0o12 => w.add_link(&meta, "run").unwrap(),
                _ => add_data(&mut w, &dir, &meta, b"some data\n", Method::Deflate(6)),
            }
        }
        w.finish().unwrap();

        let mut zip = open(&archive);
        for (name, mode, secs) in entries {
            let e = zip.by_name(name).unwrap();
            // The zip crate's `unix_mode` drops setuid, setgid and sticky,
            // so the attributes are read as written.
            assert_eq!(e.external_attributes() >> 16, mode, "{name}");
            assert_eq!(e.unix_mode(), Some(mode & !0o7000), "{name}");
            let unix = e.extra_data_fields().find_map(|f| match f {
                zip::ExtraField::ExtendedTimestamp(t) => t.mod_time(),
                _ => None,
            });
            assert_eq!(unix, Some(secs as u32), "{name}");
            let (year, month, day, hour, minute, second) =
                crate::platform::local_parts(at(secs).unwrap()).unwrap();
            let dos = e.last_modified().unwrap();
            assert_eq!(
                (
                    dos.year(),
                    dos.month(),
                    dos.day(),
                    dos.hour(),
                    dos.minute(),
                    dos.second()
                ),
                (year, month, day, hour, minute, second / 2 * 2),
                "{name}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn has(bytes: &[u8], sig: u32) -> bool {
        bytes.windows(4).any(|w| w == sig.to_le_bytes())
    }

    /// 65,535 entries is the first count the 16-bit field can't hold, so
    /// that archive needs the ZIP64 end records and the one below it
    /// doesn't. Both read back whole.
    #[test]
    fn zip64_end_records_come_with_the_entry_count_that_needs_them() {
        let dir = temp("count");
        for (count, zip64) in [(U16_MAX as usize - 1, false), (U16_MAX as usize, true)] {
            let archive = dir.join(format!("{count}.zip"));
            let mut w = Writer::new(File::create(&archive).unwrap(), false);
            for i in 0..count {
                let name = format!("{i:x}");
                w.add_link(
                    &Meta {
                        name: &name,
                        mode: 0o120777,
                        mtime: None,
                    },
                    "t",
                )
                .unwrap();
            }
            w.finish().unwrap();
            let bytes = std::fs::read(&archive).unwrap();
            assert_eq!(has(&bytes, END64), zip64, "{count}");
            assert_eq!(has(&bytes, LOCATOR64), zip64, "{count}");
            let mut zip = open(&archive);
            assert_eq!(zip.len(), count);
            let mut last = String::new();
            zip.by_name(&format!("{:x}", count - 1))
                .unwrap()
                .read_to_string(&mut last)
                .unwrap();
            assert_eq!(last, "t");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Sizes get ZIP64 from 4 GiB minus one, decided before writing:
    /// stored data at its own size, deflate at its worst case, which
    /// reaches the limit with a smaller file.
    #[test]
    fn zip64_sizes_are_used_from_the_size_that_needs_them() {
        assert!(!needs_zip64_sizes(U32_MAX - 1, Method::Store, false));
        assert!(needs_zip64_sizes(U32_MAX, Method::Store, false));
        for level in 1..=9 {
            // The largest file whose deflate bound stays below the limit.
            let (mut lo, mut hi) = (0, U32_MAX);
            while lo + 1 < hi {
                let mid = lo + (hi - lo) / 2;
                if deflate_bound(mid, level) < U32_MAX {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            assert!(
                !needs_zip64_sizes(lo, Method::Deflate(level), false),
                "{level}"
            );
            assert!(
                needs_zip64_sizes(lo + 1, Method::Deflate(level), false),
                "{level}"
            );
            assert!(lo < U32_MAX - 1, "{level}");
        }
        // Small files only get them when forced, and the zip crate reads
        // the forced fields as the sizes.
        let dir = temp("zip64-sizes");
        for force in [false, true] {
            let archive = dir.join(format!("{force}.zip"));
            let mut w = Writer::new(File::create(&archive).unwrap(), force);
            let data = b"abc".repeat(10_000);
            add_data(
                &mut w,
                &dir,
                &Meta {
                    name: "f",
                    mode: 0o100644,
                    mtime: None,
                },
                &data,
                Method::Deflate(6),
            );
            w.finish().unwrap();
            let bytes = std::fs::read(&archive).unwrap();
            // The local header's 32-bit sizes say "look in ZIP64" or not.
            assert_eq!(bytes[18..26] == [0xFF; 8], force);
            let mut zip = open(&archive);
            let mut e = zip.by_name("f").unwrap();
            assert_eq!(e.size(), data.len() as u64);
            let mut got = Vec::new();
            e.read_to_end(&mut got).unwrap();
            assert!(got == data);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file deflate would make larger is stored, at every level, and the
    /// entries around it are unharmed: the stored copy overwrites the
    /// deflated one in place, and `finish` cuts off what it left past the
    /// end when it is the last entry.
    #[test]
    fn a_file_deflate_would_grow_is_stored() {
        let dir = temp("grow");
        let text = b"compress me please ".repeat(4000);
        for level in 1..=9 {
            let archive = dir.join(format!("{level}.zip"));
            let mut w = Writer::new(File::create(&archive).unwrap(), false);
            let files: [(&str, Vec<u8>); 6] = [
                ("empty", Vec::new()),
                ("one", b"x".to_vec()),
                ("noise", noise(200_000, level)),
                ("text", text.clone()),
                ("tiny", b"ab".to_vec()),
                ("noise-last", noise(300_000, level + 100)),
            ];
            for (name, data) in &files {
                let meta = Meta {
                    name,
                    mode: 0o100644,
                    mtime: None,
                };
                add_data(&mut w, &dir, &meta, data, Method::Deflate(level));
            }
            let end = w.finish().unwrap().metadata().unwrap().len();
            assert_eq!(std::fs::metadata(&archive).unwrap().len(), end);

            let mut zip = open(&archive);
            for (name, data) in &files {
                let mut e = zip.by_name(name).unwrap();
                let grows = *name != "text";
                let want = if grows {
                    zip::CompressionMethod::Stored
                } else {
                    zip::CompressionMethod::Deflated
                };
                assert_eq!(e.compression(), want, "level {level}: {name}");
                assert!(e.compressed_size() <= e.size(), "level {level}: {name}");
                let mut got = Vec::new();
                e.read_to_end(&mut got).unwrap();
                assert!(got == *data, "level {level}: {name} differs");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
