//! A reader for UDIF disk images (`.dmg`), step 1 of the plan in
//! docs/dmg.md: the koly trailer, the `blkx` tables in the property list,
//! and a `Read + Seek` view of the disk that decodes one chunk at a time.
//!
//! Every number in the image is checked before anything is allocated from
//! it: the chunks must tile the disk exactly, each compressed chunk decodes
//! to at most `MAX_CHUNK_SECTORS` sectors, and every byte range lies inside
//! the data fork.

use std::io::{self, Read, Seek, SeekFrom};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::ZlibDecoder;

const SECTOR: u64 = 512;
const KOLY_LEN: u64 = 512;
/// The property lists measured in docs/dmg.md are about 10 KiB. Each chunk
/// takes about 54 bytes of base64, so 16 MiB still lists some 300,000
/// chunks, 300 GiB of disk at the 1 MiB `hdiutil` writes.
const MAX_PLIST: u64 = 16 << 20;
/// `hdiutil` writes chunks of at most 2048 sectors (1 MiB); this leaves room
/// for other writers while keeping one decoded chunk at 16 MiB.
const MAX_CHUNK_SECTORS: u64 = 1 << 15;
const MAX_CHUNK_BYTES: u64 = MAX_CHUNK_SECTORS * SECTOR;
/// A compressed chunk may come out slightly larger than its sectors.
const MAX_STORED_BYTES: u64 = MAX_CHUNK_BYTES + (64 << 10);

const MISH_HEADER: usize = 204;
const MISH_ENTRY: usize = 40;

const CHUNK_ZERO: u32 = 0;
const CHUNK_RAW: u32 = 1;
const CHUNK_IGNORED: u32 = 2;
const CHUNK_ADC: u32 = 0x8000_0004;
const CHUNK_ZLIB: u32 = 0x8000_0005;
const CHUNK_BZIP2: u32 = 0x8000_0006;
const CHUNK_LZFSE: u32 = 0x8000_0007;
const CHUNK_LZMA: u32 = 0x8000_0008;
const CHUNK_COMMENT: u32 = 0x7fff_fffe;
const CHUNK_END: u32 = 0xffff_ffff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Zero-filled, or a range the image marks as ignored: no stored bytes.
    Zero,
    Raw,
    Zlib,
    Bzip2,
    Lzfse,
    Xz,
}

/// One chunk, in disk sectors and file bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(crate) kind: Kind,
    pub(crate) first_sector: u64,
    pub(crate) sector_count: u64,
    /// Offset of the stored bytes in the image file.
    pub(crate) offset: u64,
    pub(crate) length: u64,
}

impl Chunk {
    fn end_sector(&self) -> u64 {
        self.first_sector + self.sector_count
    }
}

struct Koly {
    data_fork_offset: u64,
    data_fork_length: u64,
    xml_offset: u64,
    xml_length: u64,
    sector_count: u64,
}

/// The decoded disk of a UDIF image, read on demand.
pub(crate) struct Disk<R> {
    inner: R,
    chunks: Vec<Chunk>,
    pub(crate) partitions: Vec<(u64, u64)>,
    size: u64,
    pos: u64,
    /// The last chunk decoded, so reads in small pieces decode it once.
    cached: Option<(usize, Vec<u8>)>,
}

