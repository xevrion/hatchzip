//! An ar archive (a `.deb`, a static library) is an 8-byte signature and a
//! run of members, each a 60-byte header and its data, padded to an even
//! length. Nothing is shared between members, so every member is a unit, and
//! there is no index: the headers are read in one pass. On resume the same
//! pass stops at the truncation point, where the zeros read like the end.
//!
//! Names come three ways. A short name sits in the header, ended by `/` in
//! the GNU form or by spaces. GNU keeps longer names in a `//` member and the
//! header says `/123`, their offset in it. BSD writes `#1/12` and puts the
//! 12-byte name at the start of the data. The `/` and `__.SYMDEF` members are
//! a linker's symbol table and extract to nothing, like `//`.

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};

use super::accounted::Accounted;
use super::storage::{Reader, Storage, Tail};
use super::{
    Codec, Damaged, Format, Item, Kind, Opened, Sink, Stream, Unit, Worker, safe_unix_path,
};
use crate::fsutil;

pub const NAME: &str = "ar";
pub const MAGIC: &[u8] = b"!<arch>\n";
const HEADER: u64 = 60;
/// More than any toolchain writes; a damaged size can't take all memory.
const MOST_LONG_NAMES: u64 = 64 << 20;
const MOST_BSD_NAME: u64 = 64 << 10;

struct Member {
    data_start: u64,
    size: u64,
}

struct Ar {
    storage: Arc<Storage>,
    members: Vec<Member>,
    /// The signature, and every member with its header, a linker's tables
    /// included.
    spans: Vec<Range<u64>>,
}

/// The fields of one member header that matter here.
struct Header {
    name: [u8; 16],
    mtime: Option<i64>,
    mode: Option<u32>,
    size: u64,
}

