//! Salvage: the complete entries of a ZIP whose end is missing or whose
//! index is damaged, such as a download that stopped early.
//!
//! Every other path reads a ZIP through its central directory, the index at
//! the very end, and refuses an archive without a sound one. Salvage reads
//! the local headers from the front instead, as the entries were written,
//! and keeps an entry only when all of its data is there and its CRC-32
//! matches. The archive is only ever read: nothing is truncated, so nothing
//! of it is lost by trying.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use crate::archive::safe_path;
use crate::archive::storage::{Reader, Storage};
use crate::download_mark::Mark;
use crate::engine::{self, part_path};
use crate::journal::Paths;
use crate::{fsutil, platform, session};

const LOCAL: [u8; 4] = *b"PK\x03\x04";
const CENTRAL: [u8; 4] = *b"PK\x01\x02";
const END: [u8; 4] = *b"PK\x05\x06";
const END64: [u8; 4] = *b"PK\x06\x06";
const DESCRIPTOR: [u8; 4] = *b"PK\x07\x08";

const CHUNK: usize = 1 << 20;

/// Why an entry was not salvaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loss {
    /// The archive ends before the entry does.
    Cut,
    /// Every byte decoded, and the CRC-32 does not match.
    Checksum,
    /// The data does not decode, or does not end where its header says.
    Decode,
    Encrypted,
    /// A compression method salvage does not decode.
    Method(u16),
    /// The name cannot be written inside the output folder, and why.
    Name(&'static str),
    /// Something is already at the entry's path, which is never replaced.
    Exists,
    /// A part file is at the entry's path plus `.hatchzip-part`, most likely
    /// left by a salvage that was stopped while writing it. Salvage never
    /// removes it: it cannot tell it from someone else's file.
    PartLeft(PathBuf),
    /// The index records the entry as a symbolic link whose target this
    /// system cannot make a link to, and why.
    Link(String),
    /// Bytes that are not an entry header, skipped to the next one found.
    Unreadable {
        len: u64,
    },
}

impl Loss {
    fn reason(&self) -> String {
        match self {
            Loss::Cut => "the archive ends inside it".into(),
            Loss::Checksum => "its data does not match its CRC-32".into(),
            Loss::Decode => "its data does not decode".into(),
            Loss::Encrypted => "it is encrypted, and salvage does not decrypt".into(),
            Loss::Method(m) => {
                format!(
                    "compression method {m} is not one salvage decodes (stored, Deflate, Bzip2 and Zstandard)"
                )
            }
            Loss::Name(why) => (*why).into(),
            Loss::Exists => "something is already at its path in the output folder, and \
                             salvage never replaces anything"
                .into(),
            Loss::PartLeft(part) => format!(
                "a part file left by an interrupted salvage is at {}: delete it and run again",
                part.display()
            ),
            Loss::Link(why) => format!("it is a symbolic link, and {why}"),
            Loss::Unreadable { len } => {
                format!("{len} bytes that are not an entry header were skipped")
            }
        }
    }
}

/// One entry, or stretch of bytes, salvage did not write.
#[derive(Debug, Clone)]
pub struct Lost {
    /// The local header ended before its name could be read.
    pub unnamed: bool,
    /// The entry's name as stored, or a description for bytes without one.
    pub name: String,
    /// Where its local header starts in the archive.
    pub at: u64,
    pub why: Loss,
}

impl Lost {
    pub fn line(&self) -> String {
        format!("{} (at byte {}): {}", self.name, self.at, self.why.reason())
    }
}

/// What [`salvage_zip`] did.
#[derive(Debug)]
pub struct Salvaged {
    /// Stopped between entries at the caller's request.
    pub cancelled: bool,
    pub output: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub folders: u64,
    /// Files already in the output folder with the entry's size and CRC-32,
    /// as an earlier salvage into it left them. Not written again, and not
    /// lost.
    pub already: u64,
    /// Symbolic links, made where the central directory records an entry
    /// as one.
    pub links: u64,
    pub lost: Vec<Lost>,
    /// Whether the scan ended at the central directory, so every entry the
    /// archive was written with was looked at. When it did not, entries
    /// stored past the end of the file are gone without a name.
    pub index_reached: bool,
    /// The archive's length when it was read.
    pub archive_len: u64,
    /// The list of what was lost, left in the output folder when salvage
    /// did not get everything ([`engine::DAMAGED_LIST`]).
    pub list: Option<PathBuf>,
    /// For the person, if the archive's download mark could not be read or
    /// given to every file ([`crate::download_mark`]).
    pub warning: Option<String>,
}

impl Salvaged {
    /// Every entry of the archive was written.
    pub fn complete(&self) -> bool {
        self.lost.is_empty() && self.index_reached
    }
}

/// Writes every complete, intact entry of the ZIP at `archive` into
/// `output`, or the default folder next to it, and lists the rest.
/// `archive` is opened for reading only. Nothing in the output folder is
/// ever replaced. `keep_free` is the space left free on the output's disk:
/// the run stops before an entry would take it.
pub fn salvage_zip(archive: &Path, output: Option<&Path>, keep_free: u64) -> Result<Salvaged> {
    salvage_zip_until(archive, output, keep_free, &|| false)
}

/// Like [`salvage_zip`], but checks for cancellation before each entry.
/// An entry already being written finishes before the scan stops.
pub fn salvage_zip_until(
    archive: &Path,
    output: Option<&Path>,
    keep_free: u64,
    stop: &dyn Fn() -> bool,
) -> Result<Salvaged> {
    let archive =
        std::path::absolute(archive).with_context(|| format!("resolving {}", archive.display()))?;
    let paths = Paths::for_archive(&archive);
    if paths.journal.exists() {
        bail!(
            "{} is being extracted in place, so it is not the archive as it was downloaded. Run \
             the same extract command to finish, or `hatchzip restore` to stop. Nothing was \
             modified",
            archive.display()
        );
    }
    // A split set is read whole, its volumes joined in order as extraction
    // joins them, so entries in later volumes and ones that cross from one
    // volume into the next are salvaged too.
    let mut src = Source::open(&archive)?;
    let len = src.len;

    let out = match output {
        Some(o) => o.to_path_buf(),
        None => {
            let out = session::default_output(&archive);
            session::refuse_linked_default(&out)?;
            out
        }
    };
    session::check_destination(&out, false)?;

    let Some(first) = first_entry(&mut src)? else {
        bail!(
            "{} holds no ZIP entry that salvage can read: it is not a ZIP archive, or it ends \
             before its first entry's header. Nothing was written",
            archive.display()
        );
    };
    fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;

    let mut done = Salvaged {
        cancelled: false,
        output: out.clone(),
        files: 0,
        bytes: 0,
        folders: 0,
        already: 0,
        links: 0,
        lost: Vec::new(),
        index_reached: false,
        archive_len: len,
        list: None,
        warning: None,
    };
    let mut written = Vec::new();
    // Where the central directory starts, once the scan gets there.
    let mut index_at = None;
    let mut index_cache = IndexCache::new(first);
    let mut at = first;
    loop {
        if stop() {
            done.cancelled = true;
            break;
        }
        let mut sig = [0; 4];
        if src.read_at(at, &mut sig)? < 4 {
            break;
        }
        match sig {
            LOCAL => {}
            CENTRAL | END | END64 => {
                done.index_reached = true;
                index_at = Some(at);
                break;
            }
            _ => {
                let next = next_entry(&mut src, at + 1)?;
                let (stop, index) = match next {
                    Some(n) => (n, false),
                    None => match find_index(&mut src, at + 1)? {
                        Some(n) => (n, true),
                        None => (len, false),
                    },
                };
                done.lost.push(Lost {
                    unnamed: false,
                    name: "(damaged bytes)".into(),
                    at,
                    why: Loss::Unreadable { len: stop - at },
                });
                done.index_reached = index;
                if index {
                    index_at = Some(stop);
                }
                match next {
                    Some(n) => {
                        at = n;
                        continue;
                    }
                    None => break,
                }
            }
        }
        let header = match read_header(&mut src, at)? {
            Parsed::Header(h) => h,
            Parsed::Cut(name) => {
                // An entry the index lists is not cut: its header's lengths
                // are damaged.
                let next = index_cache.next_after(&mut src, at)?;
                done.lost.push(Lost {
                    unnamed: name.is_none(),
                    name: name.unwrap_or_else(|| "(entry without a name yet)".into()),
                    at,
                    why: if next.is_some() {
                        Loss::Decode
                    } else {
                        Loss::Cut
                    },
                });
                match next {
                    Some(n) => {
                        at = n;
                        continue;
                    }
                    None => break,
                }
            }
        };
        let lost = done.lost.len();
        let next = salvage_one(
            &mut src,
            &header,
            &out,
            keep_free,
            &mut done,
            &mut written,
            &mut index_cache,
        )?;
        let next = match done.lost.get_mut(lost) {
            Some(l) => after_lost(&mut src, &header, next, &mut l.why, &mut index_cache)?,
            None => next,
        };
        // Searched for from the header on, not from the data: the lengths
        // that say where the data starts may be damaged too.
        let from = header.at + LOCAL.len() as u64;
        match next {
            Next::At(n) => at = n,
            Next::Search => match next_entry(&mut src, from)? {
                Some(n) => at = n,
                None => {
                    index_at = find_index(&mut src, from)?;
                    done.index_reached = index_at.is_some();
                    break;
                }
            },
            Next::Stop => break,
        }
    }

    drop(index_cache);
    if let Some(index) = index_at {
        let records = central_records(&mut src, index)?;
        apply_records(&records, written, &mut done)?;
    }

    done.warning = src.mark.warning();
    if !done.lost.is_empty() || (!done.cancelled && !done.index_reached) {
        let name = archive.file_name().unwrap_or_default().to_string_lossy();
        done.list = Some(engine::leave_list(&lost_list(&name, &done), &out)?);
    }
    Ok(done)
}

/// What [`engine::DAMAGED_LIST`] says after a salvage.
fn lost_list(archive: &str, done: &Salvaged) -> String {
    let mut text = format!(
        "Entries of {archive} that HatchZip could not salvage (--salvage).\n\
         The archive was only read, and is unchanged.\n"
    );
    if done.cancelled {
        text.push_str("Recovery stopped at your request. Later entries were not checked.\n");
    } else if !done.index_reached {
        text.push_str(&format!(
            "The archive ends at byte {} without its index (central directory), so entries \
             stored after that point are not in the file and cannot be named here.\n",
            done.archive_len
        ));
    }
    text.push('\n');
    for l in &done.lost {
        text.push_str(&l.line());
        text.push('\n');
    }
    text
}