impl<R: Read + Seek> Disk<R> {
    /// Reads the trailer and the chunk tables and checks them. Refuses
    /// chunks compressed with a codec this reader doesn't decode, so nothing
    /// fails halfway through a read.
    pub(crate) fn open(mut inner: R) -> Result<Self> {
        let file_len = inner
            .seek(SeekFrom::End(0))
            .context("can't seek the disk image")?;
        let koly = read_koly(&mut inner, file_len)?;
        let mut xml = vec![0; koly.xml_length as usize];
        inner
            .seek(SeekFrom::Start(koly.xml_offset))
            .and_then(|_| inner.read_exact(&mut xml))
            .context("can't read the disk image's property list")?;
        let mut chunks = Vec::new();
        let mut partitions = Vec::new();
        for table in blkx_tables(&xml)? {
            chunks.extend(parse_mish(&table, &koly)?);
            let (first, count) = (be64(&table, 8), be64(&table, 16));
            if count != 0 {
                ensure!(
                    first
                        .checked_add(count)
                        .is_some_and(|end| end <= koly.sector_count),
                    "partition runs past the end of the disk"
                );
                partitions.push((first, count));
            }
        }
        chunks.sort_by_key(|c| c.first_sector);
        let mut next = 0;
        for c in &chunks {
            ensure!(
                c.first_sector >= next,
                "the disk image's chunks overlap at sector {}; the image is damaged",
                c.first_sector
            );
            ensure!(
                c.first_sector == next,
                "the disk image's chunks leave sectors {next} to {} undefined; the image is damaged",
                c.first_sector
            );
            next = c.end_sector();
        }
        ensure!(
            next == koly.sector_count,
            "the disk image's chunks cover {next} sectors, but its trailer says {}; the image is damaged",
            koly.sector_count
        );
        let size = koly
            .sector_count
            .checked_mul(SECTOR)
            .context("the disk image's sector count is too large; the image is damaged")?;
        partitions.sort_unstable();
        let mut end = 0;
        for &(first, count) in &partitions {
            ensure!(first >= end, "overlapping disk image partitions");
            end = first + count;
        }
        Ok(Self {
            partitions,
            inner,
            chunks,
            size,
            pos: 0,
            cached: None,
        })
    }

    pub(crate) fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    pub(crate) fn len(&self) -> u64 {
        self.size
    }

    fn decoded(&mut self, index: usize) -> io::Result<&[u8]> {
        if self.cached.as_ref().is_none_or(|(i, _)| *i != index) {
            self.cached = None;
            let c = &self.chunks[index];
            let mut stored = vec![0; c.length as usize];
            self.inner.seek(SeekFrom::Start(c.offset))?;
            self.inner.read_exact(&mut stored)?;
            let expected = c.sector_count * SECTOR;
            let data = match c.kind {
                Kind::Raw => stored,
                kind @ (Kind::Zlib | Kind::Bzip2 | Kind::Lzfse | Kind::Xz) => {
                    let mut out = Vec::with_capacity(expected as usize);
                    let decode =
                        |r: &mut dyn Read, out: &mut Vec<u8>| r.take(expected + 1).read_to_end(out);
                    let input = stored.as_slice();
                    match kind {
                        Kind::Zlib => decode(&mut ZlibDecoder::new(input), &mut out)?,
                        Kind::Bzip2 => decode(&mut bzip2::read::BzDecoder::new(input), &mut out)?,
                        Kind::Lzfse => decode(
                            &mut lzfse_rust::LzfseRingDecoder::default().reader_bytes(input),
                            &mut out,
                        )?,
                        Kind::Xz => decode(
                            &mut lzma_rust2::XzReader::new_mem_limit(input, false, 128 << 10),
                            &mut out,
                        )?,
                        _ => unreachable!(),
                    };
                    out
                }
                Kind::Zero => unreachable!("zero chunks are never decoded"),
            };
            if data.len() as u64 != expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "chunk at sector {} decodes to {} bytes instead of {expected}; the image is damaged",
                        c.first_sector,
                        data.len()
                    ),
                ));
            }
            self.cached = Some((index, data));
        }
        Ok(&self.cached.as_ref().expect("filled above").1)
    }
}

impl<R: Read + Seek> Read for Disk<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        let sector = self.pos / SECTOR;
        let index = self.chunks().partition_point(|c| c.end_sector() <= sector);
        let c = &self.chunks[index];
        let start = c.first_sector * SECTOR;
        let end = c.end_sector() * SECTOR;
        let n = (buf.len() as u64).min(end - self.pos) as usize;
        let within = (self.pos - start) as usize;
        if c.kind == Kind::Zero {
            buf[..n].fill(0);
        } else {
            let data = self.decoded(index)?;
            buf[..n].copy_from_slice(&data[within..within + n]);
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R> Seek for Disk<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        let target = target.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start of the disk",
            )
        })?;
        self.pos = target;
        Ok(target)
    }
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

