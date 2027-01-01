//! An uncompressed tar is a run of header plus data records with nothing
//! shared between them, so every entry is a unit. There is no index; the
//! headers are read in one pass. On resume the same pass over what is left
//! stops at the truncation point, where the zeros read like the end of the
//! archive.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use ::tar::EntryType;
use anyhow::{Context, Result, anyhow, bail};

use super::accounted::{Accounted, header_notes, record_notes};
use super::storage::{Reader, Storage, Tail};
use super::targz::{Group, MAX_HEADER, group};
use super::{Codec, Format, Item, Kind, Opened, Sink, Stream, Unit, Worker, safe_unix_path};
use crate::folders;

/// Ends the refusal of a sparse entry. It is refused while the headers are
/// read, before anything is extracted or cut from the archive.
const SPARSE: &str =
    ", which HatchZip cannot extract. The archive was not modified; GNU tar can extract it";

/// Ends the refusal of an entry type HatchZip doesn't create, such as a named
/// pipe or a device. Like [`SPARSE`], it is refused while the headers are read.
const CANNOT_CREATE: &str =
    ", which HatchZip cannot create. The archive was not modified; GNU tar can extract it";

struct Entry {
    data_start: u64,
    size: u64,
    /// For symlinks: the target, which tar keeps in the header, not the data.
    target: Option<Vec<u8>>,
}

struct Tar {
    storage: Arc<Storage>,
    entries: Vec<Entry>,
    in_place: Option<String>,
    /// Where every entry's header records lie, a global record's data
    /// included.
    headers: Vec<Range<u64>>,
    attributes: bool,
}

pub fn open(storage: &Arc<Storage>, tail: Option<Arc<Tail>>) -> Result<Opened> {
    let resuming = tail.as_ref().map(|t| t.start);
    let mut reader = storage.reader(tail);
    let mut units = Vec::new();
    let mut entries = Vec::new();
    let mut end = 0u64;
    let mut headers = Vec::new();
    let mut header_spans = Vec::new();
    let mut attributes = false;

    while read_headers(&mut reader, &mut headers, resuming.is_some())? {
        let last = ::tar::Header::from_byte_slice(&headers[headers.len() - 512..]);
        if last.entry_type().is_gnu_sparse() {
            let name = last.path_bytes();
            bail!(
                "'{}' is a sparse file{SPARSE}",
                String::from_utf8_lossy(&name)
            );
        }
        // The tar crate resolves GNU and pax records from the bounded group.
        // Keep the reader attached so it can also validate a global pax record.
        let mut archive = ::tar::Archive::new(Cursor::new(&headers).chain(&mut reader));
        let mut records = archive.entries().context("reading the tar headers")?;
        let mut e = records
            .next()
            .context("reading the tar headers: an entry is incomplete")?
            .context("reading the tar headers")?;
        if e.header().entry_type().is_pax_global_extensions() && e.size() > MAX_HEADER {
            bail!("reading the tar headers: a global pax record exceeds 1 MiB");
        }
        // The unit starts where the previous entry ended, so any long-name
        // or pax records in between belong to it, and so does an entry that
        // is skipped.
        let start = end;
        let data_start = start
            .checked_add(e.raw_file_position())
            .context("reading the tar headers: an entry offset is invalid")?;
        end = data_size(&mut e)?
            .checked_next_multiple_of(512)
            .filter(|&span| i64::try_from(span).is_ok())
            .and_then(|n| n.checked_add(data_start))
            .ok_or_else(|| anyhow!("reading the tar headers: an entry size is invalid"))?;
        let global = e.header().entry_type().is_pax_global_extensions();
        let mut notes = header_notes(&headers);
        if !notes.unlisted {
            header_spans.push(start..data_start);
        }
        if let Some((item, target)) = describe(&mut e)? {
            units.push(Unit {
                start,
                key: entries.len(),
                items: vec![item],
                encrypted: false,
            });
            entries.push(Entry {
                data_start,
                size: e.size(),
                target,
            });
        }
        if global {
            // Its records, which are at most `MAX_HEADER` here. Ones that
            // can't be read stay unaccounted for.
            let mut records = Vec::new();
            let read = reader.seek(SeekFrom::Start(data_start)).and_then(|_| {
                (&mut reader)
                    .take(end - data_start)
                    .read_to_end(&mut records)
            });
            let said = record_notes(&records, true);
            if read.is_ok() && !said.unlisted {
                header_spans.push(data_start..end);
            }
            notes.add(said);
        }
        attributes |= notes.attributes;
        reader
            .seek(SeekFrom::Start(end))
            .context("reading the tar headers")?;
    }
    super::size_links(units.iter_mut().flat_map(|u: &mut Unit| &mut u.items));
    let in_place = if resuming.is_none() {
        refuse_parts_after_the_end(storage, end)?;
        check_data_after_the_end(storage, end)?
    } else {
        None
    };

    Ok(Opened {
        name: "tar",
        format: Box::new(Tar {
            storage: storage.clone(),
            entries,
            in_place,
            headers: header_spans,
            attributes,
        }),
        units,
        tail_start: resuming.unwrap_or(end),
    })
}

