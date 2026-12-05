//! A small ZIP writer: stored and deflate entries, ZIP64 where a size, an
//! offset or the entry count needs it.
//!
//! It is HatchZip's own rather than `zip::ZipWriter` because removing
//! sources, the next phase of pack, has to write entries at offsets it
//! controls, truncate back to a committed length after a crash and write
//! the central directory from a journal at the end. This phase only needs
//! the format, but the format is what has to be right first.
//!
//! Sizes are patched into each local header once the entry is written, so
//! no entry has a data descriptor: a reader that walks local headers, and
//! in-place extraction, which frees the archive from its end, both find
//! every size where they look first.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const END64: u32 = 0x0606_4b50;
const LOCATOR64: u32 = 0x0706_4b50;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// The name is UTF-8. Nothing else is set: sizes are known before the next
/// entry starts, so bit 3 (data descriptor) stays clear.
const FLAGS: u16 = 1 << 11;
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

/// Whether an entry of `size` bytes needs ZIP64 sizes in its local header.
/// That is decided before writing, so deflate's worst case counts.
fn needs_zip64_sizes(size: u64, method: Method) -> bool {
    match method {
        Method::Store => size >= U32_MAX,
        Method::Deflate(level) => deflate_bound(size, level) >= U32_MAX,
    }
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

fn version_needed(method: u16, zip64: bool, dir: bool) -> u16 {
    if zip64 {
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
    out: BufWriter<File>,
    /// Where the next byte goes.
    pos: u64,
    records: Vec<Record>,
    /// Every ZIP64 field is written whether needed or not, so the tests can
    /// check ZIP64 without writing 4 GiB.
    force_zip64: bool,
}

impl Writer {
    pub fn new(file: File, force_zip64: bool) -> Self {
        Self {
            out: BufWriter::with_capacity(1 << 20, file),
            pos: 0,
            records: Vec::new(),
            force_zip64,
        }
    }

    /// Goes on with an archive whose first `pos` bytes hold `records`, as a
    /// journal lists them.
    pub(super) fn resume(
        mut file: File,
        pos: u64,
        records: Vec<Record>,
        force_zip64: bool,
    ) -> io::Result<Self> {
        file.seek(SeekFrom::Start(pos))?;
        Ok(Self {
            out: BufWriter::with_capacity(1 << 20, file),
            pos,
            records,
            force_zip64,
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
    /// where it was, so the index can be cut off and written again.
    pub(super) fn index(&mut self) -> io::Result<u64> {
        self.out.seek(SeekFrom::Start(self.pos))?;
        let len = self.write_index()?;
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
        src: &mut File,
        size: u64,
        method: Method,
        stop: &AtomicBool,
        read: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        let start = self.pos;
        let mut record = self.write_file(meta, src, size, method, stop, read)?;
        if method != Method::Store && record.compressed > size {
            // Overwritten in place; `finish` cuts off whatever is left
            // past the end. The bytes were counted once already.
            self.out.seek(SeekFrom::Start(start))?;
            self.pos = start;
            src.seek(SeekFrom::Start(0))?;
            record = self.write_file(meta, src, size, Method::Store, stop, &mut |_| {})?;
        }
        self.records.push(record);
        Ok(())
    }

    fn write_file(
        &mut self,
        meta: &Meta,
        src: &mut File,
        size: u64,
        method: Method,
        stop: &AtomicBool,
        read: &mut dyn FnMut(u64),
    ) -> io::Result<Record> {
        let (dos_time, dos_date) = dos_time(meta.mtime);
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
            crc: 0,
            compressed: 0,
            size: 0,
            offset: self.pos,
            external: meta.mode << 16,
            zip64_sizes: self.force_zip64 || needs_zip64_sizes(size, method),
        };
        let data_start = self.write_local(&record)?;

        let mut crc = crc32fast::Hasher::new();
        let counter = Counter {
            inner: &mut self.out,
            count: 0,
        };
        let (total, compressed) = match method {
            Method::Store => {
                let mut sink = counter;
                let total = copy(src, &mut sink, &mut crc, stop, read)?;
                (total, sink.count)
            }
            Method::Deflate(level) => {
                let mut enc =
                    flate2::write::DeflateEncoder::new(counter, flate2::Compression::new(level));
                let total = copy(src, &mut enc, &mut crc, stop, read)?;
                (total, enc.finish()?.count)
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
        record.crc = crc.finalize();
        record.size = total;
        record.compressed = compressed;
        self.patch_local(&record)?;
        self.pos = data_start + compressed;
        self.out.seek(SeekFrom::Start(self.pos))?;
        Ok(record)
    }

    /// Writes the local header at the current end, sizes and CRC as the
    /// record has them so far, and returns where the data starts.
    fn write_local(&mut self, r: &Record) -> io::Result<u64> {
        let dir = r.name.ends_with(b"/");
        let mut extra = Vec::with_capacity(EXTRA_MAX as usize);
        if r.zip64_sizes {
            put16(&mut extra, ZIP64_TAG);
            put16(&mut extra, 16);
            put64(&mut extra, r.size);
            put64(&mut extra, r.compressed);
        }
        time_field(&mut extra, r);
        let (csize, size) = if r.zip64_sizes {
            (U32_MAX, U32_MAX)
        } else {
            (r.compressed, r.size)
        };
        let mut h = Vec::with_capacity(LOCAL_FIXED as usize + r.name.len() + extra.len());
        put32(&mut h, LOCAL);
        put16(&mut h, version_needed(r.method, r.zip64_sizes, dir));
        put16(&mut h, FLAGS);
        put16(&mut h, r.method);
        put16(&mut h, r.dos_time);
        put16(&mut h, r.dos_date);
        put32(&mut h, r.crc);
        put32(&mut h, csize as u32);
        put32(&mut h, size as u32);
        put16(&mut h, len16(r.name.len())?);
        put16(&mut h, extra.len() as u16);
        h.extend_from_slice(&r.name);
        h.extend_from_slice(&extra);
        self.out.write_all(&h)?;
        Ok(r.offset + h.len() as u64)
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
    pub fn finish(mut self) -> io::Result<File> {
        let len = self.write_index()?;
        let file = self.out.into_inner().map_err(|e| e.into_error())?;
        // A deflated entry written again stored left bytes past the end
        // only when it was the last one, but cutting is always right.
        file.set_len(len)?;
        Ok(file)
    }

    /// The central directory and the end records, written at the cursor,
    /// which is where the last entry ends. Returns where they end.
    fn write_index(&mut self) -> io::Result<u64> {
        let cd_start = self.pos;
        let mut cd = Vec::new();
        for r in &self.records {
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
            let sat = |v: u64, wide: bool| if wide { U32_MAX as u32 } else { v as u32 };
            put32(&mut cd, CENTRAL);
            put16(&mut cd, MADE_BY);
            put16(&mut cd, version_needed(r.method, sizes64 || offset64, dir));
            put16(&mut cd, FLAGS);
            put16(&mut cd, r.method);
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
        let count = self.records.len() as u64;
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
        put16(&mut end, 0); // comment
        self.out.write_all(&end)?;
        Ok(cd_start + end.len() as u64)
    }
}

/// Copies `src` to its end into `sink`, adding what it reads to `crc`.
fn copy(
    src: &mut File,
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
        let archive = dir.join(format!("{method:?}-{force_zip64}.zip"));
        let mut w = Writer::new(File::create(&archive).unwrap(), force_zip64);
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
            let mut e = zip.by_name(&format!("d/{name}")).unwrap();
            assert_eq!(e.unix_mode(), Some(0o100640));
            let mut got = Vec::new();
            e.read_to_end(&mut got).unwrap();
            assert!(got == *data, "{name} differs");
        }
        assert!(zip.by_name("d/").unwrap().is_dir());
        assert!(zip.by_name("d/link").unwrap().is_symlink());
        assert_eq!(
            zip.by_name("d/noise.bin").unwrap().compression(),
            zip::CompressionMethod::Stored
        );
        archive
    }

    #[test]
    fn the_zip_crate_reads_every_kind_of_entry() {
        let dir = temp("kinds");
        for method in [Method::Store, Method::Deflate(6)] {
            for zip64 in [false, true] {
                write(&dir, method, zip64);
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
}