/// Where the scan goes after an entry.
enum Next {
    At(u64),
    /// The entry's end is unknown: look for the next header after its start.
    Search,
    Stop,
}

/// Where the scan goes after an entry that was lost. The size that gave
/// `next` may itself be what is damaged, and following it would pass over
/// intact entries, or end the scan, without a word about them. So it is
/// followed only to something that can come after an entry. Otherwise the
/// index says where the next one is, and without an index it is searched
/// for.
fn after_lost(
    src: &mut Source,
    h: &Header,
    next: Next,
    why: &mut Loss,
    index: &mut IndexCache,
) -> Result<Next> {
    let checked = match why {
        Loss::Cut | Loss::Checksum | Loss::Decode => true,
        Loss::Encrypted | Loss::Method(_) => false,
        // The data matched its CRC-32, so its end is right.
        _ => return Ok(next),
    };
    if let Next::At(n) = next {
        let inside_record = index
            .record_for(src, h)?
            .is_some_and(|r| n < h.data_start.saturating_add(r.csize));
        let mut sig = [0; 4];
        if !inside_record
            && (n == src.len || (src.read_at(n, &mut sig)? == 4 && is_next_signature(&sig)))
        {
            return Ok(next);
        }
    }
    if let Some(n) = index.next_after(src, h.at)? {
        if *why == Loss::Cut {
            *why = Loss::Decode;
        }
        return Ok(Next::At(n));
    }
    Ok(match next {
        // Most likely a file cut short, with nothing after this entry. A
        // search would take the entries of a ZIP stored in it for its own.
        Next::Stop => Next::Stop,
        Next::At(n) if !checked && n > src.len => next,
        _ => Next::Search,
    })
}

/// What becomes of an entry's data.
enum Dest {
    File(PathBuf),
    /// A file is already at the path: the entry was salvaged before if it
    /// has the same size and CRC-32.
    Present(PathBuf),
    Folder(PathBuf),
    Drop(Loss),
}

fn salvage_one(
    src: &mut Source,
    h: &Header,
    out: &Path,
    keep_free: u64,
    done: &mut Salvaged,
    written: &mut Vec<Written>,
    index: &mut IndexCache,
) -> Result<Next> {
    let lose = |done: &mut Salvaged, why: Loss| {
        done.lost.push(Lost {
            unnamed: false,
            name: h.name.clone(),
            at: h.at,
            why,
        })
    };
    // Sizes the local header gives. With a data descriptor most writers
    // leave them zero and put the real ones after the data.
    let sized = !h.descriptor() || h.csize != 0;
    let after = |src: &mut Source, end: u64| -> Result<u64> {
        Ok(if h.descriptor() {
            end.saturating_add(skip_descriptor(src, end)?)
        } else {
            end
        })
    };

    if h.flags & 1 != 0 || h.method == 99 {
        lose(done, Loss::Encrypted);
        return Ok(match sized {
            true => Next::At(after(src, h.data_end())?),
            false => Next::Search,
        });
    }
    let decoder = match h.method {
        0 => None,
        8 => Some(Decoder::Deflate(flate2::Decompress::new(false))),
        12 => Some(Decoder::Bzip2(bzip2::Decompress::new(false))),
        93 => Some(Decoder::zstd()?),
        other => {
            lose(done, Loss::Method(other));
            return Ok(match sized {
                true => Next::At(after(src, h.data_end())?),
                false => Next::Search,
            });
        }
    };

    let dest = destination(h, out);
    let part = match &dest {
        Dest::File(path) => {
            let need = keep_free.saturating_add(if sized { h.usize } else { 0 });
            let free = fsutil::available_space(out)?;
            if free < need {
                let past_eof = h.csize > src.len.saturating_sub(h.data_start);
                let usize_damaged = sized
                    && ((h.csize == 0 && h.usize > 0)
                        || (h.method == 0 && (h.usize != h.csize || past_eof))
                        || index.record_for(src, h)?.is_some_and(|r| r.size != h.usize));
                if usize_damaged {
                    let (mut why, next) = if past_eof {
                        (Loss::Cut, Next::Stop)
                    } else {
                        (Loss::Decode, Next::At(after(src, h.data_end())?))
                    };
                    let next = after_lost(src, h, next, &mut why, index)?;
                    lose(done, why);
                    return Ok(next);
                }
                bail!(
                    "{} has {} free, and writing '{}' would leave less than the {} to keep \
                     free. {} files were salvaged before it; the archive was not modified",
                    out.display(),
                    engine::human(free),
                    h.name,
                    engine::human(keep_free),
                    done.files
                );
            }
            let part = part_path(path);
            // Folders made for an entry that then fails are taken away
            // again, so a cut entry leaves nothing behind.
            let parent = path.parent().unwrap_or(out);
            let made = parent
                .ancestors()
                .take_while(|a| a.starts_with(out) && fs::symlink_metadata(a).is_err())
                .last()
                .map(Path::to_path_buf);
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
            match platform::create_new_no_follow(&part) {
                Ok(f) => Ok(Some((part, f, made))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(part),
                Err(e) => return Err(e).with_context(|| format!("creating {}", part.display())),
            }
        }
        _ => Ok(None),
    };
    let (dest, part) = match (dest, part) {
        (Dest::File(_), Err(left)) => (Dest::Drop(Loss::PartLeft(left)), None),
        (d, part) => (d, part.unwrap_or(None)),
    };
    let mut part = part;
    let drop_part = |part: &mut Option<(PathBuf, File, Option<PathBuf>)>| {
        if let Some((p, f, made)) = part.take() {
            drop(f);
            discard(&p, made.as_deref());
        }
    };

    let sink = part.as_ref().map(|(_, f, _)| f);
    let result = match decode(src, h, sized, decoder, sink, index) {
        Ok(r) => r,
        Err(e) => {
            drop_part(&mut part);
            return Err(e);
        }
    };
    let (next, failed, size, crc) = match result {
        Ok((end, size, crc)) => (Next::At(end), None, size, crc),
        Err(Fail { why, end }) => {
            let next = match (&why, end) {
                (Loss::Cut, _) => Next::Stop,
                (_, Some(end)) => Next::At(end),
                (_, None) => Next::Search,
            };
            (next, Some(why), 0, 0)
        }
    };

    match (dest, failed) {
        (_, Some(why)) => {
            drop_part(&mut part);
            lose(done, why);
        }
        (Dest::Drop(why), None) => lose(done, why),
        (Dest::Present(path), None) => {
            if same_file_there(&path, size, crc)? {
                done.already += 1;
            } else {
                lose(done, Loss::Exists);
            }
        }
        (Dest::Folder(path), None) => {
            if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
                lose(done, Loss::Exists);
            } else {
                fs::create_dir_all(&path)
                    .with_context(|| format!("creating {}", path.display()))?;
                done.folders += 1;
            }
        }
        (Dest::File(path), None) => {
            let (p, f, made) = part.take().expect("a file entry has its part file");
            src.mark.give(&f, &p);
            if let Some(t) = h.mtime {
                let _ = f.set_modified(t);
            }
            // Only a checked file gets its own name, and only once its
            // bytes are on disk. Windows renames no file that is open.
            let synced = f.sync_data();
            drop(f);
            if let Err(e) = synced {
                discard(&p, made.as_deref());
                return Err(e).with_context(|| format!("writing {}", p.display()));
            }
            match platform::rename_no_replace(&p, &path) {
                Ok(()) => {
                    done.files += 1;
                    done.bytes += size;
                    written.push(Written {
                        name: h.name.clone(),
                        at: h.at,
                        path,
                        size,
                        crc,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    discard(&p, made.as_deref());
                    lose(done, Loss::Exists);
                }
                Err(e) => {
                    discard(&p, made.as_deref());
                    return Err(e).with_context(|| format!("renaming {}", p.display()));
                }
            }
        }
    }
    Ok(next)
}

/// Whether the regular file at `path` has `size` bytes whose CRC-32 is
/// `crc`: the entry, as an earlier salvage into this folder wrote it.
fn same_file_there(path: &Path, size: u64, crc: u32) -> Result<bool> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size) {
        return Ok(false);
    }
    let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hash = crc32fast::Hasher::new();
    let mut buf = vec![0; CHUNK];
    let mut read = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        hash.update(&buf[..n]);
        read += n as u64;
    }
    Ok(read == size && hash.finalize() == crc)
}

/// A file this run salvaged, as its local header and data gave it.
struct Written {
    name: String,
    at: u64,
    path: PathBuf,
    size: u64,
    crc: u32,
}

/// What a central directory record says of an entry that its local header
/// does not: the Unix mode, when a Unix or macOS writer recorded one, and
/// the time in UTC, which 7-Zip records only here.
struct Record {
    name: String,
    crc: u32,
    csize: u64,
    size: u64,
    offset: u64,
    mode: Option<u32>,
    ntfs_mtime: Option<SystemTime>,
}

impl Record {
    fn location(&self) -> (u64, &str) {
        (self.offset, &self.name)
    }
}

struct IndexCache {
    first: u64,
    /// Where the index starts, once `records` are read.
    at: u64,
    records: Option<Vec<Record>>,
}

impl IndexCache {
    fn new(first: u64) -> Self {
        Self {
            first,
            at: 0,
            records: None,
        }
    }

    fn load(&mut self, src: &mut Source) -> Result<&[Record]> {
        Ok(match self.records {
            Some(ref r) => r,
            None => {
                let (at, mut records) = reachable_index(src, self.first)?;
                self.at = at;
                // Keep the first record for a repeated offset and name, even
                // when it contradicts an empty descriptor. Most indexes are
                // already in local header order.
                records.sort_by(|a, b| a.location().cmp(&b.location()));
                self.records.insert(records)
            }
        })
    }