/// After its last entry a tar holds only zeros: the two blocks that mark
/// its end and the padding to a whole record, at most 1 MiB with the
/// largest blocking factor tar writes. A numbered part that starts at or
/// past `end` and holds anything else, or runs on further, only has the
/// set's name, like a leftover part of another download, and extracting
/// would delete it with the rest. An empty one holds nothing to lose.
fn refuse_parts_after_the_end(storage: &Storage, end: u64) -> Result<()> {
    const MOST_AFTER_END: u64 = (1 << 20) + 1024;
    for part in storage.parts().iter().skip(1).filter(|p| p.start >= end) {
        let stray = |data_after_end| super::StrayVolume {
            path: part.path.clone(),
            first: storage.primary().to_path_buf(),
            data_after_end,
        };
        if part.start + part.len - end > MOST_AFTER_END {
            return Err(stray(false).into());
        }
        let mut reader = storage.reader(None);
        reader
            .seek(SeekFrom::Start(part.start))
            .with_context(|| format!("reading {}", part.path.display()))?;
        let zeros = only_zeros(reader.take(part.len))
            .with_context(|| format!("reading {}", part.path.display()))?;
        if !zeros {
            return Err(stray(true).into());
        }
    }
    Ok(())
}

fn check_data_after_the_end(storage: &Storage, end: u64) -> Result<Option<String>> {
    let mut reader = storage.reader(None);
    reader
        .seek(SeekFrom::Start(end))
        .with_context(|| format!("reading {}", storage.primary().display()))?;
    let max_tail = crate::engine::max_tail();
    let limit = storage
        .parts()
        .iter()
        .skip(1)
        .find(|p| p.start >= end)
        .map_or(max_tail, |p| (p.start - end).min(max_tail));
    let found = has_tar_header(reader.take(limit))
        .with_context(|| format!("reading {}", storage.primary().display()))?;
    Ok(found.then(|| {
        format!(
            "{} holds another tar after its end marker, which extracting in place would delete",
            storage.primary().display()
        )
    }))
}

fn has_tar_header(mut r: impl Read) -> std::io::Result<bool> {
    let mut block = [0u8; 512];
    loop {
        let mut filled = 0;
        while filled < block.len() {
            match r.read(&mut block[filled..])? {
                0 => return Ok(false),
                n => filled += n,
            }
        }
        if block.iter().all(|&b| b == 0) {
            continue;
        }
        if has_valid_tar_checksum(&block) {
            return Ok(true);
        }
    }
}

/// GNU tar leaves a volume label's size blank, which the tar crate can't read
/// as a number. A label has no data, so a blank size in the last of `headers`
/// is written out as zero, once its checksum shows it is a header.
pub(crate) fn settle_label(headers: &mut [u8]) {
    let Some(block) = headers.last_chunk_mut::<512>() else {
        return;
    };
    let blank = block[124..136].iter().all(|b| matches!(b, 0 | b' '));
    if block[156] != b'V' || !blank || !has_valid_tar_checksum(block) {
        return;
    }
    let mut header = ::tar::Header::from_byte_slice(block).clone();
    header.set_size(0);
    header.set_cksum();
    block.copy_from_slice(header.as_bytes());
}

