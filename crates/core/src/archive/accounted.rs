//! Which bytes of an archive are its entries and the format's own structure.
//! `cleanup` calls an archive extracted once every entry is on disk, which
//! says nothing about bytes no entry holds: the rest of a tar behind a header
//! lost to a bad sector, or data another program appended. So a format says
//! what every byte is ([`super::Format::accounted`]), and whatever it does
//! not name has to be zeros.
//!
//! Extraction never asks, and takes the same archives with or without this.

use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

use super::storage::Storage;

/// What a format can say about its archive's bytes.
#[derive(Debug, Default)]
pub struct Accounted {
    /// Entries' data, and headers, indexes and padding the format defines,
    /// as offsets in the joined archive, in any order.
    pub spans: Vec<Range<u64>>,
    /// Headers give entries extended attributes.
    pub attributes: bool,
}

/// What a walk of a compressed tar saw that none of its events tell.
#[derive(Clone, Copy, Debug, Default)]
pub struct Notes {
    /// Bytes other than zeros that belong to no file: after a file's end, or
    /// under an entry that is a folder or a link.
    pub unlisted: bool,
    pub attributes: bool,
}

impl Notes {
    /// For a walk that does not look.
    pub(crate) const UNKNOWN: Self = Self {
        unlisted: true,
        attributes: true,
    };

    /// A stream every byte of which was decoded.
    pub(crate) fn of_stream(self, len: u64) -> Option<Accounted> {
        (!self.unlisted).then(|| Accounted {
            spans: std::iter::once(0..len).collect(),
            attributes: self.attributes,
        })
    }
}

/// Whether everything in the archive outside `spans` is zeros.
pub(crate) fn zeros_outside(storage: &Storage, mut spans: Vec<Range<u64>>) -> io::Result<bool> {
    spans.sort_unstable_by_key(|s| s.start);
    let len = storage.original_len();
    let mut reader = storage.reader(None);
    let mut buf = vec![0; 64 * 1024];
    let mut at = 0;
    for next in spans.into_iter().chain(std::iter::once(len..len)) {
        let mut left = next.start.min(len).saturating_sub(at);
        if left > 0 {
            reader.seek(SeekFrom::Start(at))?;
        }
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = reader.read(&mut buf[..want])?;
            if n == 0 || buf[..n].iter().any(|&b| b != 0) {
                return Ok(false);
            }
            left -= n as u64;
        }
        at = at.max(next.end);
    }
    Ok(true)
}

/// Whether a pax record in an entry's header records gives it something
/// other than its name, size, times, owner and permissions: extended
/// attributes, or a key not known here.
pub(crate) fn pax_attributes(headers: &[u8]) -> bool {
    let mut at = 0;
    while let Some(block) = headers.get(at..at + 512) {
        if !matches!(block[156], b'L' | b'K' | b'x') {
            return false;
        }
        let Ok(size) = ::tar::Header::from_byte_slice(block).entry_size() else {
            return true;
        };
        let data = at + 512;
        let Some(end) = usize::try_from(size).ok().and_then(|n| data.checked_add(n)) else {
            return true;
        };
        let Some(records) = headers.get(data..end) else {
            return true;
        };
        if block[156] == b'x' && !plain_records(records) {
            return true;
        }
        at = end.next_multiple_of(512);
    }
    false
}

/// Whether every `<length> <key>=<value>\n` in `records` has a key that says
/// nothing `cleanup` does not leave out anyway.
fn plain_records(mut records: &[u8]) -> bool {
    while !records.is_empty() {
        let Some(space) = records.iter().position(|&b| b == b' ') else {
            // What pads the last record out.
            return records.iter().all(|&b| b == 0);
        };
        let len = std::str::from_utf8(&records[..space])
            .ok()
            .and_then(|n| n.parse::<usize>().ok());
        let Some(record) = len.and_then(|n| records.get(space + 1..n)) else {
            return false;
        };
        let key = record.split(|&b| b == b'=').next().unwrap_or_default();
        let known = matches!(
            key,
            b"path"
                | b"linkpath"
                | b"size"
                | b"mtime"
                | b"atime"
                | b"ctime"
                | b"uid"
                | b"gid"
                | b"uname"
                | b"gname"
                | b"comment"
                | b"charset"
                | b"hdrcharset"
                | b"SCHILY.dev"
                | b"SCHILY.ino"
                | b"SCHILY.nlink"
                | b"SCHILY.fflags"
                | b"LIBARCHIVE.creationtime"
        ) || key.starts_with(b"SCHILY.acl.");
        if !known {
            return false;
        }
        records = &records[space + 1 + record.len()..];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pax(records: &[u8]) -> Vec<u8> {
        let mut h = ::tar::Header::new_ustar();
        h.set_entry_type(::tar::EntryType::XHeader);
        h.set_size(records.len() as u64);
        let mut out = h.as_bytes().to_vec();
        out.extend(records);
        out.resize(out.len().next_multiple_of(512), 0);
        out.extend(::tar::Header::new_ustar().as_bytes());
        out
    }

    #[test]
    fn only_known_pax_keys_say_nothing_new() {
        for plain in [
            &b""[..],
            b"20 atime=1234567890\n",
            b"13 uid=12345\n20 mtime=1234567890\n",
            b"22 SCHILY.acl.access=\n",
        ] {
            assert!(!pax_attributes(&pax(plain)), "{plain:?}");
        }
        for other in [
            &b"25 SCHILY.xattr.user.a=b\n"[..],
            b"13 uid=12345\n25 SCHILY.xattr.user.a=b\n",
            b"14 anything=1\n",
            // Records that do not parse say nothing that can be relied on.
            b"99 path=a\n",
            b"path=a\n",
        ] {
            assert!(pax_attributes(&pax(other)), "{other:?}");
        }
        assert!(!pax_attributes(::tar::Header::new_ustar().as_bytes()));
    }
}