    /// Where the entry after the one at `at` starts, or the index after the
    /// last one. None when the index does not list the entry at `at`: it may
    /// be another archive's, such as a ZIP stored in this one.
    fn next_after(&mut self, src: &mut Source, at: u64) -> Result<Option<u64>> {
        let records = self.load(src)?;
        let i = records.partition_point(|r| r.offset < at);
        if records.get(i).is_none_or(|r| r.offset != at) {
            return Ok(None);
        }
        let next = records[i..].iter().map(|r| r.offset).find(|&o| o > at);
        Ok(Some(next.unwrap_or(self.at)).filter(|&n| n > at))
    }

    fn record_for(&mut self, src: &mut Source, h: &Header) -> Result<Option<&Record>> {
        let records = self.load(src)?;
        let key = (h.at, h.name.as_str());
        let i = records.partition_point(|r| r.location() < key);
        Ok(records.get(i).filter(|r| r.location() == key))
    }

    fn confirms_empty(&mut self, src: &mut Source, h: &Header) -> Result<Option<bool>> {
        Ok(self
            .record_for(src, h)?
            .map(|r| r.csize == 0 && r.size == 0 && r.crc == 0))
    }
}

/// Reads the central directory reachable from the end of `src`, when the
/// archive is single-disk and its end record is intact, and where it starts.
fn reachable_index(src: &mut Source, first: u64) -> Result<(u64, Vec<Record>)> {
    const LOC64: [u8; 4] = *b"PK\x06\x07";
    const MAX_TAIL: u64 = 22 + 0xFFFF;
    let tail_len = src.len.min(MAX_TAIL) as usize;
    if tail_len < 22 {
        return Ok((0, Vec::new()));
    }
    let base = src.len - tail_len as u64;
    let mut tail = vec![0; tail_len];
    let n = src.read_at(base, &mut tail)?;
    tail.truncate(n);
    for i in (0..=tail.len().saturating_sub(22)).rev() {
        if !tail[i..].starts_with(&END) {
            continue;
        }
        let u16_ = |o: usize| u16::from_le_bytes([tail[i + o], tail[i + o + 1]]);
        if i + 22 + usize::from(u16_(20)) != tail.len() {
            continue;
        }
        let eocd_at = base + i as u64;
        let (disk, cd_disk) = (u16_(4), u16_(6));
        if (disk != 0 && disk != 0xFFFF) || (cd_disk != 0 && cd_disk != 0xFFFF) {
            return Ok((0, Vec::new()));
        }
        let mut cd_size = u64::from(u32_at(&tail, i + 12).expect("in EOCD"));
        let mut cd_off = u64::from(u32_at(&tail, i + 16).expect("in EOCD"));
        if eocd_at >= 20
            && (cd_off == 0xFFFF_FFFF
                || cd_size == 0xFFFF_FFFF
                || disk == 0xFFFF
                || cd_disk == 0xFFFF)
        {
            let mut loc = [0; 20];
            if src.read_at(eocd_at - 20, &mut loc)? == 20 && loc.starts_with(&LOC64) {
                let loc_off = u64_at(&loc, 8).expect("in ZIP64 locator");
                for z64_at in [loc_off, loc_off.saturating_add(first)] {
                    let mut z64 = [0; 56];
                    if src.read_at(z64_at, &mut z64)? == 56 && z64.starts_with(&END64) {
                        if u32_at(&z64, 16) != Some(0) || u32_at(&z64, 20) != Some(0) {
                            return Ok((0, Vec::new()));
                        }
                        cd_size = u64_at(&z64, 40).expect("in ZIP64 EOCD");
                        cd_off = u64_at(&z64, 48).expect("in ZIP64 EOCD");
                        break;
                    }
                }
            }
        }
        for cand in [
            cd_off,
            eocd_at.saturating_sub(cd_size),
            cd_off.saturating_add(first),
        ] {
            if cand >= eocd_at {
                continue;
            }
            let mut sig = [0; 4];
            if src.read_at(cand, &mut sig)? == 4 && sig == CENTRAL {
                let delta = cand.saturating_sub(cd_off);
                let mut records = central_records(src, cand)?;
                for r in &mut records {
                    r.offset = r.offset.saturating_add(delta);
                }
                return Ok((cand, records));
            }
        }
        return Ok((0, Vec::new()));
    }
    Ok((0, Vec::new()))
}

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

/// The central directory records from `at` on that are all in the file.
/// A cut directory gives the ones before the cut.
fn central_records(src: &mut Source, mut at: u64) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    loop {
        let mut fixed = [0; 46];
        if src.read_at(at, &mut fixed)? < 46 || !fixed.starts_with(&CENTRAL) {
            return Ok(records);
        }
        let u16_ = |o: usize| usize::from(u16::from_le_bytes([fixed[o], fixed[o + 1]]));
        let u32_ = |o| u32_at(&fixed, o).expect("in the fixed record");
        let (name_len, extra_len, comment_len) = (u16_(28), u16_(30), u16_(32));
        let mut var = vec![0; name_len + extra_len];
        if src.read_at(at + 46, &mut var)? < var.len() {
            return Ok(records);
        }
        let mut csize = u64::from(u32_(20));
        let mut size = u64::from(u32_(24));
        let mut offset = u64::from(u32_(42));
        let raw_name = &var[..name_len];
        let mut name = decode_name(raw_name, u16_(8) as u16);
        let mut mtime = None;
        let mut extra = &var[name_len..];
        while extra.len() >= 4 {
            let id = u16::from_le_bytes([extra[0], extra[1]]);
            let len = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
            let Some(field) = extra.get(4..4 + len) else {
                break;
            };
            if id == 0x0001 {
                let mut o = 0;
                if size == 0xFFFF_FFFF
                    && let Some(v) = u64_at(field, o)
                {
                    size = v;
                    o += 8;
                }
                if csize == 0xFFFF_FFFF
                    && let Some(v) = u64_at(field, o)
                {
                    csize = v;
                    o += 8;
                }
                if offset == 0xFFFF_FFFF
                    && let Some(v) = u64_at(field, o)
                {
                    offset = v;
                }
            } else if id == 0x000a {
                mtime = ntfs_mtime(field);
            } else if id == 0x7075
                && let Some(unicode) = unicode_path(field, raw_name)
            {
                name = unicode;
            }
            extra = &extra[4 + len..];
        }
        // The high byte of "version made by" is the system: 3 is Unix,
        // 19 is macOS, whose mode sits in the high half of the external
        // attributes.
        let host = fixed[5];
        let mode = u32_(38) >> 16;
        records.push(Record {
            name,
            crc: u32_(16),
            csize,
            size,
            offset,
            mode: (matches!(host, 3 | 19) && mode != 0).then_some(mode),
            ntfs_mtime: mtime,
        });
        at += (46 + name_len + extra_len + comment_len) as u64;
    }
}

fn records_by_file(records: &[Record]) -> HashMap<(&str, u32, u64), &Record> {
    let mut by_file = HashMap::with_capacity(records.len());
    for r in records {
        // A later duplicate must not supply a mode the first record lacked.
        by_file.entry((r.name.as_str(), r.crc, r.size)).or_insert(r);
    }
    by_file
}