fn has_valid_tar_checksum(block: &[u8; 512]) -> bool {
    let Ok(stored) = ::tar::Header::from_byte_slice(block).cksum() else {
        return false;
    };
    let mut unsigned = 0u64;
    let mut signed = 0i64;
    for (i, &b) in block.iter().enumerate() {
        let v = if (148..156).contains(&i) { b' ' } else { b };
        unsigned += u64::from(v);
        signed += i64::from(v as i8);
    }
    let stored = u64::from(stored);
    stored == unsigned || (signed >= 0 && stored == signed as u64)
}

fn only_zeros(mut r: impl Read) -> std::io::Result<bool> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf)? {
            0 => return Ok(true),
            n if buf[..n].iter().any(|&b| b != 0) => return Ok(false),
            _ => {}
        }
    }
}

/// Reads the next entry's header records. They are read while the archive is
/// opened, before this run cuts anything, but a resumed run's earlier one
/// already took entries from the end, so only a fresh run can say the
/// archive is as it was.
fn read_headers(reader: &mut impl Read, headers: &mut Vec<u8>, resuming: bool) -> Result<bool> {
    headers.clear();
    loop {
        match group(headers)? {
            Group::Complete => {
                settle_label(headers);
                return Ok(true);
            }
            Group::End => return Ok(false),
            Group::Need(needed) => {
                let n = reader
                    .by_ref()
                    .take(needed as u64)
                    .read_to_end(headers)
                    .context("reading the tar headers")?;
                if n != needed {
                    if headers.is_empty() {
                        return Ok(false);
                    }
                    let state = if resuming {
                        "This run cut nothing more from it"
                    } else {
                        "The archive was not changed"
                    };
                    // Damage, like a cut inside an entry's data, so both
                    // exit with the same status.
                    return Err(anyhow::Error::new(super::Damaged(anyhow!(
                        "reading the tar headers: the archive ends inside an entry's header, so \
                         it is incomplete. {state}; download or create it again"
                    ))));
                }
            }
        }
    }
}

/// How many bytes of data follow an entry's header. A link or a folder has
/// none, but some writers still give it a size, a hard link its file's.
/// Skipping that many bytes would pass over the entries after it, and where
/// that ends in the zeros after the last one, the archive would be deleted
/// with those entries never seen. Only a pax archive may store a hard
/// link's data, so there the size counts.
pub(crate) fn data_size<R: Read>(e: &mut ::tar::Entry<'_, R>) -> Result<u64> {
    let none = match e.header().entry_type() {
        EntryType::Directory | EntryType::Symlink => true,
        EntryType::Link => e.pax_extensions()?.is_none(),
        _ => false,
    };
    Ok(if none { 0 } else { e.size() })
}