pub(super) fn has_valid_trailer(mut r: impl Read + Seek, file_len: u64) -> Result<bool> {
    match read_koly(&mut r, file_len) {
        Ok(_) => Ok(true),
        Err(e) if e.is::<io::Error>() => Err(e),
        Err(_) => Ok(false),
    }
}

fn read_koly<R: Read + Seek>(r: &mut R, file_len: u64) -> Result<Koly> {
    ensure!(
        file_len >= KOLY_LEN,
        "the file is too short to be a disk image"
    );
    let mut k = [0; KOLY_LEN as usize];
    r.seek(SeekFrom::Start(file_len - KOLY_LEN))
        .and_then(|_| r.read_exact(&mut k))
        .context("can't read the disk image's trailer")?;
    ensure!(
        &k[0..4] == b"koly",
        "no UDIF trailer at the end of the file; it is not a .dmg disk image"
    );
    ensure!(
        be32(&k, 4) == 4 && be32(&k, 8) == KOLY_LEN as u32,
        "the disk image's trailer has version {} and size {}, which this reader doesn't know",
        be32(&k, 4),
        be32(&k, 8)
    );
    let koly = Koly {
        data_fork_offset: be64(&k, 24),
        data_fork_length: be64(&k, 32),
        xml_offset: be64(&k, 216),
        xml_length: be64(&k, 224),
        sector_count: be64(&k, 492),
    };
    let body = file_len - KOLY_LEN;
    let within =
        |offset: u64, length: u64| offset.checked_add(length).is_some_and(|end| end <= body);
    ensure!(
        within(koly.data_fork_offset, koly.data_fork_length),
        "the disk image's data fork runs past the end of the file; the image is damaged or cut short"
    );
    ensure!(
        koly.xml_length > 0 && within(koly.xml_offset, koly.xml_length),
        "the disk image's property list runs past the end of the file; the image is damaged or cut short"
    );
    ensure!(
        koly.xml_length <= MAX_PLIST,
        "the disk image's property list is {} bytes, more than this reader accepts",
        koly.xml_length
    );
    Ok(koly)
}

/// The decoded `Data` of every entry in `resource-fork/blkx`. A minimal
/// scan, not a plist parser: in the images `hdiutil` writes, `blkx` is an
/// array of dicts whose only `<data>` element is the `mish` table.
fn blkx_tables(xml: &[u8]) -> Result<Vec<Vec<u8>>> {
    let xml = std::str::from_utf8(xml).context("the disk image's property list is not UTF-8")?;
    let missing = || {
        anyhow::anyhow!("the disk image's property list has no blkx table; the image is damaged")
    };
    let after_key = xml.find("<key>blkx</key>").ok_or_else(missing)? + "<key>blkx</key>".len();
    let rest = xml[after_key..].trim_start();
    let rest = rest.strip_prefix("<array>").ok_or_else(missing)?;
    let array = &rest[..rest.find("</array>").ok_or_else(missing)?];
    let mut tables = Vec::new();
    let mut rest = array;
    while let Some(start) = rest.find("<data>") {
        let body = &rest[start + "<data>".len()..];
        let end = body.find("</data>").ok_or_else(missing)?;
        tables.push(
            base64(&body[..end])
                .context("a blkx entry is not valid base64; the image is damaged")?,
        );
        rest = &body[end..];
    }
    ensure!(!tables.is_empty(), missing());
    Ok(tables)
}

