//! An RPM package: a 96-byte lead, a signature header padded to 8 bytes, the
//! main header, then the files as a cpio archive (`newc`) inside one
//! compressed stream: gzip, bzip2, xz, zstd or the older LZMA. Like a tar
//! in one zstd frame, one stream can't be freed from its end, so a package
//! is extracted with the archive kept.
//!
//! The listing comes from walking the cpio headers once, skipping the data,
//! so it is the payload's own and never the header's word for it. In
//! `newc`, the names of a hard-linked file come one after another and only
//! the last carries the data; the others are made as links to it once it
//! is out, so they move to the end of the unit.

use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use super::storage::{Storage, Tail};
use super::{Damaged, Format, Item, Kind, Opened, Sink, Unit, Worker, safe_unix_path};
use crate::fsutil;

pub const NAME: &str = "rpm";
const LEAD: u64 = 96;
const HEADER_MAGIC: &[u8] = b"\x8E\xAD\xE8\x01";
const MOST_HEADER: u64 = 256 << 20;
const MOST_ENTRIES: usize = 4_000_000;
const TRAILER: &[u8] = b"TRAILER!!!";

/// Whether `head` starts like an RPM: the lead's magic and a major version
/// of 3 or 4.
pub(crate) fn is_rpm(head: &[u8]) -> bool {
    head.starts_with(b"\xED\xAB\xEE\xDB") && matches!(head.get(4), Some(3 | 4))
}

struct Entry {
    /// Its place in the payload, counting every cpio header.
    index: usize,
    target: Option<Vec<u8>>,
}

struct Rpm {
    storage: Arc<Storage>,
    payload: u64,
    /// The cpio entries that become items, in the order the payload holds
    /// them; links come last in the unit.
    entries: Vec<Entry>,
}

pub fn open(storage: &Arc<Storage>, _tail: Option<Arc<Tail>>) -> Result<Opened> {
    let payload = payload_start(storage)?;
    let mut cpio = Cpio::new(decoder(storage, payload)?);
    let mut items = Vec::new();
    let mut entries = Vec::new();
    let mut links = Vec::new();
    // Names waiting for the data of the file they are a link of.
    let mut waiting: HashMap<(u64, u64), Vec<String>> = HashMap::new();
    let mut index = 0;
    while let Some(h) = cpio.next()? {
        index += 1;
        if index > MOST_ENTRIES {
            bail!(damaged("it holds too many files"));
        }
        let name = h.name.clone();
        let Some(path) = safe_unix_path(&name) else {
            if name == "." || name == "./" {
                cpio.skip(h.size)?;
                continue;
            }
            bail!("'{name}' would be written outside the destination folder; extraction refused");
        };
        let mtime = fsutil::from_epoch_secs(h.mtime as i64);
        let mode = Some(h.mode & 0o7777);
        let item = |kind: Kind, size: u64| Item {
            path: path.clone(),
            size,
            kind,
            mode,
            mtime,
        };
        match h.mode & 0o170000 {
            0o040000 => {
                cpio.skip(h.size)?;
                items.push(item(Kind::Dir, 0));
                entries.push(Entry {
                    index,
                    target: None,
                });
            }
            0o100000 if h.nlink > 1 && h.size == 0 => {
                cpio.skip(0)?;
                let names = waiting.entry((h.dev, h.ino)).or_default();
                // An empty file's names all have no data, so its last name
                // is known only by the count.
                if (names.len() as u64 + 1) < h.nlink {
                    names.push(name);
                    continue;
                }
                items.push(item(Kind::File, 0));
                entries.push(Entry {
                    index,
                    target: None,
                });
                for other in waiting.remove(&(h.dev, h.ino)).unwrap_or_default() {
                    links.push((other, path.clone()));
                }
            }
            0o100000 => {
                cpio.skip(h.size)?;
                items.push(item(Kind::File, h.size));
                entries.push(Entry {
                    index,
                    target: None,
                });
                for other in waiting.remove(&(h.dev, h.ino)).unwrap_or_default() {
                    links.push((other, path.clone()));
                }
            }
            0o120000 => {
                let mut target = Vec::new();
                cpio.read_data(h.size, &mut target)?;
                items.push(item(Kind::Symlink, target.len() as u64));
                entries.push(Entry {
                    index,
                    target: Some(target),
                });
            }
            _ => bail!(
                "'{name}' is a device, pipe or socket, which HatchZip cannot create. Nothing was \
                 modified; rpm2cpio piped into cpio -id extracts it"
            ),
        }
    }
    if let Some(names) = waiting.into_values().next() {
        bail!(damaged(&format!(
            "'{}' is a link to a file the payload never holds",
            names[0]
        )));
    }
    for (name, to) in links {
        let path = safe_unix_path(&name).ok_or_else(|| {
            anyhow!("'{name}' would be written outside the destination folder; extraction refused")
        })?;
        items.push(Item {
            path,
            size: 0,
            kind: Kind::HardLink(to),
            mode: None,
            mtime: None,
        });
    }
    super::size_links(items.iter_mut());
    let units = vec![Unit {
        start: payload,
        key: 0,
        items,
        encrypted: false,
    }];
    Ok(Opened {
        name: NAME,
        format: Box::new(Rpm {
            storage: storage.clone(),
            payload,
            entries,
        }),
        units,
        tail_start: storage.original_len(),
    })
}