/// What a tar entry extracts to, and a symlink's target, which tar keeps in
/// the header rather than the data. `None` for entries that extract to
/// nothing: "./", and pax global headers, which carry defaults such as the
/// commit id `git archive` records. Shared with compressed tar, so both
/// refuse and accept exactly the same entries. A hard link's size is left
/// at 0 for [`super::size_links`] to fill in.
pub(crate) fn describe<R: Read>(
    e: &mut ::tar::Entry<'_, R>,
) -> Result<Option<(Item, Option<Vec<u8>>)>> {
    let (pax_mtime, pax_sparse) = pax_fields(e)?;
    let header = e.header();
    let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
    let kind = match header.entry_type() {
        // V7 tar has no folder type and ends a folder's name with `/`
        // instead, as bsdtar still writes it. GNU tar, bsdtar and Python's
        // tarfile read such an entry as a folder.
        EntryType::Regular | EntryType::Continuous if name.ends_with('/') => Kind::Dir,
        EntryType::Regular | EntryType::Continuous => Kind::File,
        EntryType::Directory => Kind::Dir,
        // GNU tar's `--listed-incremental` writes a folder as a dumpdir,
        // whose data lists the folder's contents for a later restore to
        // compare. GNU tar and bsdtar extract it as a folder and skip that.
        t if t.as_byte() == b'D' => Kind::Dir,
        EntryType::Symlink => Kind::Symlink,
        EntryType::Link => {
            let target = e
                .link_name()?
                .map(|t| t.to_string_lossy().into_owned())
                .unwrap_or_default();
            Kind::HardLink(safe_unix_path(&target).ok_or_else(|| {
                anyhow!(
                    "hard link '{name}' points outside the destination folder; extraction refused"
                )
            })?)
        }
        EntryType::XGlobalHeader => return Ok(None),
        // GNU tar's `--label` names the archive, not a file in it. GNU tar,
        // bsdtar and 7-Zip extract such a tar without it. One with data is
        // refused below, or in place its data would go with the archive.
        t if t.as_byte() == b'V' && e.size() == 0 => return Ok(None),
        EntryType::GNUSparse => {
            bail!("'{name}' is a sparse file{SPARSE}")
        }
        other => bail!("'{name}' is {}{CANNOT_CREATE}", entry_kind(other)),
    };
    if pax_sparse {
        bail!("'{name}' is a sparse file{SPARSE}");
    }
    let Some(path) = safe_unix_path(&name) else {
        // "./" at the top of many tarballs names the output folder itself.
        if kind == Kind::Dir {
            return Ok(None);
        }
        bail!("'{name}' would be written outside the destination folder; extraction refused");
    };
    let target = match kind {
        Kind::Symlink => Some(
            e.link_name_bytes()
                .map(|b| b.into_owned())
                .unwrap_or_default(),
        ),
        _ => None,
    };
    let size = match &kind {
        Kind::File => e.size(),
        Kind::Symlink => target.as_ref().map_or(0, |t| t.len() as u64),
        Kind::HardLink(_) | Kind::FileCopy(_) | Kind::Dir => 0,
    };
    // GNU tar writes times before 1970 as negative base-256 numbers, which
    // the tar crate hands back in two's complement.
    let mtime = pax_mtime
        .or_else(|| header.mtime().ok().map(|s| (s as i64, 0)))
        .and_then(folders::from_epoch);
    let mode = header.mode().ok();
    Ok(Some((
        Item {
            path,
            size,
            kind,
            mode,
            mtime,
        },
        target,
    )))
}

/// An entry type [`describe`] refuses, in plain words, with its article.
fn entry_kind(t: EntryType) -> String {
    match t {
        EntryType::Fifo => "a named pipe (FIFO)".into(),
        EntryType::Char => "a character device".into(),
        EntryType::Block => "a block device".into(),
        EntryType::GNULongName | EntryType::GNULongLink => {
            "a long-name record with no entry after it".into()
        }
        EntryType::XHeader => "a pax extended header with no entry after it".into(),
        other => match other.as_byte() {
            b'V' => "a volume label".into(),
            b'M' => "the continuation of a file from the previous volume".into(),
            b if b.is_ascii_graphic() => format!("an entry of unknown type '{}'", b as char),
            b => format!("an entry of unknown type {b}"),
        },
    }
}

/// The pax `mtime` record, in seconds and nanoseconds from 1970, and whether
/// any `GNU.sparse.` extension marks the entry as sparse.
fn pax_fields<R: Read>(e: &mut ::tar::Entry<'_, R>) -> Result<(Option<(i64, u32)>, bool)> {
    let Some(extensions) = e.pax_extensions()? else {
        return Ok((None, false));
    };
    let (mut mtime, mut sparse) = (None, false);
    for ext in extensions {
        let ext = ext?;
        let key = ext.key_bytes();
        if key.starts_with(b"GNU.sparse.") {
            sparse = true;
        } else if mtime.is_none() && key == b"mtime" {
            mtime = ext.value().ok().and_then(pax_time);
        }
    }
    Ok((mtime, sparse))
}

/// A pax time, such as `1700000000.123456789` or `-5.25`, in seconds rounded
/// down and the nanoseconds after them. Digits past the ninth are dropped,
/// which rounds towards 1970, and a value written any other way, such as with
/// an exponent, keeps its whole seconds.
fn pax_time(value: &str) -> Option<(i64, u32)> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let Some(secs) = whole.parse::<i64>().ok().filter(|_| digits(fraction)) else {
        return value
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| (v.floor() as i64, 0));
    };
    let nanos = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0, |n, b| n * 10 + u32::from(b - b'0'));
    if nanos == 0 || !whole.starts_with('-') {
        return Some((secs, nanos));
    }
    Some((secs.checked_sub(1)?, 1_000_000_000 - nanos))
}