fn base64(text: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    let mut padding = 0;
    for b in text.bytes().filter(|b| !b.is_ascii_whitespace()) {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding += 1;
                continue;
            }
            _ => bail!("unexpected character {:?}", b as char),
        };
        ensure!(padding == 0, "data after padding");
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// The chunks of one partition's `mish` table, in disk sectors and file
/// offsets, with every range checked.
fn parse_mish(t: &[u8], koly: &Koly) -> Result<Vec<Chunk>> {
    ensure!(
        t.len() >= MISH_HEADER && &t[0..4] == b"mish",
        "a blkx entry is not a mish block table; the image is damaged"
    );
    ensure!(
        be32(t, 4) == 1,
        "mish block table version {} is not supported yet",
        be32(t, 4)
    );
    let part_first = be64(t, 8);
    let part_count = be64(t, 16);
    let data_offset = be64(t, 24);
    let entries = be32(t, 200) as usize;
    ensure!(
        (t.len() - MISH_HEADER) / MISH_ENTRY >= entries,
        "a mish block table lists {entries} chunks but holds fewer; the image is damaged"
    );
    let fork_end = koly.data_fork_offset + koly.data_fork_length;
    let damaged = |what: &str, sector: u64| {
        anyhow::anyhow!(
            "the chunk at sector {sector} of partition sector {part_first} {what}; the image is damaged"
        )
    };
    let mut chunks = Vec::new();
    for e in t[MISH_HEADER..].chunks_exact(MISH_ENTRY).take(entries) {
        let kind = be32(e, 0);
        let sector = be64(e, 8);
        let count = be64(e, 16);
        let stored_offset = be64(e, 24);
        let length = be64(e, 32);
        let kind = match kind {
            CHUNK_COMMENT | CHUNK_END => continue,
            CHUNK_ZERO | CHUNK_IGNORED => Kind::Zero,
            CHUNK_RAW => Kind::Raw,
            CHUNK_ZLIB => Kind::Zlib,
            CHUNK_BZIP2 => Kind::Bzip2,
            CHUNK_LZFSE => Kind::Lzfse,
            CHUNK_LZMA => Kind::Xz,
            CHUNK_ADC => bail!(
                "this disk image uses ADC compression, which is not supported yet; convert it with `hdiutil convert -format UDZO` first"
            ),
            other => bail!("unknown chunk type {other:#x} in the disk image; the image is damaged"),
        };
        if count == 0 {
            continue;
        }
        ensure!(
            sector
                .checked_add(count)
                .is_some_and(|end| end <= part_count),
            damaged("runs past the end of its partition", sector)
        );
        let first_sector = part_first
            .checked_add(sector)
            .filter(|first| first.checked_add(count).is_some())
            .ok_or_else(|| damaged("lies past the largest disk", sector))?;
        let mut offset = 0;
        if kind != Kind::Zero {
            ensure!(
                count <= MAX_CHUNK_SECTORS,
                damaged("is larger than any chunk this reader decodes", sector)
            );
            ensure!(
                length <= MAX_STORED_BYTES,
                damaged(
                    "is stored in more bytes than any chunk this reader decodes",
                    sector
                )
            );
            ensure!(
                kind != Kind::Raw || length == count * SECTOR,
                damaged("is stored raw in a length that isn't its size", sector)
            );
            offset = koly
                .data_fork_offset
                .checked_add(data_offset)
                .and_then(|o| o.checked_add(stored_offset))
                .filter(|o| o.checked_add(length).is_some_and(|end| end <= fork_end))
                .ok_or_else(|| damaged("is stored past the end of the data fork", sector))?;
        }
        chunks.push(Chunk {
            kind,
            first_sector,
            sector_count: count,
            offset,
            length,
        });
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::*;

    /// One chunk table entry, as stored.
    #[derive(Clone, Copy)]
    struct Entry {
        kind: u32,
        sector: u64,
        count: u64,
        offset: u64,
        length: u64,
    }

    fn entry(kind: u32, sector: u64, count: u64, offset: u64, length: u64) -> Entry {
        Entry {
            kind,
            sector,
            count,
            offset,
            length,
        }
    }

    fn encode64(data: &[u8]) -> String {
        const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for group in data.chunks(3) {
            let n = group
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
            for i in 0..4 {
                if i <= group.len() {
                    out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
            // Line breaks, as hdiutil writes them.
            if out.len().is_multiple_of(52) {
                out.push_str("\n\t\t\t");
            }
        }
        out
    }

    fn mish(first: u64, count: u64, entries: &[Entry]) -> Vec<u8> {
        let mut t = vec![0; MISH_HEADER];
        t[0..4].copy_from_slice(b"mish");
        t[4..8].copy_from_slice(&1u32.to_be_bytes());
        t[8..16].copy_from_slice(&first.to_be_bytes());
        t[16..24].copy_from_slice(&count.to_be_bytes());
        let all: Vec<Entry> = entries
            .iter()
            .copied()
            .chain([entry(CHUNK_END, count, 0, 0, 0)])
            .collect();
        t[200..204].copy_from_slice(&(all.len() as u32).to_be_bytes());
        for e in all {
            t.extend(e.kind.to_be_bytes());
            t.extend(0u32.to_be_bytes());
            for v in [e.sector, e.count, e.offset, e.length] {
                t.extend(v.to_be_bytes());
            }
        }
        t
    }

    /// A UDIF image: `fork`, then a plist of one `mish` table per
    /// partition, then the trailer.
    fn image(fork: &[u8], partitions: &[(u64, u64, Vec<Entry>)], sectors: u64) -> Vec<u8> {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>resource-fork</key>\n\t<dict>\n\t\t<key>blkx</key>\n\t\t<array>\n",
        );
        for (i, (first, count, entries)) in partitions.iter().enumerate() {
            xml += &format!(
                "\t\t\t<dict>\n\t\t\t\t<key>Attributes</key>\n\t\t\t\t<string>0x0050</string>\n\t\t\t\t<key>Data</key>\n\t\t\t\t<data>\n\t\t\t{}\n\t\t\t\t</data>\n\t\t\t\t<key>ID</key>\n\t\t\t\t<string>{i}</string>\n\t\t\t</dict>\n",
                encode64(&mish(*first, *count, entries))
            );
        }
        xml += "\t\t</array>\n\t</dict>\n</dict>\n</plist>\n";
        let mut out = fork.to_vec();
        let xml_offset = out.len() as u64;
        out.extend(xml.as_bytes());
        let mut k = [0u8; 512];
        k[0..4].copy_from_slice(b"koly");
        k[4..8].copy_from_slice(&4u32.to_be_bytes());
        k[8..12].copy_from_slice(&512u32.to_be_bytes());
        k[32..40].copy_from_slice(&(fork.len() as u64).to_be_bytes());
        k[216..224].copy_from_slice(&xml_offset.to_be_bytes());
        k[224..232].copy_from_slice(&(xml.len() as u64).to_be_bytes());
        k[492..500].copy_from_slice(&sectors.to_be_bytes());
        out.extend(k);
        out
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    /// Two partitions: zeros, a raw chunk and a zlib chunk, then one raw
    /// chunk. Returns the image and the disk it holds.
    fn sample() -> (Vec<u8>, Vec<u8>) {
        let raw = pattern(512, 1);
        let text = pattern(3 * 512, 7);
        let packed = zlib(&text);
        let tail = pattern(2 * 512, 99);
        let mut fork = raw.clone();
        fork.extend(&packed);
        fork.extend(&tail);
        let p0 = vec![
            entry(CHUNK_ZERO, 0, 2, 0, 0),
            entry(CHUNK_RAW, 2, 1, 0, 512),
            entry(CHUNK_COMMENT, 3, 0, 0, 0),
            entry(CHUNK_ZLIB, 3, 3, 512, packed.len() as u64),
        ];
        let p1 = vec![entry(CHUNK_RAW, 0, 2, 512 + packed.len() as u64, 1024)];
        let img = image(&fork, &[(0, 6, p0), (6, 2, p1)], 8);
        let mut disk = vec![0; 1024];
        disk.extend(&raw);
        disk.extend(&text);
        disk.extend(&tail);
        (img, disk)
    }

    fn open(img: Vec<u8>) -> Result<Disk<Cursor<Vec<u8>>>> {
        Disk::open(Cursor::new(img))
    }

    fn refused(img: Vec<u8>) -> String {
        format!("{:#}", open(img).err().expect("refused"))
    }

    #[test]
    fn decodes_zero_raw_and_zlib_chunks() {
        let (img, expected) = sample();
        let mut disk = open(img).unwrap();
        assert_eq!(disk.len(), 8 * 512);
        assert_eq!(disk.partitions, [(0, 6), (6, 2)]);
        let kinds: Vec<Kind> = disk.chunks().iter().map(|c| c.kind).collect();
        assert_eq!(kinds, [Kind::Zero, Kind::Raw, Kind::Zlib, Kind::Raw]);
        let mut all = Vec::new();
        disk.read_to_end(&mut all).unwrap();
        assert_eq!(all, expected);

        // Small reads across chunk boundaries, out of order.
        for start in [3 * 512 - 7, 2 * 512 - 1, 0, 6 * 512 - 3, 8 * 512 - 5] {
            disk.seek(SeekFrom::Start(start)).unwrap();
            let mut piece = [0; 13];
            let n = disk.read(&mut piece[..]).unwrap();
            assert!(n > 0);
            assert_eq!(piece[..n], expected[start as usize..start as usize + n]);
        }
        assert_eq!(disk.seek(SeekFrom::End(0)).unwrap(), 8 * 512);
        assert_eq!(disk.read(&mut [0; 4]).unwrap(), 0);
        assert!(disk.seek(SeekFrom::Current(-(8 * 512 + 1))).is_err());
    }

    #[test]
    fn refuses_a_chunk_stored_past_the_end() {
        let fork = pattern(512, 0);
        let img = image(&fork, &[(0, 1, vec![entry(CHUNK_RAW, 0, 1, 512, 512)])], 1);
        assert!(refused(img).contains("past the end of the data fork"));
        let img = image(
            &fork,
            &[(0, 1, vec![entry(CHUNK_RAW, 0, 1, u64::MAX - 10, 512)])],
            1,
        );
        assert!(refused(img).contains("past the end of the data fork"));
        let img = image(
            &fork,
            &[(0, 1, vec![entry(CHUNK_ZLIB, 0, 1, 0, u64::MAX)])],
            1,
        );
        assert!(refused(img).contains("stored in more bytes"));
    }

    #[test]
    fn refuses_overlapping_chunks_and_gaps() {
        let fork = pattern(2048, 0);
        let overlap = vec![
            entry(CHUNK_RAW, 0, 2, 0, 1024),
            entry(CHUNK_RAW, 1, 2, 1024, 1024),
        ];
        assert!(refused(image(&fork, &[(0, 3, overlap)], 3)).contains("overlap"));
        let across = vec![entry(CHUNK_RAW, 0, 2, 0, 1024)];
        let other = vec![entry(CHUNK_ZERO, 0, 2, 0, 0)];
        assert!(refused(image(&fork, &[(0, 2, across), (1, 2, other)], 3)).contains("overlap"));
        let gap = vec![
            entry(CHUNK_RAW, 0, 1, 0, 512),
            entry(CHUNK_RAW, 2, 1, 512, 512),
        ];
        assert!(refused(image(&fork, &[(0, 3, gap)], 3)).contains("undefined"));
        let short = vec![entry(CHUNK_RAW, 0, 1, 0, 512)];
        assert!(refused(image(&fork, &[(0, 1, short)], 2)).contains("cover 1 sectors"));
    }

    #[test]
    fn refuses_huge_sector_counts_without_allocating() {
        let fork = zlib(&[0; 512]);
        let len = fork.len() as u64;
        for count in [MAX_CHUNK_SECTORS + 1, u64::MAX / 512, u64::MAX] {
            let img = image(
                &fork,
                &[(0, count, vec![entry(CHUNK_ZLIB, 0, count, 0, len)])],
                count,
            );
            assert!(refused(img).contains("larger than any chunk"), "{count}");
        }
        // Zero chunks need no memory, but must still fit the partition and
        // the disk the trailer declares.
        let img = image(
            &fork,
            &[(0, 4, vec![entry(CHUNK_ZERO, 0, u64::MAX, 0, 0)])],
            4,
        );
        assert!(refused(img).contains("past the end of its partition"));
        let img = image(
            &fork,
            &[(u64::MAX, 4, vec![entry(CHUNK_ZERO, 1, 2, 0, 0)])],
            4,
        );
        assert!(refused(img).contains("past the largest disk"));
        // Each partition fits on its own, but the second one's chunk ends
        // past u64::MAX sectors.
        let img = image(
            &fork,
            &[
                (
                    0,
                    u64::MAX - 1,
                    vec![entry(CHUNK_ZERO, 0, u64::MAX - 1, 0, 0)],
                ),
                (u64::MAX - 1, 4, vec![entry(CHUNK_ZERO, 0, 4, 0, 0)]),
            ],
            u64::MAX,
        );
        assert!(refused(img).contains("past the largest disk"));
        let img = image(
            &fork,
            &[(0, u64::MAX, vec![entry(CHUNK_ZERO, 0, u64::MAX, 0, 0)])],
            u64::MAX,
        );
        assert!(refused(img).contains("too large"));
        // A raw chunk must be stored at exactly its size.
        let img = image(&fork, &[(0, 1, vec![entry(CHUNK_RAW, 0, 1, 0, len)])], 1);
        assert!(refused(img).contains("isn't its size"));
    }

    #[test]
    fn refuses_a_zlib_chunk_of_the_wrong_size_when_read() {
        // One sector declared, 64 KiB inside: decoding stops one byte past
        // the declared size.
        let big = zlib(&[7; 64 << 10]);
        let img = image(
            &big,
            &[(0, 1, vec![entry(CHUNK_ZLIB, 0, 1, 0, big.len() as u64)])],
            1,
        );
        let mut disk = open(img).unwrap();
        let err = disk.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("decodes to 513 bytes"), "{err}");

        let small = zlib(&[7; 100]);
        let img = image(
            &small,
            &[(0, 1, vec![entry(CHUNK_ZLIB, 0, 1, 0, small.len() as u64)])],
            1,
        );
        let err = open(img).unwrap().read_to_end(&mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("decodes to 100 bytes"), "{err}");

        let junk = pattern(600, 3);
        let img = image(&junk, &[(0, 1, vec![entry(CHUNK_ZLIB, 0, 1, 0, 600)])], 1);
        assert!(open(img).unwrap().read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn refuses_other_codecs_as_not_supported_yet() {
        let fork = pattern(512, 0);
        let img = image(&fork, &[(0, 1, vec![entry(CHUNK_ADC, 0, 1, 0, 512)])], 1);
        assert!(refused(img).contains("ADC compression"));
        let img = image(&fork, &[(0, 1, vec![entry(0x8000_00ff, 0, 1, 0, 512)])], 1);
        assert!(refused(img).contains("unknown chunk type"));
    }

    #[test]
    fn refuses_a_damaged_trailer_or_table() {
        let (img, _) = sample();
        assert!(refused(img[..img.len() - 1].to_vec()).contains("not a .dmg"));
        assert!(refused(vec![0; 100]).contains("too short"));

        let mut bad = img.clone();
        let k = bad.len() - 512;
        assert!(has_valid_trailer(Cursor::new(&img), img.len() as u64).unwrap());
        bad[k + 224..k + 232].fill(0);
        assert!(!has_valid_trailer(Cursor::new(&bad), bad.len() as u64).unwrap());
        bad[k + 224..k + 232].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(refused(bad).contains("property list runs past"));

        let mut bad = img.clone();
        bad[k + 32..k + 40].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(refused(bad).contains("data fork runs past"));

        // A table that claims more entries than it holds.
        let mut t = mish(0, 1, &[]);
        t[200..204].copy_from_slice(&1000u32.to_be_bytes());
        let xml = format!(
            "<key>blkx</key><array><dict><data>{}</data></dict></array>",
            encode64(&t)
        );
        let tables = blkx_tables(xml.as_bytes()).unwrap();
        let koly = Koly {
            data_fork_offset: 0,
            data_fork_length: 0,
            xml_offset: 0,
            xml_length: 0,
            sector_count: 1,
        };
        assert!(format!("{}", parse_mish(&tables[0], &koly).unwrap_err()).contains("holds fewer"));

        assert!(blkx_tables(b"<key>blkx</key><array/>").is_err());
        assert!(
            blkx_tables(b"<key>blkx</key><array><dict><data>@@</data></dict></array>").is_err()
        );
    }
}
