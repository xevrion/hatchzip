//! Which bytes of an archive are its entries and the format's own structure.
//! `cleanup` calls an archive extracted once every entry is on disk, which
//! says nothing about bytes no entry holds: the rest of a tar behind a header
//! lost to a bad sector, or data another program appended. So a format says
//! what every byte is ([`super::Format::accounted`]), and whatever it does
//! not name has to be zeros.

use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

use super::storage::Storage;

/// What a format can say about its archive's bytes.
#[derive(Debug, Default)]
pub struct Accounted {
    /// Entries' data, and headers, indexes and padding the format defines,
    /// as offsets in the joined archive, in any order.
    pub spans: Vec<Range<u64>>,
    /// See [`Notes::attributes`].
    pub attributes: bool,
}

/// What a tar holds besides its files.
#[derive(Clone, Copy, Debug, Default)]
pub struct Notes {
    /// Bytes other than zeros that belong to no file: after a file's end,
    /// under an entry that is a folder or a link, or in a header record that
    /// is not made of pax records.
    pub unlisted: bool,
    /// Pax records other than a name, a size, times, an owner, permissions
    /// and comments: extended attributes, or a key not known here.
    pub attributes: bool,
}

impl Notes {
    /// For a walk that does not look.
    pub(crate) const UNKNOWN: Self = Self {
        unlisted: true,
        attributes: true,
    };

    pub(crate) fn add(&mut self, more: Self) {
        self.unlisted |= more.unlisted;
        self.attributes |= more.attributes;
    }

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

/// What the pax records among an entry's header records say. A long name
/// (`L`, `K`) needs no look: all of it is the name.
pub(crate) fn header_notes(headers: &[u8]) -> Notes {
    let mut notes = Notes::default();
    let mut at = 0;
    while let Some(block) = headers.get(at..at + 512) {
        if !matches!(block[156], b'L' | b'K' | b'x') {
            break;
        }
        let end = ::tar::Header::from_byte_slice(block)
            .entry_size()
            .ok()
            .and_then(|n| usize::try_from(n).ok()?.checked_next_multiple_of(512))
            .and_then(|n| n.checked_add(at + 512));
        let Some(records) = end.and_then(|end| headers.get(at + 512..end)) else {
            return Notes::UNKNOWN;
        };
        if block[156] == b'x' {
            notes.add(record_notes(records, false));
        }
        at += 512 + records.len();
    }
    // A volume label's text, which is in no file.
    notes.attributes |= headers.get(at + 156) == Some(&b'V');
    notes
}

/// What `records`, each `<length> <key>=<value>\n`, say, with the zeros that
/// fill their last block. No file is given the name or size in a `global`
/// one, which is for every entry after it.
pub(crate) fn record_notes(mut records: &[u8], global: bool) -> Notes {
    let mut notes = Notes::default();
    while records.iter().any(|&b| b != 0) {
        let len = records
            .iter()
            .position(|&b| b == b' ')
            .and_then(|space| std::str::from_utf8(&records[..space]).ok())
            .and_then(|n| Some((n.len() + 1, n.parse::<usize>().ok()?)));
        let record = len
            .and_then(|(start, end)| records.get(start..end))
            .filter(|r| r.ends_with(b"\n") && r.contains(&b'='));
        let Some(record) = record else {
            notes.unlisted = true;
            return notes;
        };
        let key = record.split(|&b| b == b'=').next().unwrap_or_default();
        let known = matches!(key, b"path" | b"linkpath" | b"size") && !global
            || matches!(
                key,
                b"mtime"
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
            )
            || key.starts_with(b"SCHILY.acl.");
        notes.attributes |= !known;
        records = &records[len.map_or(0, |(_, end)| end)..];
    }
    notes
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

    fn said(notes: Notes) -> (bool, bool) {
        (notes.unlisted, notes.attributes)
    }

    #[test]
    fn only_known_pax_keys_say_nothing_new() {
        for plain in [
            &b""[..],
            b"10 path=a\n",
            b"20 atime=1234567890\n",
            b"13 uid=12345\n20 mtime=1234567890\n",
            b"22 SCHILY.acl.access=\n",
        ] {
            assert_eq!(said(header_notes(&pax(plain))), (false, false), "{plain:?}");
        }
        for other in [
            &b"25 SCHILY.xattr.user.a=b\n"[..],
            b"13 uid=12345\n25 SCHILY.xattr.user.a=b\n",
            b"14 anything=1\n",
        ] {
            assert_eq!(said(header_notes(&pax(other))), (false, true), "{other:?}");
        }
        let entry = ::tar::Header::new_ustar();
        assert_eq!(said(header_notes(entry.as_bytes())), (false, false));
        // The name of no entry.
        assert_eq!(said(record_notes(b"10 path=a\n", false)), (false, false));
        assert_eq!(said(record_notes(b"10 path=a\n", true)), (false, true));
    }

    #[test]
    fn a_volume_label_is_in_no_file() {
        let mut label = ::tar::Header::new_gnu();
        label.set_entry_type(::tar::EntryType::new(b'V'));
        assert_eq!(said(header_notes(label.as_bytes())), (false, true));
    }

    #[test]
    fn what_is_no_pax_record_is_unlisted() {
        for other in [
            &b"99 path=a\n"[..],
            b"path=a\n",
            b"3 \n",
            b"1 path=a\n",
            b"8 path=a\n",
            b"9 path a\n",
            b"10 path=a\njunk",
            b"10 path=a\n\0\0 junk",
        ] {
            assert!(header_notes(&pax(other)).unlisted, "{other:?}");
        }
        // Cut off before its data ends.
        assert!(header_notes(&pax(b"10 path=a\n")[..600]).unlisted);
    }
}