impl Format for Tar {
    fn refuses_in_place(&self) -> Option<String> {
        self.in_place.clone()
    }

    /// The headers and the files' data. Data under a folder or a link, what
    /// pads an entry to a whole block and what follows the last one belong
    /// to nothing.
    fn accounted(&self, units: &[Unit]) -> Result<Option<Accounted>> {
        let mut spans = self.headers.clone();
        for u in units.iter().filter(|u| u.items[0].kind == Kind::File) {
            let e = &self.entries[u.key];
            spans.push(e.data_start..e.data_start + e.size);
        }
        Ok(Some(Accounted {
            spans,
            attributes: self.attributes,
        }))
    }

    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(TarWorker {
            fmt: self,
            reader: self.storage.reader(None),
        }))
    }

    fn stream(&self, unit: &Unit) -> Result<Option<Stream>> {
        let entry = &self.entries[unit.key];
        if unit.items[0].kind != Kind::File {
            return Ok(None);
        }
        Ok(Some(Stream {
            data_start: entry.data_start,
            packed: entry.size,
            codec: Codec::Stored,
            crc: None,
        }))
    }
}

struct TarWorker<'a> {
    fmt: &'a Tar,
    reader: Reader,
}

impl Worker for TarWorker<'_> {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        let entry = &self.fmt.entries[unit.key];
        let item = &unit.items[0];
        if let Some(target) = &entry.target {
            return sink.item(item, &mut Cursor::new(target));
        }
        if !matches!(item.kind, Kind::File) {
            return sink.item(item, &mut std::io::empty());
        }
        self.reader.seek(SeekFrom::Start(entry.data_start))?;
        sink.item(item, &mut (&mut self.reader).take(entry.size))
    }
}