// The file may have grown since it was written. One extra byte lets
// link_target refuse it instead of making a link to a truncated path.
fn read_link_bytes(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(platform::MAX_LINK_TARGET as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Gives the files this run wrote what the central directory records of
/// them: a symbolic link is made in place of the file that holds its
/// target, under the rules extraction follows, and a regular file gets its
/// time in UTC and its permission bits. A record applies to a file only with the same name,
/// CRC-32 and size, so a damaged or foreign record changes nothing.
fn apply_records(records: &[Record], written: Vec<Written>, done: &mut Salvaged) -> Result<()> {
    if written.is_empty() || records.is_empty() {
        return Ok(());
    }
    let by_file = records_by_file(records);
    for w in written {
        let Some(record) = by_file.get(&(w.name.as_str(), w.crc, w.size)) else {
            continue;
        };
        // Before the mode, which may leave the file read-only.
        if let Some(t) = record.ntfs_mtime
            && let Ok(f) = platform::open_existing_no_follow(&w.path)
        {
            let _ = f.set_modified(t);
        }
        let Some(mode) = record.mode else {
            continue;
        };
        match mode & S_IFMT {
            S_IFLNK => {
                let target = engine::check_link_target_len(w.size).and_then(|()| {
                    let bytes = File::open(&w.path)
                        .and_then(read_link_bytes)
                        .with_context(|| format!("reading {}", w.path.display()))?;
                    engine::link_target(Some(bytes))
                });
                // The file holds the link's target, not the entry: it is
                // taken away whether the link can be made or not.
                fs::remove_file(&w.path)
                    .with_context(|| format!("removing {}", w.path.display()))?;
                done.files -= 1;
                done.bytes -= w.size;
                let made = target.and_then(|t| {
                    platform::create_salvaged_symlink(&w.path, &t)
                        .and_then(|()| platform::flush_renamed(&w.path))
                        .with_context(|| format!("creating the link {}", w.path.display()))
                });
                match made {
                    Ok(()) => done.links += 1,
                    Err(e) => done.lost.push(Lost {
                        unnamed: false,
                        name: w.name,
                        at: w.at,
                        why: Loss::Link(format!("{e:#}")),
                    }),
                }
            }
            S_IFREG | 0 => platform::set_mode_no_follow(&w.path, mode & 0o777)
                .with_context(|| format!("setting the permissions of {}", w.path.display()))?,
            _ => {}
        }
    }
    Ok(())
}

/// Removes a part file, and the folders up to `made` that were created for
/// it, as far as they are empty.
fn discard(part: &Path, made: Option<&Path>) {
    let _ = fs::remove_file(part);
    if let Some(top) = made {
        for dir in part.ancestors().skip(1) {
            if fs::remove_dir(dir).is_err() || dir == top {
                break;
            }
        }
    }
}

/// Where an entry goes, or why it cannot. Names follow the same rules as an
/// extraction's: nothing outside the output folder, nothing the system
/// cannot create, and never through a link.
fn destination(h: &Header, out: &Path) -> Dest {
    let folder = h.name.ends_with('/') || h.name.ends_with('\\');
    let Some(rel) = safe_path(&h.name) else {
        return Dest::Drop(Loss::Name(
            "its name would be written outside the output folder",
        ));
    };
    if let Some(why) = rel
        .iter()
        .find_map(|part| platform::name_problem(&part.to_string_lossy()))
    {
        return Dest::Drop(Loss::Name(why));
    }
    let path = out.join(&rel);
    if platform::path_len(&path) > platform::MAX_PATH_LEN {
        return Dest::Drop(Loss::Name(
            "its full path would be longer than this system allows",
        ));
    }
    for parent in rel.ancestors().skip(1) {
        if parent.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(out.join(parent)) {
            Ok(m) if m.is_symlink() => {
                return Dest::Drop(Loss::Name(
                    "a link is on the way to its path in the output folder",
                ));
            }
            Ok(m) if !m.is_dir() => return Dest::Drop(Loss::Exists),
            _ => {}
        }
    }
    if folder {
        return Dest::Folder(path);
    }
    match fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => Dest::Present(path),
        Ok(_) => Dest::Drop(Loss::Exists),
        Err(_) => Dest::File(path),
    }
}

/// An entry that could not be salvaged, and where its data ends if known.
struct Fail {
    why: Loss,
    end: Option<u64>,
}

/// Decodes `h`'s data into `sink`, checking its CRC-32 and sizes. Returns
/// where the next header should start, the entry's size and its CRC-32.
/// A failed read, write or memory allocation stops the run.
fn decode(
    src: &mut Source,
    h: &Header,
    sized: bool,
    decoder: Option<Decoder>,
    sink: Option<&File>,
    index: &mut IndexCache,
) -> Result<Result<(u64, u64, u32), Fail>> {
    let got = match decoder {
        Some(d) => compressed(src, h.data_start, sized.then_some(h.csize), sink, d)?,
        None if sized => stored(src, h.data_start, h.csize, sink)?,
        None => return stored_to_descriptor(src, h, sink, index),
    };
    // Past the data of an entry whose values cannot be checked, the
    // descriptor is skipped by its layout alone.
    let past = |src: &mut Source, end: u64| -> Result<u64> {
        Ok(match h.descriptor() {
            true => end.saturating_add(skip_descriptor(src, end)?),
            false => end,
        })
    };
    let got = match got {
        Ok(got) => got,
        Err(Fail { why, end }) => {
            let end = match end {
                Some(e) => Some(past(src, e)?),
                None => None,
            };
            return Ok(Err(Fail { why, end }));
        }
    };
    // A stream that ends before the size its header gives leaves
    // bytes that belong to no entry. Its CRC-32 may still match, but the
    // header and data disagree, which is damage.
    let end = match sized {
        true => h.data_end(),
        false => h.data_start + got.csize,
    };
    if sized && got.csize != h.csize {
        return Ok(Err(Fail {
            why: Loss::Decode,
            end: Some(past(src, end)?),
        }));
    }
    let (crc, usize, next) = if h.descriptor() {
        match descriptor_at(src, end, &got, h.zip64)? {
            Some(len) => (got.crc, got.usize, end.saturating_add(len)),
            None => {
                let mut sig = [0; 4];
                let signed = src.read_at(end, &mut sig)? == 4 && sig == DESCRIPTOR;
                let need = u64::from(if signed { 4u8 } else { 0 })
                    + if h.zip64 || got.csize > u32::MAX as u64 || got.usize > u32::MAX as u64 {
                        20
                    } else {
                        12
                    };
                let truncated = src.len.saturating_sub(end) < need;
                return Ok(Err(Fail {
                    why: if truncated { Loss::Cut } else { Loss::Checksum },
                    end: if truncated {
                        None
                    } else {
                        Some(past(src, end)?)
                    },
                }));
            }
        }
    } else {
        (h.crc, h.usize, end)
    };
    if got.crc != crc || got.usize != usize {
        return Ok(Err(Fail {
            why: Loss::Checksum,
            end: Some(next),
        }));
    }
    Ok(Ok((next, got.usize, got.crc)))
}

/// What came out of an entry's data.
struct Got {
    crc: u32,
    csize: u64,
    usize: u64,
}

fn put(sink: Option<&File>, bytes: &[u8]) -> Result<()> {
    if let Some(mut f) = sink {
        f.write_all(bytes).context("writing a salvaged file")?;
    }
    Ok(())
}

fn stored(
    src: &mut Source,
    start: u64,
    len: u64,
    sink: Option<&File>,
) -> Result<Result<Got, Fail>> {
    let mut crc = crc32fast::Hasher::new();
    let mut buf = vec![0; CHUNK];
    let mut done = 0;
    while done < len {
        let want = (len - done).min(CHUNK as u64) as usize;
        let n = src.read_at(start + done, &mut buf[..want])?;
        if n == 0 {
            return Ok(Err(Fail {
                why: Loss::Cut,
                end: None,
            }));
        }
        crc.update(&buf[..n]);
        put(sink, &buf[..n])?;
        done += n as u64;
    }
    Ok(Ok(Got {
        crc: crc.finalize(),
        csize: len,
        usize: len,
    }))
}

/// A stored entry whose size is only in the data descriptor after it. Its
/// end is the first descriptor signature whose CRC-32 and sizes match the
/// bytes before it, which a signature that is part of the data cannot do
/// short of a CRC collision. When none does, the first one whose sizes
/// alone match is where damaged data ends.
fn stored_to_descriptor(
    src: &mut Source,
    h: &Header,
    sink: Option<&File>,
    index: &mut IndexCache,
) -> Result<Result<(u64, u64, u32), Fail>> {
    const AHEAD: usize = 24;
    let start = h.data_start;
    let mut crc = crc32fast::Hasher::new();
    let mut buf = vec![0; CHUNK + AHEAD];
    let mut pos = start;
    let mut sized_only = None;
    loop {
        let n = src.read_at(pos, &mut buf)?;
        let last = n < buf.len();
        let scan = if last { n } else { CHUNK };
        let mut hashed = 0;
        for i in 0..scan {
            let signed = buf[i..n].starts_with(&DESCRIPTOR);
            let at_eof = |len: usize| last && i + len == n;
            let next_sig = |len: usize| {
                i + len + 4 <= n && buf[i + len] == b'P' && is_next_signature(&buf[i + len..n])
            };
            let has_unsigned = at_eof(12) || next_sig(12) || at_eof(20) || next_sig(20);
            if !signed && !has_unsigned {
                continue;
            }
            crc.update(&buf[hashed..i]);
            put(sink, &buf[hashed..i])?;
            hashed = i;
            let size = pos + i as u64 - start;
            let got = Got {
                crc: crc.clone().finalize(),
                csize: size,
                usize: size,
            };
            if signed && let Some(len) = descriptor_fields(&buf[i + 4..n], &got, h.zip64) {
                return Ok(Ok((start + size + 4 + len as u64, size, got.crc)));
            }
            if has_unsigned
                && let Some(len) =
                    unsigned_descriptor_len(&buf[i..n], &got, h.zip64, at_eof, next_sig)
            {
                if size > 0 {
                    return Ok(Ok((start + size + len as u64, size, got.crc)));
                }
                if plausible_after(src, start + len as u64)?
                    && match index.confirms_empty(src, h)? {
                        Some(true) => true,
                        Some(false) => false,
                        None => h.name.ends_with('/') || h.name.ends_with('\\'),
                    }
                {
                    return Ok(Ok((start + len as u64, 0, 0)));
                }
            }
            if sized_only.is_none() {
                sized_only = if signed
                    && let Some(stored) = u32_at(&buf[i + 4..n], 0)
                    && let Some(len) =
                        descriptor_fields(&buf[i + 4..n], &Got { crc: stored, ..got }, h.zip64)
                {
                    Some(start + size + 4 + len as u64)
                } else if has_unsigned
                    && size > 0
                    && let Some(stored) = u32_at(&buf[i..n], 0)
                    && let Some(len) = unsigned_descriptor_len(
                        &buf[i..n],
                        &Got { crc: stored, ..got },
                        h.zip64,
                        at_eof,
                        next_sig,
                    )
                {
                    Some(start + size + len as u64)
                } else {
                    None
                };
            }
        }
        crc.update(&buf[hashed..scan]);
        put(sink, &buf[hashed..scan])?;
        pos += scan as u64;
        if last {
            return Ok(Err(Fail {
                why: if sized_only.is_some() {
                    Loss::Checksum
                } else {
                    Loss::Cut
                },
                end: sized_only,
            }));
        }
    }
}

/// Whether `at` starts a plausible next ZIP header, index record, or clean EOF.
fn plausible_after(src: &mut Source, at: u64) -> Result<bool> {
    if at == src.len {
        return Ok(true);
    }
    let mut b = [0; 56];
    let n = src.read_at(at, &mut b)?;
    let b = &b[..n];
    let u16_ = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    if b.starts_with(&LOCAL) {
        if !plausible(b) {
            return Ok(false);
        }
        let need = 30 + u64::from(u16_(26)) + u64::from(u16_(28));
        return Ok(src.len - at >= need);
    }
    if b.starts_with(&CENTRAL) {
        if n < 46 {
            return Ok(false);
        }
        let ok = (u16_(6) & 0xFF) <= 63 && matches!(u16_(10), 0..=20 | 93..=99) && u16_(28) > 0;
        let need = 46 + u64::from(u16_(28)) + u64::from(u16_(30)) + u64::from(u16_(32));
        return Ok(ok && src.len - at >= need);
    }
    if b.starts_with(&END) {
        return Ok(n >= 22 && at + 22 + u64::from(u16_(20)) == src.len);
    }
    if b.starts_with(&END64) {
        return Ok(n >= 56
            && u64_at(b, 4)
                .and_then(|s| s.checked_add(12))
                .is_some_and(|need| need >= 56 && src.len - at >= need));
    }
    Ok(false)
}

enum Decoder {
    Deflate(flate2::Decompress),
    Bzip2(bzip2::Decompress),
    Zstd {
        decoder: zstd::stream::raw::Decoder<'static>,
        consumed: u64,
        produced: u64,
        frame_start: bool,
    },
}

enum Step {
    More,
    FrameEnd,
    End,
    Invalid,
}

impl Decoder {
    fn zstd() -> Result<Self> {
        use zstd::stream::raw::{self, DParameter};

        // Match the normal ZIP reader's libzstd streaming limit of 128 MiB.
        let mut decoder = raw::Decoder::new().context("creating the Zstandard decoder")?;
        decoder
            .set_parameter(DParameter::WindowLogMax(27))
            .context("limiting the Zstandard window")?;
        Ok(Self::Zstd {
            decoder,
            consumed: 0,
            produced: 0,
            frame_start: true,
        })
    }

    // Only bytes the decoder consumed count. The input buffer can already
    // hold the descriptor and the next local header when the stream ends.
    fn totals(&self) -> (u64, u64) {
        match self {
            Self::Deflate(d) => (d.total_in(), d.total_out()),
            Self::Bzip2(d) => (d.total_in(), d.total_out()),
            Self::Zstd {
                consumed, produced, ..
            } => (*consumed, *produced),
        }
    }

    fn step(&mut self, input: &[u8], output: &mut [u8]) -> Result<Step> {
        Ok(match self {
            Self::Deflate(d) => match d.decompress(input, output, flate2::FlushDecompress::None) {
                Ok(flate2::Status::StreamEnd) => Step::End,
                Ok(_) => Step::More,
                Err(_) => Step::Invalid,
            },
            Self::Bzip2(d) => match d.decompress(input, output) {
                Ok(bzip2::Status::StreamEnd) => Step::End,
                Ok(bzip2::Status::MemNeeded) => bail!("not enough memory to decode a Bzip2 entry"),
                Ok(_) => Step::More,
                Err(_) => Step::Invalid,
            },
            Self::Zstd {
                decoder,
                consumed,
                produced,
                frame_start,
            } => {
                use zstd::stream::raw::Operation;

                // Feed the magic separately. A complete frame in one call can
                // take libzstd's single-pass path around its window check.
                let input = if *frame_start {
                    &input[..input.len().min(4)]
                } else {
                    input
                };
                let status = match decoder.run_on_buffers(input, output) {
                    Ok(s) => s,
                    Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                        return Err(e).context("decoding a Zstandard entry");
                    }
                    Err(_) => return Ok(Step::Invalid),
                };
                // libzstd consumes skippable frames too, without producing output.
                *consumed += status.bytes_read as u64;
                *produced += status.bytes_written as u64;
                *frame_start = status.remaining == 0;
                if *frame_start {
                    Step::FrameEnd
                } else {
                    Step::More
                }
            }
        })
    }
}