fn damaged(why: &str) -> Damaged {
    Damaged(anyhow!(
        "this RPM package can't be read: {why}. Nothing was modified; download it again"
    ))
}

fn be32(b: &[u8]) -> u64 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64
}

/// Where the compressed payload starts: past the lead, the signature
/// header and its padding to 8 bytes, and the main header.
fn payload_start(storage: &Storage) -> Result<u64> {
    let len = storage.original_len();
    let mut r = storage.reader(None);
    let mut at = LEAD;
    for padded in [true, false] {
        let mut h = [0u8; 16];
        r.seek(SeekFrom::Start(at))?;
        if super::read_up_to(&mut r, &mut h)? < 16 {
            return Err(cut());
        }
        if &h[..4] != HEADER_MAGIC {
            bail!(damaged("a header is malformed"));
        }
        let size = 16 + be32(&h[8..]) * 16 + be32(&h[12..]);
        if size > MOST_HEADER {
            bail!(damaged("a header is larger than any package's"));
        }
        at += size;
        if padded {
            at = at.next_multiple_of(8);
        }
    }
    if at >= len {
        return Err(cut());
    }
    Ok(at)
}

fn cut() -> anyhow::Error {
    Damaged(anyhow::Error::new(super::CutShort(
        "this RPM package ends early, so it is incomplete. Nothing was modified; download it \
         again"
            .into(),
    )))
    .into()
}

/// The payload's decoder, chosen by the stream's own magic.
fn decoder(storage: &Storage, at: u64) -> Result<Box<dyn Read + Send>> {
    let mut r = storage.reader(None);
    r.seek(SeekFrom::Start(at))?;
    let mut head = [0u8; 6];
    let n = super::read_up_to(&mut r, &mut head)?;
    r.seek(SeekFrom::Start(at))?;
    let r = BufReader::with_capacity(256 * 1024, r);
    let head = &head[..n];
    Ok(if head.starts_with(b"\x1F\x8B") {
        Box::new(flate2::bufread::MultiGzDecoder::new(r))
    } else if head.starts_with(b"BZh") {
        Box::new(bzip2::bufread::MultiBzDecoder::new(r))
    } else if head.starts_with(b"\xFD7zXZ\x00") {
        Box::new(lzma_rust2::XzReader::new(r, true))
    } else if head.starts_with(b"\x28\xB5\x2F\xFD") {
        Box::new(zstd::stream::read::Decoder::with_buffer(r).context("reading the payload")?)
    } else if head.first() == Some(&0x5D) {
        Box::new(
            lzma_rust2::LzmaReader::new_mem_limit(r, u32::MAX, None)
                .context("reading the payload")?,
        )
    } else if head.starts_with(b"07070") {
        Box::new(r)
    } else {
        bail!(
            "this RPM package's payload is compressed in a way HatchZip doesn't read. Nothing \
             was modified; rpm2cpio piped into cpio -id extracts it"
        )
    })
}

/// One `newc` header.
struct Header {
    name: String,
    mode: u32,
    mtime: u64,
    size: u64,
    nlink: u64,
    dev: u64,
    ino: u64,
}

/// A `newc` cpio archive read front to back.
struct Cpio<R> {
    r: R,
    /// Bytes read, for the 4-byte alignment.
    at: u64,
}

impl<R: Read> Cpio<R> {
    fn new(r: R) -> Self {
        Cpio { r, at: 0 }
    }