/// What ends a restored tar. Hard links whose targets are still in the
/// archive get their entries back, since the originals were cut off with the
/// extracted part and the link can't be made before its target exists. Then
/// the two zero blocks that mark the end.
pub fn closing(hard_links: &[(&Path, &Path)]) -> Result<Vec<u8>> {
    let mut b = ::tar::Builder::new(Vec::new());
    for (path, target) in hard_links {
        let mut h = ::tar::Header::new_gnu();
        h.set_entry_type(EntryType::Link);
        h.set_size(0);
        h.set_mode(0o644);
        b.append_link(&mut h, path, target)
            .with_context(|| format!("writing the tar entry for '{}'", path.display()))?;
    }
    Ok(b.into_inner()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pax_time_keeps_its_nanoseconds() {
        for (value, time) in [
            ("1700000000", Some((1_700_000_000, 0))),
            ("1700000000.5", Some((1_700_000_000, 500_000_000))),
            ("1700000000.123456789", Some((1_700_000_000, 123_456_789))),
            ("1700000000.1234567899", Some((1_700_000_000, 123_456_789))),
            ("-5", Some((-5, 0))),
            ("-5.25", Some((-6, 750_000_000))),
            ("-0.5", Some((-1, 500_000_000))),
            ("-5.0", Some((-5, 0))),
            ("1.7e9", Some((1_700_000_000, 0))),
            ("", None),
            ("today", None),
            ("5.x", None),
            ("nan", None),
        ] {
            assert_eq!(pax_time(value), time, "{value}");
        }
    }

    #[test]
    fn extended_header_groups_use_the_compressed_tar_limit() -> Result<()> {
        for kind in [
            EntryType::GNULongName,
            EntryType::GNULongLink,
            EntryType::XHeader,
        ] {
            let mut extension = ::tar::Header::new_gnu();
            extension.set_entry_type(kind);
            extension.set_size(MAX_HEADER - 512);
            let mut file = ::tar::Header::new_gnu();
            file.set_entry_type(EntryType::Regular);
            let mut reader = extension
                .as_bytes()
                .as_slice()
                .chain(std::io::repeat(b'a').take(MAX_HEADER - 512))
                .chain(file.as_bytes().as_slice());
            let mut headers = Vec::new();
            assert!(read_headers(&mut reader, &mut headers, false)?);
            assert_eq!(headers.len() as u64, MAX_HEADER + 512);

            extension.set_size(MAX_HEADER - 511);
            let error = read_headers(&mut extension.as_bytes().as_slice(), &mut headers, false)
                .expect_err("the group is over the limit after rounding");
            assert!(error.to_string().contains("exceed 1 MiB"));
            assert_eq!(headers.len(), 512, "the extension payload was never read");
        }
        Ok(())
    }

    #[test]
    fn a_global_pax_header_keeps_the_following_entry_offsets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.tar");
        let mut tar = ::tar::Builder::new(std::fs::File::create(&path)?);
        let pax = b"14 comment=ok\n";
        let mut header = ::tar::Header::new_ustar();
        header.set_path("pax_global_header")?;
        header.set_entry_type(EntryType::XGlobalHeader);
        header.set_size(pax.len() as u64);
        header.set_cksum();
        tar.append(&header, pax.as_slice())?;

        let mut header = ::tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(5);
        tar.append_data(&mut header, "hello.txt", b"hello".as_slice())?;
        drop(tar.into_inner()?);

        let storage = Arc::new(Storage::open(&path, false)?);
        let archive = open(&storage, None)?;
        assert_eq!(archive.units.len(), 1);
        assert_eq!(archive.units[0].start, 1024);
        assert_eq!(
            archive.units[0].items[0].path,
            std::path::PathBuf::from("hello.txt")
        );
        assert_eq!(
            archive
                .format
                .stream(&archive.units[0])?
                .unwrap()
                .data_start,
            1536
        );
        Ok(())
    }

    fn open_error(bytes: &[u8]) -> String {
        format!("{:#}", refusal(bytes))
    }

    fn refusal(bytes: &[u8]) -> anyhow::Error {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.tar");
        std::fs::write(&path, bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let Err(e) = open(&storage, None) else {
            panic!("the archive was accepted");
        };
        e
    }

    fn two_files() -> Vec<u8> {
        let mut tar = ::tar::Builder::new(Vec::new());
        for name in ["a.txt", "b.txt"] {
            let mut header = ::tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(5);
            tar.append_data(&mut header, name, b"hello".as_slice())
                .unwrap();
        }
        tar.into_inner().unwrap()
    }

    #[test]
    fn a_named_pipe_is_refused_in_plain_words() {
        let mut tar = ::tar::Builder::new(Vec::new());
        let mut header = ::tar::Header::new_gnu();
        header.set_entry_type(EntryType::Fifo);
        header.set_mode(0o644);
        header.set_size(0);
        tar.append_data(&mut header, "pipe", std::io::empty())
            .unwrap();
        let error = open_error(&tar.into_inner().unwrap());
        assert!(
            error.contains("'pipe' is a named pipe (FIFO), which HatchZip cannot create"),
            "{error}"
        );
        assert!(error.contains("The archive was not modified"), "{error}");
        assert!(!error.contains("Fifo"), "{error}");
    }

    #[test]
    fn refused_entry_types_are_named_in_plain_words() {
        for (byte, words) in [
            (b'3', "a character device"),
            (b'4', "a block device"),
            (b'6', "a named pipe (FIFO)"),
            (b'V', "a volume label"),
            (b'M', "the continuation of a file from the previous volume"),
            (b'Q', "an entry of unknown type 'Q'"),
            (0x01, "an entry of unknown type 1"),
        ] {
            assert_eq!(entry_kind(EntryType::new(byte)), words);
        }
    }

    #[test]
    fn a_cut_off_tar_says_it_was_not_changed() {
        let whole = two_files();
        // Inside the second entry's header.
        let e = refusal(&whole[..1024 + 100]);
        assert!(e.is::<super::super::Damaged>(), "{e:#}");
        let error = format!("{e:#}");
        assert!(
            error.contains("the archive ends inside an entry's header, so it is incomplete"),
            "{error}"
        );
        assert!(
            error.contains("The archive was not changed; download or create it again"),
            "{error}"
        );
    }

    #[test]
    fn a_cut_off_tar_on_resume_claims_only_this_run() {
        let whole = two_files();
        let mut headers = Vec::new();
        let error = read_headers(&mut &whole[1024..1024 + 100], &mut headers, true)
            .expect_err("the header is cut off");
        let error = format!("{error:#}");
        assert!(
            error.contains("This run cut nothing more from it; download or create it again"),
            "{error}"
        );
        assert!(!error.contains("was not changed"), "{error}");
    }

    #[test]
    fn joined_tars_are_refused_in_place_and_unchanged() -> Result<()> {
        let mut combined = two_files();
        combined.extend_from_slice(&two_files());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("joined.tar");
        std::fs::write(&path, &combined)?;

        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(&storage, None)?;
        let why = opened
            .format
            .refuses_in_place()
            .expect("joined tar must be refused in place");
        assert!(
            why.contains("holds another tar after its end marker"),
            "{why}"
        );
        assert_eq!(std::fs::read(&path)?, combined);
        Ok(())
    }

    #[test]
    fn keep_archive_extracts_the_first_joined_tar() -> Result<()> {
        let first = two_files();
        let mut second = ::tar::Builder::new(Vec::new());
        let mut header = ::tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(5);
        second.append_data(&mut header, "c.txt", b"world".as_slice())?;
        let mut combined = first;
        combined.extend_from_slice(&second.into_inner()?);

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("joined.tar");
        std::fs::write(&path, &combined)?;
        let out = dir.path().join("out");
        std::fs::create_dir(&out)?;

        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(&storage, None)?;
        assert!(opened.format.refuses_in_place().is_some());
        assert_eq!(opened.units.len(), 2);

        struct Collect(Vec<(std::path::PathBuf, Vec<u8>)>);
        impl Sink for Collect {
            fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()> {
                let mut buf = Vec::new();
                data.read_to_end(&mut buf)?;
                self.0.push((item.path.clone(), buf));
                Ok(())
            }
        }
        let mut sink = Collect(Vec::new());
        let mut worker = opened.format.worker(1)?;
        for unit in &opened.units {
            worker.extract(unit, &mut sink)?;
        }
        assert_eq!(
            sink.0,
            vec![
                (std::path::PathBuf::from("a.txt"), b"hello".to_vec()),
                (std::path::PathBuf::from("b.txt"), b"hello".to_vec()),
            ]
        );
        assert_eq!(std::fs::read(&path)?, combined);
        Ok(())
    }

    #[test]
    fn tar_with_one_mib_zero_padding_is_allowed_in_place() -> Result<()> {
        let mut padded = two_files();
        padded.resize(padded.len() + (1 << 20), 0);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("padded.tar");
        std::fs::write(&path, &padded)?;

        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(&storage, None)?;
        assert_eq!(opened.format.refuses_in_place(), None);
        assert_eq!(opened.units.len(), 2);
        Ok(())
    }

    #[test]
    fn stray_zero_block_followed_by_headers_is_refused_in_place() -> Result<()> {
        let mut first = two_files();
        // Keep one zero block before the second tar's headers.
        first.truncate(first.len() - 512);
        first.extend_from_slice(&two_files());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("stray-zero.tar");
        std::fs::write(&path, &first)?;

        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(&storage, None)?;
        let why = opened
            .format
            .refuses_in_place()
            .expect("stray zero block before headers must be refused in place");
        assert!(
            why.contains("holds another tar after its end marker"),
            "{why}"
        );
        assert_eq!(std::fs::read(&path)?, first);
        Ok(())
    }

    #[test]
    fn nonzero_junk_in_final_record_is_allowed_in_place() -> Result<()> {
        let mut with_junk = two_files();
        // Two zero end blocks followed by non-zero buffer junk in the last record.
        let mut junk = [0xABu8; 512];
        junk[..16].copy_from_slice(b"trailing junk...");
        with_junk.extend_from_slice(&junk);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("junk.tar");
        std::fs::write(&path, &with_junk)?;

        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(&storage, None)?;
        assert_eq!(opened.format.refuses_in_place(), None);
        assert_eq!(opened.units.len(), 2);
        Ok(())
    }
}