/// With no size, only another frame signature extends the entry. If the
/// magic straddles a chunk boundary, peek at it without advancing the decoder.
fn zstd_frame_follows(src: &mut Source, at: u64, buffered: &[u8]) -> Result<bool> {
    use zstd::zstd_safe::{MAGIC_SKIPPABLE_MASK, MAGIC_SKIPPABLE_START, MAGICNUMBER};

    let magic = match u32_at(buffered, 0) {
        Some(magic) => magic,
        None => {
            let mut bytes = [0; 4];
            if src.read_at(at, &mut bytes)? < 4 {
                return Ok(false);
            }
            u32::from_le_bytes(bytes)
        }
    };
    Ok(magic == MAGICNUMBER || magic & MAGIC_SKIPPABLE_MASK == MAGIC_SKIPPABLE_START)
}

fn compressed(
    src: &mut Source,
    start: u64,
    limit: Option<u64>,
    sink: Option<&File>,
    mut decoder: Decoder,
) -> Result<Result<Got, Fail>> {
    let mut crc = crc32fast::Hasher::new();
    let mut input = vec![0; CHUNK];
    let mut output = vec![0; CHUNK];
    let (mut have, mut used) = (0, 0);
    let mut read = 0u64;
    let mut eof = false;
    loop {
        if used == have && !eof {
            let want = limit.map_or(CHUNK as u64, |l| (l - read).min(CHUNK as u64)) as usize;
            let n = match want {
                0 => 0,
                w => src.read_at(start + read, &mut input[..w])?,
            };
            read += n as u64;
            (have, used) = (n, 0);
            eof = n == 0;
        }
        let (was_in, was_out) = decoder.totals();
        let step = decoder.step(&input[used..have], &mut output)?;
        if matches!(step, Step::Invalid) {
            return Ok(Err(Fail {
                why: Loss::Decode,
                end: limit.map(|l| start.saturating_add(l)),
            }));
        }
        let (csize, usize) = decoder.totals();
        let took = (csize - was_in) as usize;
        let made = (usize - was_out) as usize;
        used += took;
        crc.update(&output[..made]);
        put(sink, &output[..made])?;
        let finished = match step {
            Step::FrameEnd => match limit {
                Some(len) => csize == len,
                None => !zstd_frame_follows(src, start + csize, &input[used..have])?,
            },
            Step::End => true,
            Step::More | Step::Invalid => false,
        };
        if finished {
            return Ok(Ok(Got {
                crc: crc.finalize(),
                csize,
                usize,
            }));
        }
        if took == 0 && made == 0 && (eof || used < have) {
            // Out of input before the stream ended: the file ends, or the
            // entry does where its header says while the stream goes on.
            let cut = eof && limit.is_none_or(|l| read < l);
            return Ok(Err(Fail {
                why: if cut { Loss::Cut } else { Loss::Decode },
                end: limit.map(|l| start.saturating_add(l)),
            }));
        }
    }
}

/// The data descriptor that should be at `at`, if it matches `got`, and its
/// length.
fn descriptor_at(src: &mut Source, at: u64, got: &Got, zip64: bool) -> Result<Option<u64>> {
    let mut b = [0; 24];
    let n = src.read_at(at, &mut b)?;
    let b = &b[..n];
    if let Some(rest) = b.strip_prefix(&DESCRIPTOR)
        && let Some(len) = descriptor_fields(rest, got, zip64)
    {
        return Ok(Some((4 + len) as u64));
    }
    Ok(descriptor_fields(b, got, zip64).map(|len| len as u64))
}

fn is_next_signature(b: &[u8]) -> bool {
    b.get(..4)
        .is_some_and(|s| [LOCAL, CENTRAL, END, END64].iter().any(|sig| s == sig))
}

fn short_matches(b: &[u8], got: &Got) -> bool {
    u32_at(b, 0) == Some(got.crc)
        && u32_at(b, 4).map(u64::from) == Some(got.csize)
        && u32_at(b, 8).map(u64::from) == Some(got.usize)
}

fn long_matches(b: &[u8], got: &Got) -> bool {
    u32_at(b, 0) == Some(got.crc)
        && u64_at(b, 4) == Some(got.csize)
        && u64_at(b, 12) == Some(got.usize)
}

fn unsigned_descriptor_len(
    fields: &[u8],
    got: &Got,
    zip64: bool,
    at_eof: impl Fn(usize) -> bool,
    next_sig: impl Fn(usize) -> bool,
) -> Option<usize> {
    let order = if zip64 { [20, 12] } else { [12, 20] };
    for len in order {
        let matched = match len {
            20 => (at_eof(20) || next_sig(20)) && long_matches(fields, got),
            12 => {
                let end_ok = if zip64 && got.usize == 0 {
                    next_sig(12)
                } else {
                    at_eof(12) || next_sig(12)
                };
                end_ok && short_matches(fields, got)
            }
            _ => false,
        };
        if matched {
            return Some(len);
        }
    }
    None
}

/// The length of the descriptor fields in `b` (after any signature) when
/// they hold `got`'s CRC-32 and sizes, in the 32-bit or the ZIP64 layout.
fn descriptor_fields(b: &[u8], got: &Got, zip64: bool) -> Option<usize> {
    let short = || short_matches(b, got).then_some(12);
    let long = || long_matches(b, got).then_some(20);
    match zip64 {
        true => long().or_else(|| {
            // A truncated 20-byte ZIP64 descriptor has 0 in bytes 8..12 (high
            // half of csize) whenever csize fits in 32 bits, so it can only
            // match the 12-byte layout when usize is 0.
            let unambiguous = got.usize != 0 || b.get(12..).is_some_and(is_next_signature);
            unambiguous.then(short).flatten()
        }),
        false => short().or_else(long),
    }
}

/// How many bytes a data descriptor at `at` takes, for an entry whose
/// values cannot be checked against it: the layout after which a header
/// signature follows, or the usual one.
fn skip_descriptor(src: &mut Source, at: u64) -> Result<u64> {
    let mut b = [0; 28];
    let n = src.read_at(at, &mut b)?;
    let b = &b[..n];
    let signed = b.starts_with(&DESCRIPTOR);
    let lens: &[usize] = if signed { &[16, 24, 12, 20] } else { &[12, 20] };
    for &len in lens {
        if b.get(len..).is_some_and(is_next_signature) {
            return Ok(len as u64);
        }
    }
    Ok(lens[0] as u64)
}

struct Header {
    at: u64,
    flags: u16,
    method: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    zip64: bool,
    name: String,
    data_start: u64,
    mtime: Option<SystemTime>,
}

impl Header {
    fn descriptor(&self) -> bool {
        self.flags & 8 != 0
    }

    /// Where the data ends by the header's size. A ZIP64 size near 2^64
    /// would wrap past it and send the scan back to an earlier offset, so
    /// it stops at the largest offset instead, which reads as past the end.
    fn data_end(&self) -> u64 {
        self.data_start.saturating_add(self.csize)
    }
}

enum Parsed {
    Header(Header),
    /// The archive ends inside the header; the name, if it got that far.
    Cut(Option<String>),
}

/// Info-ZIP's Unicode path extra field (`0x7075`), valid while the CRC-32 of
/// the raw name beside it matches.
fn unicode_path(field: &[u8], raw_name: &[u8]) -> Option<String> {
    if field.first() == Some(&1)
        && field.len() > 5
        && u32_at(field, 1) == Some(crc32fast::hash(raw_name))
        && let Ok(s) = std::str::from_utf8(&field[5..])
    {
        Some(s.to_string())
    } else {
        None
    }
}