pub fn open(storage: &Arc<Storage>, tail: Option<Arc<Tail>>) -> Result<Opened> {
    let resuming = tail.as_ref().map(|t| t.start);
    let len = storage.original_len();
    let mut reader = storage.reader(tail);
    let mut magic = [0u8; 8];
    reader
        .read_exact(&mut magic)
        .context("reading the ar signature")?;
    if magic != MAGIC {
        bail!(damaged("it does not start with the ar signature"));
    }
    enum RawName {
        Direct(Vec<u8>),
        Long(usize, usize),
    }
    struct RawMember {
        name: RawName,
        start: u64,
        data_start: u64,
        size: u64,
        mode: Option<u32>,
        mtime: Option<i64>,
    }

    let mut raw_members = Vec::new();
    let mut long_tables: Vec<Vec<u8>> = Vec::new();
    let mut end = MAGIC.len() as u64;
    let mut spans: Vec<_> = std::iter::once(0..end).collect();
    loop {
        if resuming.is_some_and(|r| end >= r) {
            break;
        }
        let Some(header) = read_header(&mut reader, end, len)? else {
            break;
        };
        let start = end;
        let mut data_start = start + HEADER;
        let mut size = header.size;
        end = data_start
            .checked_add(size)
            .and_then(|e| e.checked_add(size % 2))
            .ok_or_else(|| anyhow!(damaged("a member size is invalid")))?;
        if data_start + size > len {
            return Err(super::Damaged(anyhow::Error::new(super::CutShort(format!(
                "this ar archive ends inside a member's data, so it is incomplete. {}; \
                 download or create it again",
                untouched(resuming.is_some())
            ))))
            .into());
        }
        // Some writers leave out the pad byte after an odd last member.
        end = end.min(len.max(data_start + size));
        spans.push(start..data_start + size);
        let raw = trimmed(&header.name);
        let name = match raw {
            b"/" | b"/SYM64/" => None,
            _ if is_bsd_symbol_table(raw) => None,
            b"//" => {
                if size > MOST_LONG_NAMES {
                    bail!(damaged("its long-name table is larger than any archive's"));
                }
                let mut table = Vec::new();
                (&mut reader)
                    .take(size)
                    .read_to_end(&mut table)
                    .context("reading the ar long-name table")?;
                long_tables.push(table);
                None
            }
            _ if raw.starts_with(b"#1/") => {
                let n: u64 = number(&raw[3..], 10)
                    .filter(|&n| n <= size && n <= MOST_BSD_NAME)
                    .ok_or_else(|| anyhow!(damaged("a BSD long name is invalid")))?;
                let mut name = vec![0u8; n as usize];
                reader
                    .read_exact(&mut name)
                    .context("reading an ar member's name")?;
                while name.last() == Some(&0) {
                    name.pop();
                }
                data_start += n;
                size -= n;
                // macOS tools write the table's name this way too.
                (!is_bsd_symbol_table(&name)).then_some(RawName::Direct(name))
            }
            _ if raw.len() > 1 && raw[0] == b'/' => {
                let table_idx = long_tables
                    .len()
                    .checked_sub(1)
                    .ok_or_else(|| anyhow!(damaged("a long name points outside its table")))?;
                let at = number(&raw[1..], 10)
                    .map(|n| n as usize)
                    .filter(|&n| n < long_tables[table_idx].len())
                    .ok_or_else(|| anyhow!(damaged("a long name points outside its table")))?;
                Some(RawName::Long(table_idx, at))
            }
            _ => Some(RawName::Direct(
                raw.strip_suffix(b"/").unwrap_or(raw).to_vec(),
            )),
        };
        if let Some(name) = name {
            raw_members.push(RawMember {
                name,
                start,
                data_start,
                size,
                mode: header.mode,
                mtime: header.mtime,
            });
        }
        reader
            .seek(SeekFrom::Start(end))
            .context("reading the ar headers")?;
    }

    let mut table_offsets: Vec<Vec<usize>> = vec![Vec::new(); long_tables.len()];
    for m in &raw_members {
        if let RawName::Long(table_idx, at) = m.name {
            table_offsets[table_idx].push(at);
        }
    }
    for offsets in &mut table_offsets {
        offsets.sort_unstable();
        offsets.dedup();
    }

    let mut units = Vec::with_capacity(raw_members.len());
    let mut members = Vec::with_capacity(raw_members.len());
    for m in raw_members {
        let bytes = match m.name {
            RawName::Direct(bytes) => bytes,
            RawName::Long(table_idx, at) => {
                let table = &long_tables[table_idx];
                let rest = &table[at..];
                let (entry, end_offset) = if table.windows(2).any(|w| w == b"/\n") {
                    match rest.windows(2).position(|w| w == b"/\n") {
                        Some(i) => (&rest[..i], at + i + 2),
                        None => {
                            let s = rest.strip_suffix(b"\n").unwrap_or(rest);
                            (s.strip_suffix(b"/").unwrap_or(s), table.len())
                        }
                    }
                } else {
                    match rest.iter().position(|&b| b == b'\n') {
                        Some(i) => {
                            let s = &rest[..i];
                            (s.strip_suffix(b"/").unwrap_or(s), at + i + 1)
                        }
                        None => (rest.strip_suffix(b"/").unwrap_or(rest), table.len()),
                    }
                };
                let offsets = &table_offsets[table_idx];
                if let Some(&next) = offsets.get(offsets.partition_point(|&o| o <= at))
                    && next < end_offset
                {
                    bail!(damaged("a long name overlaps another entry in its table"));
                }
                entry.to_vec()
            }
        };
        let name = String::from_utf8_lossy(&bytes).into_owned();
        let path = safe_unix_path(&name).ok_or_else(|| {
            anyhow!("'{name}' would be written outside the destination folder; extraction refused")
        })?;
        units.push(Unit {
            start: m.start,
            key: members.len(),
            items: vec![Item {
                path,
                size: m.size,
                kind: Kind::File,
                mode: m.mode,
                mtime: m.mtime.and_then(fsutil::from_epoch_secs),
            }],
            encrypted: false,
        });
        members.push(Member {
            data_start: m.data_start,
            size: m.size,
        });
    }
    Ok(Opened {
        name: NAME,
        format: Box::new(Ar {
            storage: storage.clone(),
            members,
            spans,
        }),
        units,
        tail_start: resuming.unwrap_or(end),
    })
}