    fn fill(&mut self, buf: &mut [u8]) -> Result<()> {
        self.r.read_exact(buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                cut()
            } else {
                Damaged(anyhow::Error::new(e).context("decoding the payload")).into()
            }
        })?;
        self.at += buf.len() as u64;
        Ok(())
    }

    fn align(&mut self) -> Result<()> {
        let pad = self.at.next_multiple_of(4) - self.at;
        self.fill(&mut [0u8; 3][..pad as usize])
    }

    fn next(&mut self) -> Result<Option<Header>> {
        let mut h = [0u8; 110];
        self.fill(&mut h)?;
        if &h[..6] != b"070701" && &h[..6] != b"070702" {
            if &h[..6] == b"07070X" {
                bail!(
                    "this RPM package holds a file over 4 GiB in a payload form HatchZip \
                     doesn't read yet. Nothing was modified; rpm2cpio piped into cpio -id \
                     extracts it"
                );
            }
            bail!(damaged("its payload is not a cpio archive"));
        }
        let field = |i: usize| -> Result<u64> {
            let text = std::str::from_utf8(&h[6 + i * 8..14 + i * 8]).unwrap_or("");
            u64::from_str_radix(text, 16)
                .map_err(|_| anyhow!(damaged("a cpio header is malformed")))
        };
        let (ino, mode, nlink, mtime, size) =
            (field(0)?, field(1)?, field(4)?, field(5)?, field(6)?);
        let dev = field(7)? << 32 | field(8)?;
        let name_len = field(11)?;
        if !(1..=4096).contains(&name_len) {
            bail!(damaged("a cpio name is malformed"));
        }
        let mut name = vec![0u8; name_len as usize];
        self.fill(&mut name)?;
        self.align()?;
        name.pop();
        if name == TRAILER {
            return Ok(None);
        }
        Ok(Some(Header {
            name: String::from_utf8_lossy(&name).into_owned(),
            mode: mode as u32,
            mtime,
            size,
            nlink,
            dev,
            ino,
        }))
    }

    fn skip(&mut self, n: u64) -> Result<()> {
        let copied = std::io::copy(&mut (&mut self.r).take(n), &mut std::io::sink())
            .map_err(|e| Damaged(anyhow::Error::new(e).context("decoding the payload")))?;
        if copied != n {
            return Err(cut());
        }
        self.at += n;
        self.align()
    }

    fn read_data(&mut self, n: u64, out: &mut Vec<u8>) -> Result<()> {
        if n > 64 * 1024 {
            bail!(damaged("a link's target is too long"));
        }
        out.resize(n as usize, 0);
        self.fill(out)?;
        self.align()
    }
}

impl Format for Rpm {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(RpmWorker { fmt: self }))
    }

    fn refuses_in_place(&self) -> Option<String> {
        Some(
            "an RPM package keeps all its files in one compressed stream, so nothing of it can \
             be freed as it is extracted"
                .into(),
        )
    }
}

struct RpmWorker<'a> {
    fmt: &'a Rpm,
}

impl Worker for RpmWorker<'_> {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        let mut cpio = Cpio::new(decoder(&self.fmt.storage, self.fmt.payload)?);
        let mut index = 0;
        let mut next = self.fmt.entries.iter().zip(&unit.items).peekable();
        while let Some(h) = cpio.next()? {
            index += 1;
            match next.peek() {
                Some((e, item)) if e.index == index => {
                    if let Some(target) = &e.target {
                        cpio.skip(h.size)?;
                        sink.item(item, &mut std::io::Cursor::new(target))?;
                    } else if item.kind == Kind::Dir {
                        cpio.skip(h.size)?;
                        sink.item(item, &mut std::io::empty())?;
                    } else {
                        let mut data = (&mut cpio.r).take(h.size);
                        sink.item(item, &mut data)?;
                        if data.limit() != 0 {
                            return Err(cut());
                        }
                        cpio.at += h.size;
                        cpio.align()?;
                    }
                    next.next();
                }
                _ => cpio.skip(h.size)?,
            }
        }
        // The links, last in the unit, once their files are out.
        for item in &unit.items[self.fmt.entries.len()..] {
            sink.item(item, &mut std::io::empty())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_an_rpm_by_its_lead() {
        assert!(is_rpm(b"\xED\xAB\xEE\xDB\x03\x00"));
        assert!(!is_rpm(b"\xED\xAB\xEE\xDB\x05\x00"));
    }
}