fn read_header(src: &mut Source, at: u64) -> Result<Parsed> {
    let mut fixed = [0; 30];
    if src.read_at(at, &mut fixed)? < 30 {
        return Ok(Parsed::Cut(None));
    }
    let u16_ = |o| u16::from_le_bytes([fixed[o], fixed[o + 1]]);
    let u32_ = |o| u32_at(&fixed, o).expect("in the fixed header");
    let (flags, method) = (u16_(6), u16_(8));
    let (time, date) = (u16_(10), u16_(12));
    let crc = u32_(14);
    let (mut csize, mut usize) = (u64::from(u32_(18)), u64::from(u32_(22)));
    let (name_len, extra_len) = (usize::from(u16_(26)), usize::from(u16_(28)));
    let mut var = vec![0; name_len + extra_len];
    let n = src.read_at(at + 30, &mut var)?;
    let raw_name = &var[..name_len.min(n)];
    let mut name = decode_name(raw_name, flags);
    if n < var.len() {
        return Ok(Parsed::Cut((n >= name_len).then_some(name)));
    }
    let mut zip64 = false;
    let dos = zip::DateTime::try_from_msdos(date, time).ok();
    let mut mtime = dos.and_then(fsutil::zip_time);
    let mut extra = &var[name_len..];
    while extra.len() >= 4 {
        let id = u16::from_le_bytes([extra[0], extra[1]]);
        let size = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
        let Some(field) = extra.get(4..4 + size) else {
            break;
        };
        match id {
            0x0001 => {
                zip64 = true;
                let (wide_u, wide_c) = (usize == 0xFFFF_FFFF, csize == 0xFFFF_FFFF);
                // The local header's ZIP64 field holds both sizes, the
                // uncompressed one first, though some writers put in only
                // the ones that overflow.
                if wide_u && let Some(v) = u64_at(field, 0) {
                    usize = v;
                }
                if wide_c {
                    let o = if wide_u || field.len() >= 16 { 8 } else { 0 };
                    if let Some(v) = u64_at(field, o) {
                        csize = v;
                    }
                }
            }
            // The extended timestamp, in UTC, as Info-ZIP writes it.
            0x5455 if field.first().is_some_and(|f| f & 1 != 0) => {
                if let Some(secs) = u32_at(field, 1) {
                    mtime = fsutil::zip_extended_time(secs, dos).or(mtime);
                }
            }
            // The Windows time, in UTC too, which some writers use in place
            // of the extended timestamp. `pack` does for a time that one
            // cannot hold.
            0x000a => mtime = ntfs_mtime(field).or(mtime),
            0x7075 => {
                if let Some(unicode) = unicode_path(field, raw_name) {
                    name = unicode;
                }
            }
            _ => {}
        }
        extra = &extra[4 + size..];
    }
    Ok(Parsed::Header(Header {
        at,
        flags,
        method,
        crc,
        csize,
        usize,
        zip64,
        name,
        data_start: at + 30 + (name_len + extra_len) as u64,
        mtime,
    }))
}

/// The modification time in an NTFS extra field: four reserved bytes, then
/// attributes, of which the first holds the file's times.
fn ntfs_mtime(field: &[u8]) -> Option<SystemTime> {
    let mut rest = field.get(4..)?;
    while rest.len() >= 4 {
        let tag = u16::from_le_bytes([rest[0], rest[1]]);
        let size = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
        let value = rest.get(4..4 + size)?;
        if tag == 1 {
            return fsutil::from_filetime(u64_at(value, 0)?);
        }
        rest = &rest[4 + size..];
    }
    None
}

/// A header found by searching rather than by following the one before it
/// has to look like one: a version and a method a writer uses, and a name.
fn plausible(fixed: &[u8]) -> bool {
    let u16_ = |o: usize| u16::from_le_bytes([fixed[o], fixed[o + 1]]);
    fixed.len() >= 30
        && fixed.starts_with(&LOCAL)
        && u16_(4) & 0xFF <= 63
        && matches!(u16_(8), 0..=20 | 93..=99)
        && u16_(26) > 0
}

/// The first local header at or after `from` that looks like one. One the
/// file ends inside is taken too, so it is listed as cut.
fn next_entry(src: &mut Source, from: u64) -> Result<Option<u64>> {
    find(src, from, |b| {
        b.starts_with(&LOCAL) && (b.len() < 30 || plausible(b))
    })
}

/// The start of a central directory or end record at or after `from`.
fn find_index(src: &mut Source, from: u64) -> Result<Option<u64>> {
    find(src, from, |b| {
        [CENTRAL, END, END64].iter().any(|s| b.starts_with(s))
    })
}

/// The first offset at or after `from` where `hit` holds for the bytes
/// there (30 of them, fewer at the end of the file).
fn find(src: &mut Source, from: u64, hit: impl Fn(&[u8]) -> bool) -> Result<Option<u64>> {
    const AHEAD: usize = 30;
    let mut buf = vec![0; CHUNK + AHEAD];
    let mut pos = from;
    loop {
        let n = src.read_at(pos, &mut buf)?;
        if n < 4 {
            return Ok(None);
        }
        let scan = if n == buf.len() { CHUNK } else { n - 3 };
        for i in 0..scan {
            if buf[i] == b'P' && hit(&buf[i..n.min(i + AHEAD)]) {
                return Ok(Some(pos + i as u64));
            }
        }
        if n < buf.len() {
            return Ok(None);
        }
        pos += CHUNK as u64;
    }
}

/// Where the entries start: at 0 in a plain ZIP, later behind a
/// self-extractor's program or a split archive's marker.
fn first_entry(src: &mut Source) -> Result<Option<u64>> {
    let mut sig = [0; 4];
    if src.read_at(0, &mut sig)? == 4 && sig == LOCAL {
        return Ok(Some(0));
    }
    next_entry(src, 0)
}

/// Names are UTF-8 when the header says so, and IBM code page 437
/// otherwise, as the ZIP format specifies. A name without the flag that is
/// valid UTF-8 stays UTF-8, as the zip crate reads it for every other
/// extraction, so a salvaged file gets the name it would have had.
fn decode_name(raw: &[u8], flags: u16) -> String {
    if flags & 0x800 != 0 {
        return String::from_utf8_lossy(raw).into_owned();
    }
    if let Ok(name) = std::str::from_utf8(raw) {
        return name.to_owned();
    }
    raw.iter()
        .map(|&b| match b {
            0..0x80 => char::from(b),
            _ => CP437_HIGH[usize::from(b - 0x80)],
        })
        .collect()
}

const CP437_HIGH: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', //
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', //
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', //
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', //
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', //
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀', //
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', //
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// The archive, read at offsets, with the volumes of a split set joined.
/// Its length is taken once, so a file still being written to is read as
/// it was when salvage began.
struct Source {
    reader: Reader,
    len: u64,
    /// The archive's download mark, which every salvaged file gets.
    mark: Mark,
    /// Keeps the volumes open for `reader`.
    _storage: Storage,
}