/// The header at `at`, or `None` at the end: the end of the file, or only
/// zeros and newlines from here on, which a resumed run's truncation and
/// some writers' padding leave.
fn read_header(reader: &mut Reader, at: u64, len: u64) -> Result<Option<Header>> {
    if at >= len {
        return Ok(None);
    }
    let mut h = [0u8; HEADER as usize];
    let n = super::read_up_to(reader, &mut h).context("reading the ar headers")?;
    if h[..n].iter().all(|&b| b == 0 || b == b'\n') {
        reader
            .seek(SeekFrom::Start(at))
            .context("reading the ar headers")?;
        if only_padding(reader.by_ref().take(len - at)).context("reading the ar headers")? {
            return Ok(None);
        }
        bail!(damaged(
            "something other than a member follows an empty header"
        ));
    }
    if n < HEADER as usize {
        return Err(Damaged(anyhow::Error::new(super::CutShort(
            "this ar archive ends inside a member's header, so it is incomplete; download or \
             create it again"
                .into(),
        )))
        .into());
    }
    if &h[58..60] != b"`\n" {
        bail!(damaged("a member header is malformed"));
    }
    let size = number(trimmed(&h[48..58]), 10)
        .ok_or_else(|| anyhow!(damaged("a member size is invalid")))?;
    let mut name = [0u8; 16];
    name.copy_from_slice(&h[..16]);
    Ok(Some(Header {
        name,
        mtime: number(trimmed(&h[16..28]), 10).and_then(|n| i64::try_from(n).ok()),
        mode: number(trimmed(&h[40..48]), 8).and_then(|n| u32::try_from(n).ok()),
        size,
    }))
}

fn only_padding(mut r: impl Read) -> std::io::Result<bool> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf)? {
            0 => return Ok(true),
            n if buf[..n].iter().any(|&b| b != 0 && b != b'\n') => return Ok(false),
            _ => {}
        }
    }
}

/// Whether a member of this name is the symbol table of a BSD or macOS
/// static library.
fn is_bsd_symbol_table(name: &[u8]) -> bool {
    matches!(
        name,
        b"__.SYMDEF" | b"__.SYMDEF SORTED" | b"__.SYMDEF_64" | b"__.SYMDEF_64 SORTED"
    )
}

fn trimmed(field: &[u8]) -> &[u8] {
    let end = field.iter().rposition(|&b| b != b' ').map_or(0, |i| i + 1);
    &field[..end]
}

fn number(digits: &[u8], radix: u32) -> Option<u64> {
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(digits).ok()?, radix).ok()
}

fn untouched(resuming: bool) -> &'static str {
    if resuming {
        "This run cut nothing more from it"
    } else {
        "The archive was not changed"
    }
}

fn damaged(why: &str) -> Damaged {
    Damaged(anyhow!(
        "this ar archive can't be read: {why}. Nothing was modified; download or create it again"
    ))
}

impl Format for Ar {
    fn accounted(&self, _units: &[Unit]) -> Result<Option<Accounted>> {
        let mut spans = self.spans.clone();
        let mut reader = self.storage.reader(None);
        // A member of odd length is padded with a newline.
        for end in self.spans.iter().map(|s| s.end).filter(|e| e % 2 == 1) {
            let mut pad = [0];
            reader.seek(SeekFrom::Start(end))?;
            if super::read_up_to(&mut reader, &mut pad)? == 1 && pad == *b"\n" {
                spans.push(end..end + 1);
            }
        }
        Ok(Some(Accounted {
            spans,
            attributes: false,
        }))
    }

    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(ArWorker {
            fmt: self,
            reader: self.storage.reader(None),
        }))
    }

    fn stream(&self, unit: &Unit) -> Result<Option<Stream>> {
        let m = &self.members[unit.key];
        Ok(Some(Stream {
            data_start: m.data_start,
            packed: m.size,
            codec: Codec::Stored,
            crc: None,
        }))
    }
}

struct ArWorker<'a> {
    fmt: &'a Ar,
    reader: Reader,
}

impl Worker for ArWorker<'_> {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        let m = &self.fmt.members[unit.key];
        self.reader.seek(SeekFrom::Start(m.data_start))?;
        sink.item(&unit.items[0], &mut (&mut self.reader).take(m.size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, size: usize) -> Vec<u8> {
        let h = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n",
            1_700_000_000, 0, 0, 100644
        );
        assert_eq!(h.len(), 60);
        h.into_bytes()
    }

    fn member(out: &mut Vec<u8>, name: &str, data: &[u8]) {
        out.extend(header(name, data.len()));
        out.extend(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }

    fn opened(bytes: &[u8]) -> Result<(tempfile::TempDir, Opened)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.deb");
        std::fs::write(&path, bytes)?;
        let storage = Arc::new(Storage::open(&path, false)?);
        let o = open(&storage, None)?;
        Ok((dir, o))
    }

    #[test]
    fn reads_short_gnu_and_bsd_names_and_skips_tables() -> Result<()> {
        let long = "a-name-longer-than-sixteen.txt";
        let mut b = MAGIC.to_vec();
        member(&mut b, "/", b"symbols");
        member(&mut b, "//", format!("{long}/\n").as_bytes());
        member(&mut b, "debian-binary", b"2.0\n");
        member(&mut b, "x.o/", b"odd");
        member(&mut b, "/0", b"gnu long");
        let mut bsd = b"bsd-long-member-name.bin".to_vec();
        bsd.extend(b"data");
        member(&mut b, "#1/24", &bsd);
        let (_dir, o) = opened(&b)?;
        let names: Vec<_> = o.units.iter().map(|u| u.items[0].path.clone()).collect();
        assert_eq!(
            names,
            ["debian-binary", "x.o", long, "bsd-long-member-name.bin"]
                .map(std::path::PathBuf::from)
        );
        let sizes: Vec<_> = o.units.iter().map(|u| u.items[0].size).collect();
        assert_eq!(sizes, [4, 3, 8, 4]);
        assert_eq!(o.tail_start, b.len() as u64);
        Ok(())
    }

    /// macOS `ar`, `ranlib` and `libtool` put the symbol table's name in
    /// front of its data, padded with zeros.
    #[test]
    fn a_symbol_table_with_a_bsd_long_name_is_skipped() -> Result<()> {
        for table in [
            "__.SYMDEF",
            "__.SYMDEF SORTED",
            "__.SYMDEF_64",
            "__.SYMDEF_64 SORTED",
        ] {
            let mut named = table.as_bytes().to_vec();
            named.resize(20, 0);
            named.extend(b"symbols");
            let mut b = MAGIC.to_vec();
            member(&mut b, "#1/20", &named);
            member(&mut b, "x.o", b"object");
            let (_dir, o) = opened(&b)?;
            let names: Vec<_> = o.units.iter().map(|u| u.items[0].path.clone()).collect();
            assert_eq!(names, [std::path::PathBuf::from("x.o")], "{table}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_in_a_name_is_part_of_it() -> Result<()> {
        let mut b = MAGIC.to_vec();
        member(&mut b, r"a\x2db/", b"unit");
        let (_dir, o) = opened(&b)?;
        assert_eq!(o.units[0].items[0].path, std::path::Path::new(r"a\x2db"));
        Ok(())
    }

    #[test]
    fn a_cut_member_is_damage_that_reads_cut_short() -> Result<()> {
        let mut b = MAGIC.to_vec();
        member(&mut b, "data.tar.xz", &[7u8; 100]);
        b.truncate(b.len() - 40);
        let err = opened(&b).err().expect("refused");
        assert!(super::super::reads_cut_short(&err), "{err:#}");
        Ok(())
    }

    #[test]
    fn an_odd_last_member_may_lack_its_pad_byte() -> Result<()> {
        let mut b = MAGIC.to_vec();
        member(&mut b, "a.txt", b"abcd");
        b.extend(header("b.txt", 3));
        b.extend(b"xyz");
        let (_dir, opened) = opened(&b)?;
        let names: Vec<_> = opened
            .units
            .iter()
            .map(|u| u.items[0].path.clone())
            .collect();
        assert_eq!(
            names,
            [std::path::Path::new("a.txt"), std::path::Path::new("b.txt")]
        );
        assert_eq!(opened.tail_start, b.len() as u64);
        Ok(())
    }

    #[test]
    fn junk_after_the_members_is_refused() {
        let mut b = MAGIC.to_vec();
        member(&mut b, "a", b"ok");
        b.extend([0u8; 60]);
        b.extend(b"junk");
        assert!(opened(&b).is_err());
    }

    #[test]
    fn a_name_outside_the_folder_is_refused() {
        let mut b = MAGIC.to_vec();
        member(&mut b, "../evil/", b"x");
        assert!(opened(&b).is_err());
    }

    #[test]
    fn newline_terminated_long_names_stay_consistent_across_resume() -> Result<()> {
        let mut b = MAGIC.to_vec();
        member(&mut b, "//", b"first-long-name.txt\nsecond-long-name.txt\n");
        member(&mut b, "/0", b"one");
        let second_start = b.len() as u64;
        member(&mut b, "/20", b"two");

        let (_dir, full) = opened(&b)?;
        let names: Vec<_> = full.units.iter().map(|u| u.items[0].path.clone()).collect();
        assert_eq!(
            names,
            ["first-long-name.txt", "second-long-name.txt"].map(std::path::PathBuf::from)
        );

        // Resume after the second member has been cut away: the first member
        // must keep the exact same name.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("t.a");
        std::fs::write(&path, &b[..second_start as usize])?;
        let storage = Arc::new(Storage::open(&path, false)?);
        let tail = Arc::new(Tail {
            start: second_start,
            bytes: Vec::new(),
        });
        let resumed = open(&storage, Some(tail))?;
        assert_eq!(resumed.units.len(), 1);
        assert_eq!(
            resumed.units[0].items[0].path,
            std::path::PathBuf::from("first-long-name.txt")
        );

        // A mixed table where a later member points inside a `/\n` entry is refused
        // instead of changing names after a cut on resume.
        let mut mixed = MAGIC.to_vec();
        member(
            &mut mixed,
            "//",
            b"first-long-name.txt\nsecond-long-name.txt/\n",
        );
        member(&mut mixed, "/0", b"one");
        member(&mut mixed, "/20", b"two");
        assert!(opened(&mixed).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_gnu_long_name_containing_a_newline_is_read_whole() -> Result<()> {
        let mut b = MAGIC.to_vec();
        member(&mut b, "//", b"line1\nline2/\n\nleading/\n");
        member(&mut b, "/0", b"one");
        member(&mut b, "/13", b"two");
        let (_dir, o) = opened(&b)?;
        let names: Vec<_> = o.units.iter().map(|u| u.items[0].path.clone()).collect();
        assert_eq!(
            names,
            ["line1\nline2", "\nleading"].map(std::path::PathBuf::from)
        );
        Ok(())
    }

    #[test]
    fn an_oversized_bsd_long_name_is_refused() {
        let mut b = MAGIC.to_vec();
        let over = (MOST_BSD_NAME + 1) as usize;
        b.extend(header(&format!("#1/{over}"), over));
        b.resize(b.len() + over, b'a');
        assert!(opened(&b).is_err());
    }
}