impl Source {
    /// Opens `archive`, and the later volumes of the split set it starts
    /// that are there, for reading only.
    fn open(archive: &Path) -> Result<Self> {
        let storage = Storage::open_present(archive)?;
        Ok(Self {
            reader: storage.reader(None),
            len: storage.original_len(),
            mark: Mark::of(&storage),
            _storage: storage,
        })
    }

    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<usize> {
        if at >= self.len {
            return Ok(0);
        }
        let want = buf
            .len()
            .min(usize::try_from(self.len - at).unwrap_or(usize::MAX));
        self.reader
            .seek(SeekFrom::Start(at))
            .context("reading the archive")?;
        let mut n = 0;
        while n < want {
            match self.reader.read(&mut buf[n..want]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e).context("reading the archive"),
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_target_is_read_only_one_byte_past_the_limit() {
        let limit = platform::MAX_LINK_TARGET as u64;
        let mut exact = io::repeat(b'a').take(limit);
        let bytes = read_link_bytes(&mut exact).unwrap();
        assert_eq!(bytes.len() as u64, limit);
        assert!(engine::link_target(Some(bytes)).is_ok());

        let total = limit * 16;
        let mut longer = io::repeat(b'a').take(total);
        let bytes = read_link_bytes(&mut longer).unwrap();
        assert_eq!(total - longer.limit(), limit + 1);
        assert_eq!(bytes.len() as u64, limit + 1);
        assert!((bytes.capacity() as u64) < total);
        assert!(engine::link_target(Some(bytes)).is_err());
    }

    fn got(crc: u32, csize: u64, usize: u64) -> Got {
        Got { crc, csize, usize }
    }

    fn short(crc: u32, csize: u32, usize: u32) -> Vec<u8> {
        [crc, csize, usize]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect()
    }

    fn long(crc: u32, csize: u64, usize: u64) -> Vec<u8> {
        let mut b = crc.to_le_bytes().to_vec();
        b.extend(csize.to_le_bytes());
        b.extend(usize.to_le_bytes());
        b
    }

    #[test]
    fn descriptor_fields_reads_the_32_bit_layout() {
        let b = short(0xDEAD_BEEF, 10, 20);
        let g = got(0xDEAD_BEEF, 10, 20);
        assert_eq!(descriptor_fields(&b, &g, false), Some(12));
        // An entry marked ZIP64 whose writer still used the short layout,
        // including when cut 2 bytes into the next header.
        assert_eq!(descriptor_fields(&b, &g, true), Some(12));
        let mut cut_next = b.clone();
        cut_next.extend_from_slice(b"PK");
        assert_eq!(descriptor_fields(&cut_next, &g, true), Some(12));
        // An empty ZIP64 entry still needs a following signature so a cut
        // 20-byte descriptor cannot match the 12-byte layout.
        let empty = short(0, 0, 0);
        assert_eq!(descriptor_fields(&empty, &got(0, 0, 0), true), None);
        let mut empty_next = empty.clone();
        empty_next.extend_from_slice(&LOCAL);
        assert_eq!(
            descriptor_fields(&empty_next, &got(0, 0, 0), true),
            Some(12)
        );
        assert_eq!(
            descriptor_fields(&b, &got(0xDEAD_BEEE, 10, 20), false),
            None
        );
        assert_eq!(
            descriptor_fields(&b, &got(0xDEAD_BEEF, 11, 20), false),
            None
        );
        assert_eq!(
            descriptor_fields(&b, &got(0xDEAD_BEEF, 10, 21), false),
            None
        );
        assert_eq!(descriptor_fields(&b[..11], &g, false), None);
    }

    #[test]
    fn descriptor_fields_reads_the_zip64_layout() {
        let big = 5u64 << 32;
        let b = long(7, big, big + 1);
        let g = got(7, big, big + 1);
        assert_eq!(descriptor_fields(&b, &g, true), Some(20));
        // Sizes past 4 GiB fit only the long layout, whatever the header said.
        assert_eq!(descriptor_fields(&b, &g, false), Some(20));
        assert_eq!(descriptor_fields(&b, &got(7, big, big), true), None);
        assert_eq!(descriptor_fields(&b[..19], &g, true), None);
    }

    #[test]
    fn descriptor_fields_prefers_the_layout_the_header_names() {
        // crc, csize 5, usize 0, then zeros: both layouts read the same values.
        let mut b = short(9, 5, 0);
        b.extend([0; 8]);
        let g = got(9, 5, 0);
        assert_eq!(descriptor_fields(&b, &g, false), Some(12));
        assert_eq!(descriptor_fields(&b, &g, true), Some(20));
    }

    #[test]
    fn descriptor_at_reads_unsigned_descriptor_with_signature_crc() {
        let crc = u32::from_le_bytes(DESCRIPTOR);
        let (_dir, mut src) = source(&short(crc, 4, 4));
        assert_eq!(
            descriptor_at(&mut src, 0, &got(crc, 4, 4), false).unwrap(),
            Some(12)
        );
        let (_dir, mut src) = source(&long(crc, 4, 4));
        assert_eq!(
            descriptor_at(&mut src, 0, &got(crc, 4, 4), true).unwrap(),
            Some(20)
        );
    }

    fn header(version: u16, method: u16, name_len: u16) -> [u8; 30] {
        let mut h = [0; 30];
        h[..4].copy_from_slice(&LOCAL);
        h[4..6].copy_from_slice(&version.to_le_bytes());
        h[8..10].copy_from_slice(&method.to_le_bytes());
        h[26..28].copy_from_slice(&name_len.to_le_bytes());
        h
    }

    #[test]
    fn plausible_takes_headers_writers_make() {
        assert!(plausible(&header(20, 8, 5)));
        assert!(plausible(&header(45, 0, 1)));
        assert!(plausible(&header(63, 20, 1)));
        assert!(plausible(&header(63, 99, 1)));
        assert!(plausible(&header(63, 93, 1)));
        // The high byte is the host system, which any value may name.
        assert!(plausible(&header(0x0314, 8, 1)));
    }

    #[test]
    fn plausible_refuses_what_is_not_a_header() {
        assert!(!plausible(&header(64, 8, 5)));
        assert!(!plausible(&header(20, 21, 5)));
        assert!(!plausible(&header(20, 92, 5)));
        assert!(!plausible(&header(20, 100, 5)));
        assert!(!plausible(&header(20, 8, 0)));
        assert!(!plausible(&header(20, 8, 5)[..29]));
        let mut central = header(20, 8, 5);
        central[..4].copy_from_slice(&CENTRAL);
        assert!(!plausible(&central));
    }

    #[test]
    fn decode_name_follows_the_utf8_flag() {
        assert_eq!(decode_name("café/ü.txt".as_bytes(), 0x800), "café/ü.txt");
        // Flagged but not UTF-8: replaced, never read as CP437.
        assert_eq!(decode_name(&[b'a', 0x80], 0x800), "a\u{FFFD}");
    }

    #[test]
    fn decode_name_reads_cp437_without_the_flag() {
        assert_eq!(decode_name(b"plain.txt", 0), "plain.txt");
        // Valid UTF-8 without the flag stays UTF-8, as the zip crate reads it.
        assert_eq!(decode_name("é".as_bytes(), 0), "é");
        assert_eq!(
            decode_name(&[0x80, 0x81, b'-', 0xE1, 0xFF], 0),
            "Çü-ß\u{a0}"
        );
        assert_eq!(decode_name(&[0x7F], 0), "\u{7f}");
    }

    #[test]
    fn integers_at_the_edge_of_the_buffer() {
        let b: Vec<u8> = (1..=8).collect();
        assert_eq!(u32_at(&b, 0), Some(0x0403_0201));
        assert_eq!(u32_at(&b, 4), Some(0x0807_0605));
        assert_eq!(u32_at(&b, 5), None);
        assert_eq!(u32_at(&b, 8), None);
        assert_eq!(u32_at(&b, 100), None);
        assert_eq!(u64_at(&b, 0), Some(0x0807_0605_0403_0201));
        assert_eq!(u64_at(&b, 1), None);
        assert_eq!(u64_at(&b, 8), None);
        assert_eq!(u32_at(&[], 0), None);
        assert_eq!(u64_at(&[], 0), None);
    }

    fn source(bytes: &[u8]) -> (tempfile::TempDir, Source) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        fs::write(&path, bytes).unwrap();
        let src = Source::open(&path).unwrap();
        (dir, src)
    }

    #[test]
    fn zstd_magic_can_cross_the_input_chunk_boundary() {
        let frame = zstd::encode_all(&b"last"[..], 1).unwrap();
        for left in 0..4 {
            // End a skippable frame with only part of the next magic buffered.
            let mut bytes = 0x184D_2A50u32.to_le_bytes().to_vec();
            bytes.extend_from_slice(&((CHUNK - left - 8) as u32).to_le_bytes());
            bytes.resize(CHUNK - left, 0);
            bytes.extend_from_slice(&frame);
            let end = bytes.len() as u64;
            bytes.extend_from_slice(&DESCRIPTOR);
            let (_dir, mut src) = source(&bytes);
            let result = compressed(&mut src, 0, None, None, Decoder::zstd().unwrap()).unwrap();
            let Ok(got) = result else {
                panic!("split magic with {left} bytes buffered")
            };
            assert_eq!(
                (got.csize, got.usize, got.crc),
                (end, 4, crc32fast::hash(b"last"))
            );
        }
    }

    #[test]
    fn a_partial_magic_at_eof_never_extends_a_zstd_entry() {
        let magic = 0x184D_2A5Fu32.to_le_bytes();
        for len in 0..4 {
            let (_dir, mut src) = source(&magic[..len]);
            assert!(!zstd_frame_follows(&mut src, 0, &magic[..len]).unwrap());
        }
    }

    #[test]
    fn zstd_window_limit_applies_even_to_a_complete_small_frame() {
        // One raw byte with a known content size and a 256 MiB window (log 28).
        let mut bytes = 0xFD2F_B528u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0x80, 0x90, 1, 0, 0, 0, 9, 0, 0, b'x']);
        let (_dir, mut src) = source(&bytes);
        let result = compressed(&mut src, 0, None, None, Decoder::zstd().unwrap()).unwrap();
        assert!(matches!(
            result,
            Err(Fail {
                why: Loss::Decode,
                ..
            })
        ));
    }

    #[test]
    fn file_index_matches_the_first_record_even_in_a_partial_directory() {
        let mut bytes = Vec::new();
        for (name, crc, size, mode) in [
            ("a", 1u32, 2u32, 0u32),
            ("a", 1, 2, 0o755),
            ("a", 3, 2, 0o600),
            ("a", 1, 4, 0o644),
            ("b", 1, 2, 0o700),
            ("b", 1, 2, 0o777),
        ] {
            let mut fixed = [0; 46];
            fixed[..4].copy_from_slice(&CENTRAL);
            fixed[5] = 3;
            fixed[16..20].copy_from_slice(&crc.to_le_bytes());
            fixed[24..28].copy_from_slice(&size.to_le_bytes());
            fixed[28] = 1;
            fixed[38..42].copy_from_slice(&(mode << 16).to_le_bytes());
            bytes.extend(fixed);
            bytes.extend(name.as_bytes());
        }
        // Cut both inside the fixed fields and just before the name.
        for end in [0, 47 + 10, 3 * 47 - 1, bytes.len()] {
            let (_dir, mut src) = source(&bytes[..end]);
            let records = central_records(&mut src, 0).unwrap();
            assert_eq!(records.len(), end / 47);
            let index = records_by_file(&records);
            for name in ["a", "b", "missing"] {
                for crc in [1, 3, 9] {
                    for size in [2, 4, 8] {
                        let first = records
                            .iter()
                            .find(|r| r.name == name && r.crc == crc && r.size == size);
                        let found = index.get(&(name, crc, size));
                        assert_eq!(found.map(|r| r.mode), first.map(|r| r.mode));
                    }
                }
            }
        }
    }

    fn with_header_at(len: usize, at: usize) -> Vec<u8> {
        let mut b = vec![0; len];
        b[at..at + 30].copy_from_slice(&header(20, 8, 3));
        b
    }

    #[test]
    fn find_sees_a_header_across_the_chunk_edge() {
        for at in [
            CHUNK - 1,
            CHUNK - 2,
            CHUNK - 4,
            CHUNK - 29,
            CHUNK,
            CHUNK + 1,
        ] {
            let (_dir, mut src) = source(&with_header_at(CHUNK + 100, at));
            assert_eq!(next_entry(&mut src, 0).unwrap(), Some(at as u64), "at {at}");
            assert_eq!(next_entry(&mut src, at as u64 + 1).unwrap(), None);
        }
    }

    #[test]
    fn find_judges_a_straddling_header_by_all_of_its_bytes() {
        // A header whose name length, the last field checked, is past the
        // chunk edge and zero: rejected, so the real one after it is found.
        let mut b = with_header_at(CHUNK + 200, CHUNK + 100);
        b[CHUNK - 10..CHUNK + 20].copy_from_slice(&header(20, 8, 0));
        let (_dir, mut src) = source(&b);
        assert_eq!(next_entry(&mut src, 0).unwrap(), Some(CHUNK as u64 + 100));
    }

    #[test]
    fn find_reaches_the_last_bytes_of_the_file() {
        let mut b = vec![0; 50];
        b.extend(END);
        let (_dir, mut src) = source(&b);
        assert_eq!(find_index(&mut src, 0).unwrap(), Some(50));
        assert_eq!(find_index(&mut src, 51).unwrap(), None);

        let (_dir, mut src) = source(&b[..53]);
        assert_eq!(find_index(&mut src, 0).unwrap(), None);
    }

    #[test]
    fn find_takes_a_header_the_file_ends_inside() {
        let b = with_header_at(100, 70)[..90].to_vec();
        let (_dir, mut src) = source(&b);
        assert_eq!(next_entry(&mut src, 0).unwrap(), Some(70));
    }

    /// A local header whose ZIP64 field gives a compressed size of 2^64 - 1,
    /// followed by `data`.
    fn huge_entry(flags: u16, method: u16, data: &[u8]) -> Vec<u8> {
        let mut z = LOCAL.to_vec();
        for v in [45u16, flags, method, 0, 0x21] {
            z.extend(v.to_le_bytes());
        }
        z.extend(0u32.to_le_bytes());
        z.extend([0xFF; 8]);
        z.extend(1u16.to_le_bytes());
        z.extend(20u16.to_le_bytes());
        z.push(b'x');
        z.extend(1u16.to_le_bytes());
        z.extend(16u16.to_le_bytes());
        z.extend(5u64.to_le_bytes());
        z.extend(u64::MAX.to_le_bytes());
        z.extend(data);
        z
    }

    /// Found by the `salvage` fuzz target: the end of such an entry's data
    /// overflowed, a panic in a debug build and a jump back to an earlier
    /// offset in a release one.
    #[test]
    fn a_zip64_size_near_the_limit_is_lost_without_overflowing() {
        let cases = [
            ("encrypted", huge_entry(1, 0, b"junkjunk")),
            ("unsupported method", huge_entry(0, 14, b"junkjunk")),
            ("bad bzip2", huge_entry(0, 12, b"junkjunk")),
            ("bad deflate", huge_entry(0, 8, &[0xFF; 4])),
            ("short deflate", huge_entry(0, 8, &[3, 0])),
        ];
        for (what, bytes) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let archive = tmp.path().join("a.zip");
            fs::write(&archive, bytes).unwrap();
            let done = salvage_zip(&archive, Some(&tmp.path().join("out")), 0).unwrap();
            assert_eq!(done.files, 0, "{what}");
            assert_eq!(done.lost.len(), 1, "{what}: {:?}", done.lost);
            assert_eq!(done.lost[0].name, "x", "{what}");
        }
    }

    #[test]
    fn a_damaged_zip64_uncompressed_size_is_lost_and_later_entries_are_salvaged() {
        let mut z = LOCAL.to_vec();
        for v in [45u16, 0, 0, 0, 0x21] {
            z.extend(v.to_le_bytes());
        }
        z.extend(0u32.to_le_bytes());
        z.extend([0xFF; 8]);
        z.extend(1u16.to_le_bytes());
        z.extend(20u16.to_le_bytes());
        z.push(b'x');
        z.extend(1u16.to_le_bytes());
        z.extend(16u16.to_le_bytes());
        z.extend(u64::MAX.to_le_bytes());
        z.extend(5u64.to_le_bytes());
        z.extend(b"12345");

        let mut after = LOCAL.to_vec();
        for v in [20u16, 0, 0, 0, 0x21] {
            after.extend(v.to_le_bytes());
        }
        let body = b"ok";
        after.extend(crc32fast::hash(body).to_le_bytes());
        after.extend((body.len() as u32).to_le_bytes());
        after.extend((body.len() as u32).to_le_bytes());
        after.extend(9u16.to_le_bytes());
        after.extend(0u16.to_le_bytes());
        after.extend(b"after.txt");
        after.extend(body);
        z.extend(after);

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("a.zip");
        let out = tmp.path().join("out");
        fs::write(&archive, z).unwrap();
        let done = salvage_zip(&archive, Some(&out), 0).unwrap();
        assert_eq!(done.files, 1);
        assert_eq!(done.lost.len(), 1);
        assert_eq!(done.lost[0].name, "x");
        assert_eq!(fs::read(out.join("after.txt")).unwrap(), b"ok");
    }

    #[test]
    fn cancellation_finishes_the_current_file_and_leaves_the_zip_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("a.zip");
        let bytes = stored_zip(&[("one", b"whole"), ("two", b"later")]);
        fs::write(&archive, &bytes).unwrap();
        let out = tmp.path().join("out");
        let done =
            salvage_zip_until(&archive, Some(&out), 0, &|| out.join("one").exists()).unwrap();
        assert!(done.cancelled && !done.complete());
        assert_eq!(fs::read(out.join("one")).unwrap(), b"whole");
        assert_eq!(fs::read_dir(out).unwrap().count(), 1);
        assert_eq!(fs::read(archive).unwrap(), bytes);
    }

    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, body) in entries {
            w.start_file(*name, opts).unwrap();
            io::Write::write_all(&mut w, body).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    #[test]
    fn a_cut_stored_nested_zip_with_tight_keep_free_stops_instead_of_extracting_inner_files() {
        let inner = stored_zip(&[("inner.txt", b"secret")]);
        let mut outer = stored_zip(&[("nested.zip", &inner)]);
        outer.truncate(30 + "nested.zip".len() + inner.len() - 10);

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("cut.zip");
        let out = tmp.path().join("out");
        fs::write(&archive, &outer).unwrap();
        let done = salvage_zip(&archive, Some(&out), u64::MAX - 1).unwrap();
        assert_eq!(done.files, 0);
        assert_eq!(done.lost.len(), 1);
        assert_eq!(done.lost[0].name, "nested.zip");
        assert!(matches!(done.lost[0].why, Loss::Cut));
        assert!(!out.join("inner.txt").exists());
    }

    #[test]
    fn an_intact_entry_missing_from_the_index_is_still_salvaged_after_a_damaged_one() {
        let mut z = stored_zip(&[
            ("a.txt", b"broken-payload"),
            ("b.txt", b"from-b"),
            ("c.txt", b"from-c"),
        ]);
        // Corrupt a.txt's body so it fails CRC-32.
        let a_body = z
            .windows(b"broken-payload".len())
            .position(|w| w == b"broken-payload")
            .unwrap();
        z[a_body] ^= 0xff;
        // Remove b.txt's central-directory record while keeping a.txt and c.txt indexed.
        let cd_start = z.windows(4).position(|w| w == CENTRAL).unwrap();
        let eocd = z.windows(4).rposition(|w| w == END).unwrap();
        let mut recs = Vec::new();
        let mut p = cd_start;
        while p < eocd {
            let nlen = u16::from_le_bytes([z[p + 28], z[p + 29]]) as usize;
            let xlen = u16::from_le_bytes([z[p + 30], z[p + 31]]) as usize;
            let clen = u16::from_le_bytes([z[p + 32], z[p + 33]]) as usize;
            let end = p + 46 + nlen + xlen + clen;
            let name = &z[p + 46..p + 46 + nlen];
            if name != b"b.txt" {
                recs.extend_from_slice(&z[p..end]);
            }
            p = end;
        }
        let mut rebuilt = z[..cd_start].to_vec();
        rebuilt.extend_from_slice(&recs);
        let mut tail = z[eocd..].to_vec();
        tail[8..10].copy_from_slice(&2u16.to_le_bytes());
        tail[10..12].copy_from_slice(&2u16.to_le_bytes());
        tail[12..16].copy_from_slice(&(recs.len() as u32).to_le_bytes());
        rebuilt.extend_from_slice(&tail);

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("missing-b.zip");
        let out = tmp.path().join("out");
        fs::write(&archive, &rebuilt).unwrap();
        let done = salvage_zip(&archive, Some(&out), 0).unwrap();
        assert_eq!(done.files, 2);
        assert_eq!(done.lost.len(), 1);
        assert_eq!(done.lost[0].name, "a.txt");
        assert_eq!(fs::read(out.join("b.txt")).unwrap(), b"from-b");
        assert_eq!(fs::read(out.join("c.txt")).unwrap(), b"from-c");
    }

    #[test]
    fn central_records_uses_unicode_path_extra_field() {
        let raw_name = b"cafe_fallback.txt";
        let unicode_name = "café.txt";
        let mut extra = Vec::new();
        extra.extend(0x7075u16.to_le_bytes());
        extra.extend(((5 + unicode_name.len()) as u16).to_le_bytes());
        extra.push(1);
        extra.extend(crc32fast::hash(raw_name).to_le_bytes());
        extra.extend(unicode_name.as_bytes());

        // Local header: stored, empty, flag 0x08 (unsigned data descriptor),
        // UTF-8 flag unset, with Info-ZIP 0x7075 Unicode path.
        let mut z = Vec::new();
        z.extend(LOCAL);
        for v in [20u16, 0x0008, 0, 0, 0x21] {
            z.extend(v.to_le_bytes());
        }
        z.extend(0u32.to_le_bytes()); // crc
        z.extend(0u32.to_le_bytes()); // csize
        z.extend(0u32.to_le_bytes()); // usize
        z.extend((raw_name.len() as u16).to_le_bytes());
        z.extend((extra.len() as u16).to_le_bytes());
        z.extend(raw_name);
        z.extend(&extra);
        // Unsigned 12-byte data descriptor (crc=0, csize=0, usize=0).
        z.extend([0u8; 12]);

        let cd_offset = z.len() as u32;
        z.extend(CENTRAL);
        z.extend([20u8, 3]); // version made by: Unix
        for v in [20u16, 0x0008, 0, 0, 0x21] {
            z.extend(v.to_le_bytes());
        }
        z.extend(0u32.to_le_bytes()); // crc
        z.extend(0u32.to_le_bytes()); // csize
        z.extend(0u32.to_le_bytes()); // usize
        z.extend((raw_name.len() as u16).to_le_bytes());
        z.extend((extra.len() as u16).to_le_bytes());
        z.extend(0u16.to_le_bytes()); // comment len
        z.extend(0u16.to_le_bytes()); // disk start
        z.extend(0u16.to_le_bytes()); // internal attrs
        z.extend((0o100_644u32 << 16).to_le_bytes()); // external attrs
        z.extend(0u32.to_le_bytes()); // local header offset
        z.extend(raw_name);
        z.extend(&extra);
        let cd_size = (z.len() as u32) - cd_offset;

        z.extend(END);
        z.extend([0u8; 4]);
        z.extend(1u16.to_le_bytes());
        z.extend(1u16.to_le_bytes());
        z.extend(cd_size.to_le_bytes());
        z.extend(cd_offset.to_le_bytes());
        z.extend(0u16.to_le_bytes());

        let (_dir, mut src) = source(&z);
        let records = central_records(&mut src, u64::from(cd_offset)).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, unicode_name);

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("unicode.zip");
        let out = tmp.path().join("out");
        fs::write(&archive, &z).unwrap();
        let done = salvage_zip(&archive, Some(&out), 0).unwrap();
        assert_eq!(done.files, 1);
        assert!(done.lost.is_empty(), "{:?}", done.lost);
        assert!(out.join(unicode_name).exists());
    }
}
