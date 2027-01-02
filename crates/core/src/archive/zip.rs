//! ZIP compresses every entry on its own, so each entry is a unit.

use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use ::zip::extra_fields::ExtraField;
use ::zip::read::{ArchiveOffset, Config, ZipArchiveMetadata};
use ::zip::result::ZipError;
use ::zip::{CompressionMethod, ZipArchive};
use anyhow::{Context, Result, anyhow, bail};

use super::accounted::Accounted;
use super::names::{NameEncoding, NameMode};
use super::storage::{self, Part, Reader, Storage, Tail};
use super::{
    Codec, Damaged, Format, Item, Kind, Opened, PasswordNeeded, Proof, Sink, Stream, Unit,
    Unsupported, Worker, WrongPassword, safe_path,
};
use crate::fsutil;

pub mod edit;

#[derive(Clone)]
enum ZipRefusal {
    Unlisted(String),
    Ambiguous,
}

struct Zip {
    storage: Arc<Storage>,
    meta: Arc<ZipArchiveMetadata>,
    /// What the password may be in bytes (see [`zip_password_bytes`]).
    passwords: Option<Vec<Vec<u8>>>,
    /// Which of `passwords` is right, once `settle_password` has found out.
    known: OnceLock<usize>,
    /// Why this archive may only be extracted while it is kept, if so.
    refusal: Option<ZipRefusal>,
    /// Why this archive may not be extracted at all, though it can be
    /// listed: a name its index holds twice.
    duplicate: Option<String>,
    /// What names that are not UTF-8 were read as, if there are any.
    names: Option<NameEncoding>,
    /// Whether an explicit `--name-encoding` decoded unflagged non-ASCII names
    /// whose bytes were valid UTF-8.
    names_explicit: bool,
    /// Whether `names` was detected rather than given, so a resume reads
    /// only names that are not UTF-8 with it.
    names_auto: bool,
    /// Whether a split ZIP's central directory used fixed-slot ZIP64 records
    /// that disagreed with the compact reading.
    fixed_zip64: bool,
}

/// Opens the archive. The zip crate defaults to scanning the whole file for
/// a central directory header, which costs a full read of a multi-gigabyte
/// archive before extraction even starts. A normal ZIP starts at offset 0,
/// so try that first and only pay for the scan when the archive has a prefix
/// (self-extractors).
fn open_archive<R>(mut make: impl FnMut() -> R) -> Result<ZipArchive<R>>
where
    R: Read + Seek,
{
    match ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        make(),
    ) {
        Ok(zip) => Ok(zip),
        Err(_) => {
            ZipArchive::new(make()).map_err(|e| {
                // An archive that starts with an entry but has no index HatchZip
                // can read is most often a download that stopped early. The
                // entry may follow the marker a spanned or split ZIP starts with
                // (`PK\x07\x08`, or `PK00` from a split that needed one part).
                let mut head = [0; 8];
                let mut r = make();
                let read = r.seek(SeekFrom::Start(0)).is_ok() && r.read_exact(&mut head).is_ok();
                let local = *b"PK\x03\x04";
                let entry_first = read
                    && (head[..4] == local
                        || ((head[..4] == *b"PK\x07\x08" || head[..4] == *b"PK00")
                            && head[4..] == local));
                let e = anyhow::Error::new(e);
                match entry_first {
                    // Damage, so front ends report it as such (exit 4).
                    // The zip crate's own words ("Could not find EOCD") add
                    // nothing to that explanation, so they are left out.
                    true => super::Damaged(anyhow::Error::new(super::CutShort(
                        "this ZIP archive has no index HatchZip can read: it may be cut short, \
                     like a download that stopped early. `hatchzip extract --salvage` recovers \
                     the entries that are complete without modifying it"
                            .into(),
                    )))
                    .into(),
                    false => e.context("this is not a ZIP archive HatchZip can read"),
                }
            })
        }
    }
}

/// The zip crate reads the central directory in small, consecutive pieces.
/// Drop the buffer before checking local headers: those seeks can skip
/// entire files, and filling a window at each one would read their data.
fn open_index<R: Read + Seek>(mut make: impl FnMut() -> R) -> Result<ZipArchive<R>> {
    let zip = open_archive(|| BufReader::with_capacity(64 * 1024, make()))?;
    let meta = zip.metadata();
    let reader = zip.into_inner().into_inner();
    // Safety: this is the very reader the metadata was parsed from. The
    // zip crate seeks to each local header before reading it.
    Ok(unsafe { ZipArchive::unsafe_new_with_metadata(reader, meta) })
}

/// `names` is how unflagged names are read: detected when [`NameMode::Auto`].
pub(crate) fn open(
    storage: &Arc<Storage>,
    tail: Option<Arc<Tail>>,
    password: Option<&str>,
    names: NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
) -> Result<Opened> {
    if tail.is_none() {
        refuse_lone_segment(storage)?;
    }
    let resuming = tail.clone();
    let mut zip = if tail.is_none() && storage.parts().len() == 1 {
        open_index(|| storage.reader(None))?
    } else {
        open_archive(move || storage.reader(tail.clone()))?
    };
    let ((tail_start, refusals), doubt) = match resuming {
        Some(t) => ((t.start, Refusals::default()), None),
        None => {
            // A `.zip.001` set ends with its end record; a part after it
            // has the set's name and nothing else of it.
            if storage.parts().len() > 1
                && let Some(end) = index_end(storage, &zip)?
            {
                storage.refuse_parts_past(end)?;
            }
            (
                fresh_checks(&mut zip, storage.reader(None))?,
                index_doubt(storage, &mut zip)?,
            )
        }
    };
    let refusals = Refusals {
        refusal: refusals.refusal.or(doubt),
        duplicate: refusals.duplicate,
        fixed_zip64: false,
    };
    listing(
        "zip",
        storage,
        zip,
        tail_start,
        password,
        refusals,
        names,
        rename_rule,
    )
}

/// What [`Zip::refuses_in_place`] and [`Zip::refuses_extraction`] say.
#[derive(Default)]
struct Refusals {
    refusal: Option<ZipRefusal>,
    duplicate: Option<String>,
    fixed_zip64: bool,
}

/// Refusals made before anything is touched, and where the tail starts:
/// after the last entry's data. `records` reads the central directory the
/// zip crate was given. Also why extraction is refused while listing is
/// not, if it is.
fn fresh_checks<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    records: Reader,
) -> Result<(u64, Refusals)> {
    if zip.has_overlapping_entries()? {
        bail!(
            "entries in this archive overlap, which in-place extraction \
             cannot handle safely"
        );
    }
    let (duplicate, walked) = check_records(records, zip.central_directory_start())?;
    let refusal = (walked != zip.len() && duplicate.is_none()).then(|| {
        format!(
            "this ZIP's central directory holds {walked} entries, but its end record lists {}, \
             so extracting in place would lose the unlisted entries",
            zip.len()
        )
    });
    let mut end = 0;
    for i in 0..zip.len() {
        let f = zip.by_index_raw(i)?;
        end = end.max(f.data_start().unwrap_or(f.header_start()) + f.compressed_size());
    }
    Ok((
        end,
        Refusals {
            refusal: refusal.map(ZipRefusal::Unlisted),
            duplicate,
            fixed_zip64: false,
        },
    ))
}

/// The units of an opened ZIP, plain or split: one per entry.
#[allow(clippy::too_many_arguments)]
fn listing<R: Read + Seek>(
    name: &'static str,
    storage: &Arc<Storage>,
    mut zip: ZipArchive<R>,
    tail_start: u64,
    password: Option<&str>,
    refusals: Refusals,
    names: NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
) -> Result<Opened> {
    let auto = matches!(names, NameMode::Auto | NameMode::Detected(_));
    let (units, names, names_explicit) = units(&mut zip, names, rename_rule)?;
    Ok(Opened {
        name,
        format: Box::new(Zip {
            storage: storage.clone(),
            meta: zip.metadata(),
            passwords: password.map(zip_password_bytes),
            known: OnceLock::new(),
            refusal: refusals.refusal,
            duplicate: refusals.duplicate,
            names,
            names_explicit,
            names_auto: auto && names.is_some(),
            fixed_zip64: refusals.fixed_zip64,
        }),
        units,
        tail_start,
    })
}

/// What extraction would make of a ZIP pack just wrote, read with the same
/// rules as [`open`]: overlapping entries refused, and every entry under
/// the path and kind extraction gives it. Pack compares this with what it
/// meant to write, so a name the writer and the reader see differently
/// fails the pack instead of the extraction.
pub(crate) fn read_back<R: Read + Seek>(mut make: impl FnMut() -> R) -> Result<Vec<Unit>> {
    let mut zip = open_archive(&mut make)?;
    if zip.has_overlapping_entries()? {
        bail!("entries in the archive overlap");
    }
    units(
        &mut zip,
        NameMode::Auto,
        crate::renames::RenameRule::Default,
    )
    .map(|(units, _, _)| units)
}

/// The units, the encoding unflagged names were read in (if any), and whether
/// an explicit encoding decoded unflagged non-ASCII names that were valid UTF-8.
fn units<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    names: NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
) -> Result<(Vec<Unit>, Option<NameEncoding>, bool)> {
    // The extended timestamp field (written by Info-ZIP zip) and the NTFS
    // field (written by 7-Zip and Windows tools) hold the modification time
    // in UTC; the DOS time beside them has no zone. An entry already
    // truncated away on resume has no readable header and falls back.
    let utc_mtimes: Vec<Option<SystemTime>> = (0..zip.len())
        .map(|i| {
            zip.by_index_raw(i).ok().and_then(|f| {
                f.extra_data_fields().find_map(|field| match field {
                    ExtraField::ExtendedTimestamp(t) => t
                        .mod_time()
                        .and_then(|secs| fsutil::zip_extended_time(secs, f.last_modified())),
                    ExtraField::Ntfs(ntfs) => fsutil::from_filetime(ntfs.mtime()),
                    _ => None,
                })
            })
        })
        .collect();

    let meta = zip.metadata();
    // Names the archive does not say the encoding of; see `names`. A name
    // with a matching Unicode Path field arrives here as UTF-8 and flagged.
    let (override_enc, explicit) = match names {
        NameMode::Auto => (None, false),
        NameMode::Detected(e) => (Some(e), false),
        NameMode::Explicit(e) => (Some(e), e != NameEncoding::Utf8),
    };
    let mut explicit_valid_utf8 = false;
    let legacy: Vec<Option<Vec<u8>>> = (0..meta.len())
        .map(|index| {
            let e = meta.entry(index).ok()?;
            let flagged = e.flags().as_u16() & UTF8_FLAG != 0;
            let raw = e.name_raw();
            if flagged {
                return None;
            }
            if std::str::from_utf8(raw).is_err() {
                return Some(raw.to_vec());
            }
            if explicit && !raw.is_ascii() {
                explicit_valid_utf8 = true;
                return Some(raw.to_vec());
            }
            None
        })
        .collect();
    let found: Vec<&[u8]> = legacy.iter().flatten().map(Vec::as_slice).collect();
    let chosen =
        (!found.is_empty()).then(|| override_enc.unwrap_or_else(|| super::names::detect(&found)));

    let mut units = Vec::with_capacity(meta.len());
    for (index, raw) in legacy.iter().enumerate() {
        let e = meta.entry(index)?;
        let decoded = chosen.zip(raw.as_deref()).map(|(enc, raw)| enc.decode(raw));
        let name = match &decoded {
            Some(name) => name.clone(),
            None => e.name().map(|n| n.into_owned()).unwrap_or_default(),
        };
        // The crate tells a folder by a trailing `/` or `\` in the raw
        // bytes, as it does for every UTF-8 name here. A name in a code page
        // is told by its raw bytes too, before any reading of them: `/`
        // (0x2F) is never part of a character in these encodings, so a
        // trailing one is always a folder's. `\` (0x5C) is also the second
        // byte of characters such as `表` in CP932 and Big5, and a name read
        // in another encoding than it was written in still ends with it. It
        // marks a folder when the entry says it is one, with the DOS folder
        // attribute or a Unix folder mode, as Windows tools set on `Müll\`
        // even when they record a size for it. Otherwise only when the
        // reading ends in `\` and the entry holds nothing: as a folder, a
        // file's bytes would be dropped and the archive cut behind it.
        let marked_dir = e.external_attributes() & 0x10 != 0
            || e.unix_mode().is_some_and(|m| m & 0o170000 == 0o040000);
        // Marked as a folder and holding data, under a name whose reading
        // doesn't end in `\`: in CP932 `表` or `許`, whose second byte is
        // 0x5C. Neither a folder, which would drop the bytes and let the
        // archive be cut behind them, nor a file, which the archive says it
        // isn't, so it is refused before anything is touched.
        if let Some(raw) = raw.as_deref()
            && raw.ends_with(b"\\")
            && marked_dir
            && e.size() > 0
            && decoded.as_ref().is_some_and(|n| !n.ends_with('\\'))
        {
            return Err(super::NameRefused(
                anyhow!(
                    "'{name}' is marked as a folder but holds {} bytes, and read this way its name \
                 does not end like a folder's. Read the names in another encoding with \
                 --name-encoding. The archive was not modified",
                    e.size()
                ),
                chosen,
            )
            .into());
        }
        let is_dir = match raw.as_deref() {
            None => e.is_dir(),
            Some(raw) => {
                raw.ends_with(b"/")
                    || (raw.ends_with(b"\\")
                        && (marked_dir
                            || (e.size() == 0
                                && decoded.as_ref().is_none_or(|n| n.ends_with('\\')))))
            }
        };
        // A name such as `dir/..` resolves to the destination folder itself,
        // where no file or link can be made. From zip 9.1 on, `enclosed_name`
        // also returns None for a component Windows cannot create (`CON.txt`,
        // a trailing dot); saying that would hide the reason the name is
        // refused. When the name stays under the destination, `name_problem`
        // is why it still cannot be written; otherwise it is the traversal.
        // A name decoded here gets HatchZip's own rules only, the crate's
        // knowing nothing of it.
        let enclosed = match &decoded {
            Some(name) => own_rules(name, rename_rule),
            None => e
                .enclosed_name()
                .or_else(|| drive_like_inside_with(&name, rename_rule)),
        };
        let path = enclosed
            .filter(|p| is_dir || !p.as_os_str().is_empty())
            .ok_or_else(|| {
                let candidate = match &decoded {
                    Some(name) => safe_path(name),
                    None => zip_safe_path(&name, true),
                };
                let err = zip_name_refusal_with(
                    &name,
                    candidate.as_deref(),
                    rename_rule,
                    crate::platform::name_problem,
                );
                anyhow::Error::new(super::NameRefused(err, chosen))
            })?;
        let kind = if is_dir {
            Kind::Dir
        } else if e.is_symlink() {
            Kind::Symlink
        } else {
            Kind::File
        };
        units.push(Unit {
            start: e.header_start(),
            key: index,
            items: vec![Item {
                path,
                size: e.size(),
                kind,
                mode: e.unix_mode(),
                mtime: utc_mtimes
                    .get(index)
                    .copied()
                    .flatten()
                    .or_else(|| e.last_modified().and_then(fsutil::zip_time)),
            }],
            encrypted: e.encrypted(),
        });
    }
    Ok((units, chosen, explicit_valid_utf8))
}

/// The language encoding flag, general purpose bit 11: the name is UTF-8.
const UTF8_FLAG: u16 = 1 << 11;

/// [`drive_like_inside`]'s rules, for a name the crate never saw: relative
/// once leading slashes are dropped, free of `..` and drives, and creatable
/// on this system, under its own name or the one it is given there.
fn own_rules(name: &str, rule: crate::renames::RenameRule<'_>) -> Option<PathBuf> {
    let path = safe_path(name)?;
    rule.accepts(&path).then_some(path)
}

/// zip 9.5 reads every name with Windows rules on every system, so a later
/// component such as the `c:` in Wine's `dosdevices/c:` counts as a drive and
/// `enclosed_name` refuses the whole name, though outside Windows `c:` is an
/// ordinary folder name. Such a name is accepted when HatchZip's own rules
/// find it relative, free of `..`, and creatable on this system. A name that
/// starts at a root or a drive gets no second chance: zip already strips
/// those when they are harmless, so reaching here means it found more wrong.
#[cfg(test)]
fn drive_like_inside(name: &str) -> Option<PathBuf> {
    drive_like_inside_with(name, crate::renames::RenameRule::Default)
}

fn drive_like_inside_with(name: &str, rule: crate::renames::RenameRule<'_>) -> Option<PathBuf> {
    // Under Trailing and Recorded, accept a single leading `/` just as
    // `e.enclosed_name()` does on Unix (while still rejecting `//` UNC
    // prefixes, backslashes, drive prefixes and `..`), so `/Takeout/dir /a`
    // behaves identically across Windows and Unix.
    let allow_leading_slash = !matches!(rule, crate::renames::RenameRule::Default);
    let path = zip_safe_path(name, allow_leading_slash)?;
    rule.accepts(&path).then_some(path)
}

/// Parses `name` as a relative path for [`drive_like_inside_with`] and its
/// error reporting: rejects UNC prefixes, drive prefixes, leading backslashes
/// and traversal, and optionally strips a single leading `/` (not `//`).
fn zip_safe_path(name: &str, allow_leading_slash: bool) -> Option<PathBuf> {
    let stripped = if allow_leading_slash && name.starts_with('/') && !name.starts_with("//") {
        &name[1..]
    } else {
        name
    };
    let first = stripped.split(['/', '\\']).next().unwrap_or_default();
    let drive = first
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && first.as_bytes().get(1) == Some(&b':');
    if first.is_empty() || drive {
        return None;
    }
    safe_path(stripped)
}

fn zip_name_refusal_with(
    name: &str,
    candidate: Option<&std::path::Path>,
    rule: crate::renames::RenameRule<'_>,
    problem: impl Fn(&str) -> Option<&'static str>,
) -> anyhow::Error {
    match candidate.and_then(|p| crate::renames::path_problem_with(p, rule, problem)) {
        Some((why, true)) => super::TrailingName(anyhow!(
            "'{name}' cannot be created at this location: {why}. The archive was not modified"
        ))
        .into(),
        Some((why, false)) => anyhow!(
            "'{name}' cannot be created at this location: {why}. The archive was not modified"
        ),
        None => {
            anyhow!("'{name}' would be written outside the destination folder; extraction refused")
        }
    }
}

impl Zip {
    /// What every byte of the archive is, for `cleanup`: the entries as
    /// their local headers place them, the central directory, and the end
    /// records after it. `None` when a header holds a field that could be
    /// anything.
    fn account(&self, units: &[Unit]) -> Result<Option<Accounted>> {
        // Safety: as for workers.
        let zip = unsafe {
            ZipArchive::unsafe_new_with_metadata(self.storage.reader(None), self.meta.clone())
        };
        let len = self.storage.original_len();
        let mut r = self.storage.reader(None);
        let mut spans = Vec::with_capacity(units.len() * 2);
        // The marker of a split ZIP, or of one that needed no split.
        if units.iter().map(|u| u.start).min() == Some(4)
            && matches!(&read_at(&mut r, 0, 4)?[..], b"PK\x07\x08" | b"PK00")
        {
            spans.push(0..4);
        }
        for u in units {
            let e = self.meta.entry(u.key)?;
            let fixed = read_at(&mut r, u.start, 30)?;
            let field = |at| u16_at(&fixed, at).map_or(0, usize::from);
            let (name, extra) = (field(26), field(28));
            let fields = read_at(&mut r, u.start + 30 + name as u64, extra)?;
            if u32_at(&fixed, 0) != Some(LOCAL) || !known_fields(&fields, name) {
                return Ok(None);
            }
            let data = u.start + 30 + (name + extra) as u64;
            let end = data + e.compressed_size();
            spans.push(u.start..data);
            // A folder has no data. Some writers deflate it all the same,
            // to the two bytes of an empty stream.
            let folder = u.items[0].kind == Kind::Dir;
            if !folder || (e.size() == 0 && e.compressed_size() <= 2) {
                spans.push(data..end);
            }
            if field(6) & 1 << 3 != 0 {
                let after = read_at(&mut r, end, len.saturating_sub(end).min(24) as usize)?;
                let n = descriptor_len(&after, e.crc32(), e.compressed_size(), e.size());
                spans.push(end..end + n);
            }
        }
        let start = zip.central_directory_start();
        let mut at = start;
        for _ in 0..zip.len() {
            let fixed = read_at(&mut r, at, 46)?;
            let field = |at| u16_at(&fixed, at).map_or(0, usize::from);
            let (name, extra, comment) = (field(28), field(30), field(32));
            let fields = read_at(&mut r, at + 46 + name as u64, extra)?;
            if u32_at(&fixed, 0) != Some(CDFH) || !known_fields(&fields, name) {
                return Ok(None);
            }
            at += 46 + (name + extra + comment) as u64;
        }
        let t = read_at(
            &mut r,
            at,
            len.saturating_sub(at).min(56 + 20 + 22) as usize,
        )?;
        let mut p = 0;
        // 44 is the size of the record's fixed part, after this field.
        if u32_at(&t, p) == Some(ZIP64_EOCD) && u64_at(&t, p + 4) == Some(44) {
            p += 56;
        }
        if u32_at(&t, p) == Some(ZIP64_LOCATOR) {
            p += 20;
        }
        if u32_at(&t, p) == Some(EOCD) {
            p += 22 + u16_at(&t, p + 20).map_or(0, usize::from);
        }
        spans.push(start..at + p as u64);
        Ok(Some(Accounted {
            spans,
            attributes: false,
        }))
    }
}

/// How long the data descriptor `after` an entry's data is, with or without
/// its signature and with 8 or 4 bytes for each size. 0 when what is there
/// does not say what the index says of the entry.
fn descriptor_len(after: &[u8], crc: u32, packed: u64, size: u64) -> u64 {
    for sig in [4, 0] {
        if sig == 4 && u32_at(after, 0) != Some(DESCRIPTOR) {
            continue;
        }
        if u32_at(after, sig) != Some(crc) {
            continue;
        }
        let at = sig + 4;
        if (u64_at(after, at), u64_at(after, at + 8)) == (Some(packed), Some(size)) {
            return at as u64 + 16;
        }
        let four = |at| u32_at(after, at).map(u64::from);
        if (four(at), four(at + 4)) == (Some(packed), Some(size)) {
            return at as u64 + 8;
        }
    }
    0
}

/// Whether every extra field in `extra` is one that says nothing `cleanup`
/// compares: sizes, times, owners, permissions, a name in Unicode, and
/// alignment padding of zeros. Each has to be of a length it can have; `name`
/// is that of the entry's name.
fn known_fields(mut extra: &[u8], name: usize) -> bool {
    while let (Some(id), Some(len)) = (u16_at(extra, 0), u16_at(extra, 2)) {
        let Some(data) = extra.get(4..4 + usize::from(len)) else {
            return false;
        };
        let n = data.len();
        let known = match id {
            0x0001 => n <= 28,           // ZIP64 sizes
            0x000a => n == 32,           // NTFS times
            0x5455 => n <= 13,           // times
            0x000d | 0x5855 => n <= 12,  // Unix times and owners
            0x7855 => n <= 4,            // Unix owners
            0x7875 => n <= 19,           // the same, each with its length
            0x9901 => n == 7,            // AES
            0x7075 => n <= 5 + 4 * name, // the name in Unicode
            0x6375 => true,              // the comment in Unicode
            0xcafe => n == 0,            // marks a .jar
            // NTFS permissions: how long they are, which is all the index
            // holds, then 7 bytes and at most that many.
            0x4453 => {
                n == 4 || u32_at(data, 0).is_some_and(|s| s <= 1 << 16 && n <= 11 + s as usize)
            }
            // Android's alignment, a size and zeros.
            0xd935 => data.iter().skip(2).all(|&b| b == 0),
            _ => false,
        };
        if !known && data.iter().any(|&b| b != 0) {
            return false;
        }
        extra = &extra[4 + data.len()..];
    }
    extra.iter().all(|&b| b == 0)
}

impl Format for Zip {
    fn refuses_in_place(&self) -> Option<String> {
        match self.refusal.as_ref()? {
            ZipRefusal::Unlisted(detail) => Some(detail.clone()),
            ZipRefusal::Ambiguous => Some(
                "this ZIP ends in more than one readable index, so the real one cannot be told \
               from one in its comment. Nothing was modified"
                    .into(),
            ),
        }
    }

    fn in_place_cause(&self, name: &'static str) -> crate::engine::InPlaceLimit {
        if matches!(self.refusal, Some(ZipRefusal::Ambiguous)) {
            crate::engine::InPlaceLimit::AmbiguousZipIndex
        } else {
            crate::engine::InPlaceLimit::Format(name)
        }
    }

    fn refuses_extraction(&self) -> Option<String> {
        self.duplicate.clone()
    }

    fn fixed_zip64(&self) -> bool {
        self.fixed_zip64
    }

    fn accounted(&self, units: &[Unit]) -> Result<Option<Accounted>> {
        if self.refusal.is_some() {
            return Ok(None);
        }
        self.account(units)
    }

    fn name_encoding(&self) -> Option<NameEncoding> {
        self.names
    }

    fn names_explicit(&self) -> bool {
        self.names_explicit
    }

    fn names_auto(&self) -> bool {
        self.names_auto
    }

    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        // Safety: the metadata was parsed from this same archive, and workers
        // only read entries below the current truncation point.
        let zip = unsafe {
            ZipArchive::unsafe_new_with_metadata(self.storage.reader(None), self.meta.clone())
        };
        let mut passwords = self.passwords.clone();
        if let (Some(passwords), Some(&known)) = (&mut passwords, self.known.get()) {
            passwords.swap(0, known);
        }
        Ok(Box::new(ZipWorker {
            source: self,
            zip,
            passwords,
        }))
    }

    fn settle_password(&self, unit: &Unit, limit: u64) {
        let Some(passwords) = self.passwords.as_ref().filter(|p| p.len() > 1) else {
            return;
        };
        // Safety: as for workers.
        let mut zip = unsafe {
            ZipArchive::unsafe_new_with_metadata(self.storage.reader(None), self.meta.clone())
        };
        if let Some(right) = right_password(&mut zip, unit.key, passwords, unit.size() <= limit) {
            let _ = self.known.set(right);
        }
    }

    /// A stored entry is only decrypted: ZipCrypto lets about one wrong
    /// password in 256 through its check byte, AES one in 65,536 through its
    /// verifier, and nothing after that tells until the entry's end.
    fn sample_proves(&self, unit: &Unit) -> bool {
        self.meta
            .entry(unit.key)
            .is_ok_and(|e| e.compression() != CompressionMethod::Stored)
    }

    /// Stored and deflated data fail to decode only when damaged. The other
    /// methods have variants a decoder can refuse, such as a zstd window
    /// larger than it allows, which reads like damage but is not. This is
    /// about the data alone: a local header that does not read as one fails
    /// before any data is decoded, and is never taken for damaged data.
    fn damage_proof(&self, unit: &Unit) -> Option<Proof> {
        let vouched = !unit.encrypted
            && self.meta.entry(unit.key).is_ok_and(|e| {
                !e.encrypted()
                    && matches!(
                        e.compression(),
                        CompressionMethod::Stored | CompressionMethod::Deflated
                    )
            });
        // Inflate asks for more input only when the stream is not over.
        vouched.then_some(Proof { end: true })
    }

    fn stream(&self, unit: &Unit) -> Result<Option<Stream>> {
        let e = self.meta.entry(unit.key)?;
        // Encrypted data is decrypted by the zip crate on the way out; read
        // raw, it would be written to disk as it is.
        if unit.encrypted || e.encrypted() {
            return Ok(None);
        }
        let codec = match e.compression() {
            CompressionMethod::Stored => Codec::Stored,
            CompressionMethod::Deflated => Codec::Deflate,
            _ => return Ok(None),
        };
        // Safety: as for workers. The local header is read to find where the
        // data begins, and it is never freed before the entry is committed.
        let mut zip = unsafe {
            ZipArchive::unsafe_new_with_metadata(self.storage.reader(None), self.meta.clone())
        };
        let data_start = zip.by_index_raw(unit.key)?.data_start().ok_or_else(|| {
            anyhow!(
                "cannot locate the start of '{}'",
                unit.items[0].path.display()
            )
        })?;
        Ok(Some(Stream {
            data_start,
            packed: e.compressed_size(),
            codec,
            crc: Some(e.crc32()),
        }))
    }
}

/// The bytes a ZIP password may have been encrypted with, UTF-8 first. The
/// format never said which encoding to use: 7-Zip decrypts with the ANSI
/// code page on Windows, so `密码` is GBK on Chinese Windows, while others
/// use UTF-8. This system's ANSI code page comes second, then the other
/// Windows ANSI code pages, for an archive made on a Windows computer with
/// another one: a pack begun there and resumed here, or 7-Zip's work.
/// Those come last, so they are only reached when neither of the first two
/// opens the entry, and none of them is tried for a password in ASCII,
/// which every one of them writes the same.
pub(crate) fn zip_password_bytes(password: &str) -> Vec<Vec<u8>> {
    let mut out = vec![password.as_bytes().to_vec()];
    out.extend(crate::platform::ansi_bytes(password));
    if password.is_ascii() {
        return out;
    }
    for page in WINDOWS_ANSI_PAGES {
        let (bytes, _, unmappable) = page.encode(password);
        if !unmappable && !out.iter().any(|o| *o == *bytes) {
            out.push(bytes.into_owned());
        }
    }
    out
}

/// The ANSI code pages Windows has, by the encoders `encoding_rs` has for
/// them: Western, Central and Eastern European, Greek, Turkish, Hebrew,
/// Arabic, Baltic, Vietnamese, Thai, Japanese, Simplified and Traditional
/// Chinese, and Korean.
const WINDOWS_ANSI_PAGES: [&encoding_rs::Encoding; 14] = [
    encoding_rs::WINDOWS_1252,
    encoding_rs::WINDOWS_1250,
    encoding_rs::WINDOWS_1251,
    encoding_rs::WINDOWS_1253,
    encoding_rs::WINDOWS_1254,
    encoding_rs::WINDOWS_1255,
    encoding_rs::WINDOWS_1256,
    encoding_rs::WINDOWS_1257,
    encoding_rs::WINDOWS_1258,
    encoding_rs::WINDOWS_874,
    encoding_rs::SHIFT_JIS,
    encoding_rs::GBK,
    encoding_rs::BIG5,
    encoding_rs::EUC_KR,
];

struct ZipWorker<'a> {
    source: &'a Zip,
    zip: ZipArchive<Reader>,
    /// What the password may be in bytes, the one known to be right first.
    passwords: Option<Vec<Vec<u8>>>,
}

/// Limit read-ahead below the buffer. Even a discarded read beyond the
/// entry would count towards progress and could consume a neighbour's fault.
struct EntryReader<R> {
    inner: R,
    end: u64,
}

impl<R: Read + Seek> Read for EntryReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.end.saturating_sub(self.inner.stream_position()?);
        let n = left.min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.inner.read(&mut buf[..n])
    }
}

impl<R: Seek> Seek for EntryReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl Worker for ZipWorker<'_> {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        // The zip crate checks the CRC as the stream ends, so corruption
        // surfaces as a read error inside the sink.
        if !unit.encrypted {
            // Stored entries already read directly into the sink's buffer.
            // A seek past a short entry would discard most read-ahead.
            let entry = self.source.meta.entry(unit.key)?;
            if entry.compressed_size() >= 512 * 1024
                && entry.compression() != CompressionMethod::Stored
            {
                // Locate the payload using the unbuffered reader first.
                let end = self
                    .zip
                    .by_index_raw(unit.key)?
                    .data_start()
                    .and_then(|start| start.checked_add(entry.compressed_size()))
                    .context("cannot locate the end of the ZIP entry")?;
                let reader = EntryReader {
                    inner: self.source.storage.reader(None),
                    end,
                };
                let reader = BufReader::with_capacity(256 * 1024, reader);
                // Safety: the same storage and metadata as the worker's
                // direct reader. Only this entry is opened through it.
                let mut zip = unsafe {
                    ZipArchive::unsafe_new_with_metadata(reader, self.source.meta.clone())
                };
                let mut data = zip.by_index(unit.key)?;
                return sink.item(&unit.items[0], &mut data);
            }
            let mut data = self.zip.by_index(unit.key)?;
            return sink.item(&unit.items[0], &mut data);
        }
        let Some(passwords) = &self.passwords else {
            return Err(PasswordNeeded.into());
        };
        // The entry's header rules out wrong bytes before anything is read.
        for bytes in passwords {
            match self.zip.by_index_decrypt(unit.key, bytes) {
                Ok(mut data) => return sink.item(&unit.items[0], &mut data),
                Err(ZipError::InvalidPassword) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(WrongPassword.into())
    }
}

/// Which of `candidates` entry `index` was encrypted with, if that can be
/// told. The entry's header rules out wrong ones, but ZipCrypto's check is a
/// single byte, so more than one can pass. Then, if `decode` allows it, the
/// entry is decoded with each, writing nothing, until its checksum shows
/// which is right.
fn right_password<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    index: usize,
    candidates: &[Vec<u8>],
    decode: bool,
) -> Option<usize> {
    let passed: Vec<usize> = (0..candidates.len())
        .filter(|&i| zip.by_index_decrypt(index, &candidates[i]).is_ok())
        .collect();
    match passed[..] {
        [only] => Some(only),
        _ if decode => passed.into_iter().find(|&i| {
            zip.by_index_decrypt(index, &candidates[i])
                .is_ok_and(|mut data| io::copy(&mut data, &mut io::sink()).is_ok())
        }),
        _ => None,
    }
}

/// Why extraction is refused, if two records of the central directory at
/// `dir_start` share a name. The zip crate keys entries by name, so it keeps
/// only the last of them, and the engine's own duplicate check never sees
/// the others. Tools that read the first copy would show something other
/// than what lands on disk. Listing it is still fine, so this is said by
/// [`Zip::refuses_extraction`] rather than here. Refuses outright a record
/// on another disk than the first: a ZIP that is one file has only that
/// one, and a split ZIP's records reach the crate rewritten to it (see
/// [`open_split`]).
fn check_records(reader: Reader, dir_start: u64) -> Result<(Option<String>, usize)> {
    let mut r = BufReader::with_capacity(1 << 20, reader);
    r.seek(SeekFrom::Start(dir_start))?;
    let mut seen = std::collections::HashSet::new();
    let mut duplicate = None;
    let mut count = 0usize;
    let mut fixed = [0u8; 46];
    loop {
        // The records end where the end records begin, or with the file.
        match r.read_exact(&mut fixed) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e).context("reading the ZIP central directory"),
        }
        if u32_at(&fixed, 0) != Some(CDFH) {
            break;
        }
        count += 1;
        let len = |at| u16_at(&fixed, at).map_or(0, usize::from);
        let mut name = vec![0; len(28)];
        r.read_exact(&mut name)
            .context("reading the ZIP central directory")?;
        let mut extra = vec![0; len(30)];
        r.read_exact(&mut extra)
            .context("reading the ZIP central directory")?;
        r.seek_relative(len(32) as i64)?;
        if duplicate.is_none() && !seen.insert(name.clone()) {
            duplicate = Some(format!(
                "'{}' appears more than once in the archive, so which copy is the file depends \
                 on the tool that reads it; HatchZip does not extract it",
                crate::one_line(&*String::from_utf8_lossy(&name))
            ));
        }
        // A ZIP64 writer may saturate the disk to 0xFFFF and keep the real
        // one in the ZIP64 extra field.
        let disk = if len(34) == 0xFFFF {
            let mut record = fixed.to_vec();
            record.extend_from_slice(&name);
            record.extend_from_slice(&extra);
            let saved_pos = r.stream_position()?;
            let resolved = resolve_single_record(&mut r, dir_start, &record);
            r.seek(SeekFrom::Start(saved_pos))?;
            resolved.map_or(0xFFFF, |v| v.disk)
        } else {
            len(34) as u64
        };
        if disk != 0 {
            bail!(
                "'{}' is recorded on part {} of a split ZIP, but this archive is one file. Put \
                 every part of the split ZIP next to it and open its .z01 part. Nothing was \
                 modified",
                String::from_utf8_lossy(&name),
                disk + 1
            );
        }
    }
    Ok((duplicate, count))
}

/// The end records of a ZIP that is one file must say so. The last segment
/// of a native split ZIP on its own looks like a ZIP, and entries stored in
/// it even read, but the rest of its index points into the other segments,
/// and extracting it in place would cut that index away.
fn refuse_lone_segment(storage: &Storage) -> Result<()> {
    let len = storage.original_len();
    let want = len.min(END_SEARCH);
    let mut r = storage.reader(None);
    let t = read_at(&mut r, len - want, want as usize)?;
    // Only the record nearest the end is this file's. A comment can hold a
    // record of its own, and a normal ZIP can store a native split set as
    // entries, which puts the last segment's record near the outer one; the
    // bytes after a comment do not change which record ends the file.
    let Some(&at) = eocd_candidates(&t).first() else {
        return Ok(());
    };
    let mut this = u32::from(u16_at(&t, at + 4).unwrap_or(0));
    let mut cd = u32::from(u16_at(&t, at + 6).unwrap_or(0));
    let locator = (at >= 20 && u32_at(&t, at - 20) == Some(ZIP64_LOCATOR)).then(|| at - 20);
    let disks = locator.and_then(|l| u32_at(&t, l + 16)).unwrap_or(1);
    // A ZIP64 writer may saturate both to 0xFFFF and keep the real numbers
    // in the ZIP64 end record. One that cannot be found stays saturated,
    // and is refused.
    if let Some(l) = locator
        && (this == 0xFFFF || cd == 0xFFFF)
    {
        // Searched for in what was read, so a self-extractor's offsets do
        // not matter; else where the locator says, if it ends there.
        let found = zip64_end_for_locator(&mut r, &t, len - want, l).map(|(_, rec)| rec);
        if let Some(rec) = found {
            if this == 0xFFFF {
                this = u32_at(&rec, 16).unwrap_or(0xFFFF);
            }
            if cd == 0xFFFF {
                cd = u32_at(&rec, 20).unwrap_or(0xFFFF);
            }
        }
    }
    if this != 0 || cd != 0 || disks > 1 {
        let path = storage.primary();
        bail!(
            "{} is the last part of a split ZIP: its index points into the other parts, such as \
             {}, which are not next to it. Put every part in the same folder and open it again. \
             Nothing was modified",
            path.display(),
            path.with_extension("z01").display()
        );
    }
    Ok(())
}

/// Why the index the zip crate read may not be trusted to cut and remove
/// the archive by, if it may not: it names no entries while the file holds
/// bytes before it, or another end record that fits holds together as
/// well and is not part of an entry's data. A comment can hold a whole end
/// record of its own, and the crate takes
/// the one nearest the end. Reading the archive while it is kept goes by
/// that record as other tools do; only cutting it needs the doubt settled.
/// The rule is the one [`rebuild_index`] applies to the saved tail.
fn index_doubt<R: Read + Seek>(
    storage: &Storage,
    zip: &mut ZipArchive<R>,
) -> Result<Option<ZipRefusal>> {
    let len = storage.original_len();
    let want = len.min(END_SEARCH);
    let base = len - want;
    let mut r = storage.reader(None);
    let t = read_at(&mut r, base, want as usize)?;
    let candidates = eocd_candidates(&t);
    if zip.is_empty() {
        let end_start = match candidates.first() {
            Some(&at) if at >= 20 && u32_at(&t, at - 20) == Some(ZIP64_LOCATOR) => {
                zip64_end_for_locator(&mut r, &t, base, at - 20)
                    .map_or(base + at as u64, |(o, _)| o)
            }
            Some(&at) => base + at as u64,
            None => 0,
        };
        if end_start > 0 || zip.central_directory_start() > zip.offset() {
            return Ok(Some(ZipRefusal::Unlisted(
                "this ZIP's index names no entries, yet the file holds data before it, so \
                 extracting it in place would only delete it. Nothing was modified"
                    .into(),
            )));
        }
    }
    if candidates.len() < 2 {
        return Ok(None);
    }
    if candidates.len() > MAX_END_RECORDS {
        return Ok(Some(ZipRefusal::Ambiguous));
    }
    // Every central directory a record claims is read in one go, from the
    // lowest, as far back as a saved tail may reach. A record whose
    // directory lies further back is not counted as holding together.
    let lowest = len.saturating_sub(crate::engine::max_tail());
    let mut from = base;
    let mut claimed = Vec::with_capacity(candidates.len());
    for &at in &candidates {
        let start = claimed_start(&mut r, &t, base, at);
        if let Some(start) = start.filter(|&start| start >= lowest) {
            from = from.min(start);
        }
        claimed.push(start);
    }
    let all = Tail {
        start: from,
        bytes: read_at(&mut r, from, (len - from) as usize)?,
    };
    // Each record that holds together, as the bytes it spans: from its
    // central directory, through the record itself, to the end of its
    // comment.
    let mut holding: Vec<(Option<u64>, u64, u64)> = candidates
        .iter()
        .zip(claimed)
        .filter(|&(&at, _)| {
            rebuild_from(&all, (base - from) as usize + at, len, Zip64Mode::Compact).is_ok()
        })
        .map(|(&at, start)| {
            let comment = u64::from(u16_at(&t, at + 20).unwrap_or(0));
            let record = base + at as u64;
            (start, record, record + 22 + comment)
        })
        .collect();
    if holding.len() < 2 {
        return Ok(None);
    }
    // A ZIP whose last entries are stored ZIPs (a .jar, an .apk) has their
    // end records near its own, and each holds together. One that lies
    // wholly inside an entry's data in the index the crate read is that
    // entry's content. The crate refuses entries that run into its central
    // directory, so such a record lies before that directory and cannot be
    // in its comment. Only counted when the crate's record is one of those
    // that hold, so the entries it read are measured against a record this
    // check accepts, and when that record is not itself in the comment of
    // another, whose entries would then be the ones that matter.
    let own = zip.central_directory_start();
    let own_record = holding
        .iter()
        .find(|&&(start, _, _)| start == Some(own))
        .map(|&(_, record, _)| record);
    let in_a_comment = |at: u64| {
        holding
            .iter()
            .any(|&(_, record, end)| record + 22 <= at && at < end)
    };
    if let Some(own_record) = own_record.filter(|&at| !in_a_comment(at)) {
        let mut data = Vec::with_capacity(zip.len());
        for i in 0..zip.len() {
            let f = zip.by_index_raw(i)?;
            let start = f.data_start().unwrap_or(f.header_start());
            if let Some(end) = start.checked_add(f.compressed_size()) {
                data.push(start..end);
            }
        }
        holding.retain(|&(start, record, end)| {
            record == own_record
                || !start.is_some_and(|start| {
                    data.iter()
                        .any(|d| d.start <= start && end <= d.end && d.end <= own)
                })
        });
    }
    Ok((holding.len() > 1).then_some(ZipRefusal::Ambiguous))
}

/// Where the central directory the end record at `at` in `t` (which starts
/// at `base` in the archive) claims begins, reading the ZIP64 end record
/// where a locator comes before it.
fn claimed_start(r: &mut Reader, t: &[u8], base: u64, at: usize) -> Option<u64> {
    if at >= 20 && u32_at(t, at - 20) == Some(ZIP64_LOCATOR) {
        zip64_end_for_locator(r, t, base, at - 20)
            .and_then(|(end, rec)| end.checked_sub(u64_at(&rec, 40)?))
    } else {
        u32_at(t, at + 12).and_then(|s| (base + at as u64).checked_sub(u64::from(s)))
    }
}

/// Where the index the zip crate read ends: after the comment of the end
/// record that claims its central directory. `None` if no record near the
/// end claims it, which [`index_doubt`] and the crate itself deal with.
fn index_end<R: Read + Seek>(storage: &Storage, zip: &ZipArchive<R>) -> Result<Option<u64>> {
    let len = storage.original_len();
    let want = len.min(END_SEARCH);
    let base = len - want;
    let mut r = storage.reader(None);
    let t = read_at(&mut r, base, want as usize)?;
    let own = zip.central_directory_start();
    Ok(eocd_candidates(&t)
        .into_iter()
        .find(|&at| claimed_start(&mut r, &t, base, at) == Some(own))
        .map(|at| base + at as u64 + 22 + u64::from(u16_at(&t, at + 20).unwrap_or(0))))
}

const CDFH: u32 = 0x0201_4b50;
const EOCD: u32 = 0x0605_4b50;
const ZIP64_EOCD: u32 = 0x0606_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const LOCAL: u32 = 0x0403_4b50;
const DESCRIPTOR: u32 = 0x0807_4b50;

/// How far from the end the end of central directory record can start: its
/// 22 bytes, the longest comment, and the ZIP64 locator before it.
const END_SEARCH: u64 = 22 + 0xFFFF + 20;

/// How many records that fit before the end are read before the tail is
/// refused. A comment can nest thousands of them, each claiming a central
/// directory up to itself, which would take minutes to read and reject.
const MAX_END_RECORDS: usize = 8;

/// Every end-of-archive record in `t`, the one nearest the end first: each
/// signature whose comment fits in what is left. A comment can hold a
/// signature that also fits, so all of them are returned; the callers
/// keep the one that holds together and refuse a set where two do.
fn eocd_candidates(t: &[u8]) -> Vec<usize> {
    (0..t.len().saturating_sub(21))
        .rev()
        .filter(|&i| {
            u32_at(t, i) == Some(EOCD)
                && u16_at(t, i + 20).is_some_and(|n| i + 22 + n as usize <= t.len())
        })
        .collect()
}

/// The ZIP64 end record in `t` that ends where the locator at `locator`
/// starts, searched for from the end.
fn zip64_end_in(t: &[u8], locator: usize) -> Option<usize> {
    (0..locator.saturating_sub(55)).rev().find(|&i| {
        u32_at(t, i) == Some(ZIP64_EOCD)
            && u64_at(t, i + 4).and_then(|n| (i as u64).checked_add(12)?.checked_add(n))
                == Some(locator as u64)
    })
}

/// File offset and 56-byte fixed header of the ZIP64 end record named by the
/// locator at `locator` in `t` (where `t` begins at `base`).
fn zip64_end_for_locator(
    r: &mut Reader,
    t: &[u8],
    base: u64,
    locator: usize,
) -> Option<(u64, [u8; 56])> {
    if let Some(i) = zip64_end_in(t, locator) {
        return Some((base + i as u64, t[i..i + 56].try_into().ok()?));
    }
    let loc_at = base + locator as u64;
    let o = u64_at(t, locator + 8).filter(|&o| o.checked_add(56).is_some_and(|e| e <= loc_at))?;
    let buf: [u8; 56] = read_at(r, o, 56).ok()?.try_into().ok()?;
    (u32_at(&buf, 0) == Some(ZIP64_EOCD)
        && u64_at(&buf, 4).and_then(|n| o.checked_add(12)?.checked_add(n)) == Some(loc_at))
    .then_some((o, buf))
}

fn read_at(r: &mut Reader, at: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0; len];
    r.seek(SeekFrom::Start(at))?;
    r.read_exact(&mut buf).context("reading the ZIP archive")?;
    Ok(buf)
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// A new central directory and end records for the entries that start below
/// `keep`, to be written at `keep`. The records come from the saved tail as
/// they are: the local header offsets in them still point at the same bytes,
/// since nothing below `keep` moves.
#[cfg(test)]
pub fn rebuild_index(tail: &Tail, keep: u64) -> Result<Vec<u8>> {
    rebuild_index_with(tail, keep, Zip64Mode::Probe)
}

pub(crate) fn rebuild_index_with(tail: &Tail, keep: u64, mode: Zip64Mode) -> Result<Vec<u8>> {
    let t = &tail.bytes;
    // The saved tail is HatchZip's own write, but the archive it came from
    // can hold a forged record in its comment. As for a split set, every
    // record that fits is read and only one that holds together is used.
    let mut built = Vec::new();
    let candidates = eocd_candidates(t);
    if candidates.len() > MAX_END_RECORDS {
        return Err(damaged_tail());
    }
    for &eocd in &candidates {
        if let Ok(bytes) = rebuild_from(tail, eocd, keep, mode) {
            built.push(bytes);
        }
    }
    if built.len() == 1 {
        return Ok(built.remove(0));
    }
    Err(damaged_tail())
}

/// The index rebuilt from the end record at `eocd`, if that record holds
/// together: its central directory must run exactly to where it starts and
/// hold the number of entries it declares.
fn rebuild_from(tail: &Tail, eocd: usize, keep: u64, mode: Zip64Mode) -> Result<Vec<u8>> {
    let t = &tail.bytes;
    let tail_start = tail.start;
    let comment_len = u16_at(t, eocd + 20).ok_or_else(damaged_tail)? as usize;
    let comment = &t[eocd + 22..eocd + 22 + comment_len];

    let zip64 = eocd >= 20 && u32_at(t, eocd - 20) == Some(ZIP64_LOCATOR);
    let (cd_end, cd_size, cd_offset, declared) = if zip64 {
        let record = zip64_end_in(t, eocd - 20).ok_or_else(damaged_tail)?;
        let size = u64_at(t, record + 40).ok_or_else(damaged_tail)?;
        let offset = u64_at(t, record + 48).ok_or_else(damaged_tail)?;
        let declared = u64_at(t, record + 32).ok_or_else(damaged_tail)?;
        (record, size, offset, declared)
    } else {
        let size = u32_at(t, eocd + 12).ok_or_else(damaged_tail)?;
        let offset = u32_at(t, eocd + 16).ok_or_else(damaged_tail)?;
        let declared = u32::from(u16_at(t, eocd + 10).ok_or_else(damaged_tail)?);
        (
            eocd,
            u64::from(size),
            u64::from(offset),
            u64::from(declared),
        )
    };
    let cd_start = (cd_end as u64)
        .checked_sub(cd_size)
        .ok_or_else(damaged_tail)? as usize;
    // Self-extractors made by gluing a stub onto a ZIP keep offsets relative
    // to the ZIP, while adjusted ones count from the start of the file. The
    // difference is carried over, so the new index uses the same convention
    // and the stub still finds it.
    let cd_start_abs = tail_start + cd_start as u64;
    let shift = cd_start_abs
        .checked_sub(cd_offset)
        .ok_or_else(damaged_tail)?;

    let mut records = Vec::new();
    let (mut count, mut walked) = (0u64, 0u64);
    let (mut saw_fixed, mut saw_padded_compact) = (false, false);
    let mut at = cd_start;
    while at < cd_end {
        if u32_at(t, at) != Some(CDFH) {
            return Err(damaged_tail());
        }
        let name_len = u16_at(t, at + 28).ok_or_else(damaged_tail)? as usize;
        let extra_len = u16_at(t, at + 30).ok_or_else(damaged_tail)? as usize;
        let comment_len = u16_at(t, at + 32).ok_or_else(damaged_tail)? as usize;
        let len = 46 + name_len + extra_len + comment_len;
        let record = t.get(at..at + len).ok_or_else(damaged_tail)?;
        let (compact, fixed) = record_readings(record).ok_or_else(damaged_tail)?;
        let chosen = match (mode, fixed) {
            (_, None) | (Zip64Mode::Compact, _) => compact,
            (Zip64Mode::Fixed, Some(fv)) => fv,
            (Zip64Mode::Probe, Some(fv)) => {
                let mut read_tail = |pos: u64, n: usize| from_tail(tail, pos, n);
                let c_pos = compact.offset.checked_add(shift).ok_or_else(damaged_tail)?;
                let f_pos = fv.offset.checked_add(shift).ok_or_else(damaged_tail)?;
                let c_ok = compact.disk == 0
                    && local_header_matches(&mut read_tail, cd_start_abs, c_pos, record, &compact);
                let f_ok = fv.disk == 0
                    && local_header_matches(&mut read_tail, cd_start_abs, f_pos, record, &fv);
                match (c_ok, f_ok) {
                    (true, false) => {
                        saw_padded_compact = true;
                        compact
                    }
                    (false, true) => {
                        saw_fixed = true;
                        fv
                    }
                    _ => return Err(damaged_tail()),
                }
            }
        };
        if saw_fixed && saw_padded_compact {
            return Err(damaged_tail());
        }
        if chosen.offset.checked_add(shift).ok_or_else(damaged_tail)? < keep {
            records.extend_from_slice(record);
            count += 1;
        }
        walked += 1;
        at += len;
    }
    if at != cd_end || walked != declared {
        return Err(damaged_tail());
    }

    let cd_offset = keep.checked_sub(shift).ok_or_else(damaged_tail)?;
    let cd_size = records.len() as u64;
    let mut out = records;
    end_records(&mut out, zip64, 0, count, cd_size, cd_offset, comment);
    Ok(out)
}

/// The message every failed rebuild carries.
fn damaged_tail() -> anyhow::Error {
    anyhow!("the saved ZIP index is damaged. Run extract to complete the extraction")
}

/// End records for a central directory of `count` records and `cd_size`
/// bytes that starts `cd_offset` into disk `disk`, the last disk, with the
/// ZIP64 end record and its locator first when `zip64` is set or a value
/// needs them. Saturated values tell readers to take them from the ZIP64
/// record.
fn end_records(
    out: &mut Vec<u8>,
    zip64: bool,
    disk: u32,
    count: u64,
    cd_size: u64,
    cd_offset: u64,
    comment: &[u8],
) {
    let zip64 = zip64
        || count >= 0xFFFF
        || cd_size >= 0xFFFF_FFFF
        || cd_offset >= 0xFFFF_FFFF
        || disk >= 0xFFFF;
    if zip64 {
        let record_offset = cd_offset + cd_size;
        out.extend(ZIP64_EOCD.to_le_bytes());
        // Size of the rest of the record, without extensible data.
        out.extend(44u64.to_le_bytes());
        // Made by and needed: 4.5, the first version with ZIP64.
        out.extend(45u16.to_le_bytes());
        out.extend(45u16.to_le_bytes());
        out.extend(disk.to_le_bytes());
        out.extend(disk.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(cd_size.to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend(ZIP64_LOCATOR.to_le_bytes());
        out.extend(disk.to_le_bytes());
        out.extend(record_offset.to_le_bytes());
        out.extend((disk + 1).to_le_bytes());
    }
    let count16 = count.min(0xFFFF) as u16;
    let disk16 = disk.min(0xFFFF) as u16;
    out.extend(EOCD.to_le_bytes());
    out.extend(disk16.to_le_bytes());
    out.extend(disk16.to_le_bytes());
    out.extend(count16.to_le_bytes());
    out.extend(count16.to_le_bytes());
    out.extend((cd_size.min(0xFFFF_FFFF) as u32).to_le_bytes());
    out.extend((cd_offset.min(0xFFFF_FFFF) as u32).to_le_bytes());
    out.extend((comment.len() as u16).to_le_bytes());
    out.extend_from_slice(comment);
}

/// The format name of a native split ZIP (`game.z01`, ..., `game.zip`) in
/// the journal. Builds that don't know it refuse the journal before they
/// read the archive.
pub const SPLIT: &str = "split-zip";

/// The most a split ZIP's central directory may hold, the same bound the
/// engine puts on any archive's saved tail. It is read into memory twice:
/// as stored, and rewritten for the zip crate.
const MAX_INDEX: u64 = 1_000_000_000;

/// A native split ZIP's index, read from the end of the set, with every
/// (disk, offset) pair mapped to an offset in the joined set: part `d`
/// starts at `parts[d].start`, and an offset counts from the start of its
/// segment file, the split marker in `.z01` included.
/// How central directory ZIP64 (`0x0001`) blocks are read when the compact
/// and fixed-slot interpretations disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Zip64Mode {
    /// Fresh open: probe the local headers and sizes in the archive, and
    /// accept a disagreed record only when one reading matches.
    Probe,
    /// Existing or compact journals: always use the compact reading.
    Compact,
    /// Journals written at `FIXED_ZIP64_VERSION`: use the fixed-slot reading
    /// verified when the run began.
    Fixed,
}

impl Zip64Mode {
    pub(crate) fn from_journal(fixed_zip64: bool) -> Self {
        if fixed_zip64 {
            Self::Fixed
        } else {
            Self::Compact
        }
    }
}

pub(super) struct SplitIndex {
    /// Where the central directory starts in the joined set.
    cd_start: u64,
    /// The central directory as stored.
    records: Vec<u8>,
    /// Each record's local header in the joined set, its byte range in
    /// `records`, and its resolved values, in central directory order.
    entries: Vec<(u64, Range<usize>, RecordValues)>,
    comment: Vec<u8>,
    zip64: bool,
    /// Whether any record required the fixed-slot ZIP64 reading over compact.
    fixed_zip64: bool,
}

fn damaged(why: &str) -> anyhow::Error {
    Damaged(anyhow!(
        "the index of this split ZIP is damaged: {why}. Nothing was modified"
    ))
    .into()
}

/// The offset in the joined set of `off` bytes into disk `disk`. An offset
/// at the very end of a segment that is not the last is the start of the
/// next one, as a writer that closes a segment right before a header may
/// record it.
fn joined(parts: &[Part], disk: u64, off: u64) -> Option<u64> {
    let disk = usize::try_from(disk).ok()?;
    let p = parts.get(disk)?;
    let last = disk + 1 == parts.len();
    (off < p.len || (!last && off == p.len)).then_some(p.start + off)
}

/// A central directory record's sizes, local header offset and disk.
/// APPNOTE 4.5.3 lists only the fixed fields that are saturated, in this
/// order, though some writers emit the full 24-byte or 28-byte block (or
/// pair both sizes) whenever any field overflows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecordValues {
    pub(crate) uncompressed: u64,
    pub(crate) compressed: u64,
    pub(crate) offset: u64,
    pub(crate) disk: u64,
}

/// Returns the compact APPNOTE 4.5.3 reading of `record` together with the
/// fixed-slot reading when a full (24/28-byte) or paired-sizes (16/20-byte)
/// `0x0001` block is longer than `compact_len` and yields different values.
fn record_readings(record: &[u8]) -> Option<(RecordValues, Option<RecordValues>)> {
    let name_len = u16_at(record, 28)? as usize;
    let extra_len = u16_at(record, 30)? as usize;
    let mut extra = record.get(46 + name_len..46 + name_len + extra_len)?;
    let base = RecordValues {
        uncompressed: u32_at(record, 24)?.into(),
        compressed: u32_at(record, 20)?.into(),
        offset: u32_at(record, 42)?.into(),
        disk: u16_at(record, 34)?.into(),
    };
    let saturated = [
        base.uncompressed == 0xFFFF_FFFF,
        base.compressed == 0xFFFF_FFFF,
        base.offset == 0xFFFF_FFFF,
        base.disk == 0xFFFF,
    ];
    if !saturated.contains(&true) {
        return Some((base, None));
    }
    let compact_len = 8 * usize::from(saturated[0])
        + 8 * usize::from(saturated[1])
        + 8 * usize::from(saturated[2])
        + 4 * usize::from(saturated[3]);
    while extra.len() >= 4 {
        let id = u16_at(extra, 0)?;
        let len = u16_at(extra, 2)? as usize;
        let body = extra.get(4..4 + len)?;
        if id == 0x0001 {
            let mut compact = base;
            let mut at = 0;
            for (i, field) in [
                &mut compact.uncompressed,
                &mut compact.compressed,
                &mut compact.offset,
            ]
            .into_iter()
            .enumerate()
            {
                if saturated[i] {
                    *field = u64_at(body, at)?;
                    at += 8;
                }
            }
            if saturated[3] {
                compact.disk = u32_at(body, at)?.into();
            }

            let full_layout = body.len() > compact_len
                && ((body.len() == 24 && !saturated[3]) || body.len() == 28);
            let paired_sizes = body.len() > compact_len
                && !saturated[2]
                && body.len() == 16 + 4 * usize::from(saturated[3]);
            let fixed = if full_layout || paired_sizes {
                let mut fv = base;
                if saturated[0] {
                    fv.uncompressed = u64_at(body, 0)?;
                }
                if saturated[1] {
                    fv.compressed = u64_at(body, 8)?;
                }
                if saturated[2] {
                    fv.offset = u64_at(body, 16)?;
                }
                if saturated[3] {
                    let disk_at = if full_layout { 24 } else { 16 };
                    fv.disk = u32_at(body, disk_at)?.into();
                }
                (fv != compact).then_some(fv)
            } else {
                None
            };
            return Some((compact, fixed));
        }
        extra = &extra[4 + len..];
    }
    None
}

/// Checks whether `header` in `[0, archive_end)` holds a local file header
/// for `record` whose sizes (in the local header or its data descriptor)
/// match `v`.
fn local_header_matches(
    read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
    archive_end: u64,
    header: u64,
    record: &[u8],
    v: &RecordValues,
) -> bool {
    let Some(name_len) = u16_at(record, 28).map(usize::from) else {
        return false;
    };
    let Some(name) = record.get(46..46 + name_len) else {
        return false;
    };
    let Some(after_fixed) = header.checked_add(30) else {
        return false;
    };
    if after_fixed > archive_end {
        return false;
    }
    let Ok(local) = read(header, 30) else {
        return false;
    };
    let flags = u16_at(&local, 6).unwrap_or(0);
    let cd_flags = u16_at(record, 8).unwrap_or(0);
    if u32_at(&local, 0) != Some(LOCAL)
        || u16_at(&local, 8) != u16_at(record, 10)
        || flags & 1 != cd_flags & 1
        || u16_at(&local, 26).map(usize::from) != Some(name_len)
    {
        return false;
    }
    let local_extra_len = u16_at(&local, 28).map_or(0, usize::from);
    let Some(var_len) = name_len.checked_add(local_extra_len) else {
        return false;
    };
    let Some(data_start) = after_fixed.checked_add(var_len as u64) else {
        return false;
    };
    let Some(data_end) = data_start.checked_add(v.compressed) else {
        return false;
    };
    if data_end > archive_end {
        return false;
    }
    let Ok(var) = read(after_fixed, var_len) else {
        return false;
    };
    if var.get(..name_len) != Some(name) {
        return false;
    }
    let Some(crc) = u32_at(record, 16) else {
        return false;
    };
    if flags & 0x0008 == 0 {
        if u32_at(&local, 14) != Some(crc) {
            return false;
        }
        let mut comp = u64::from(u32_at(&local, 18).unwrap_or(0));
        let mut uncomp = u64::from(u32_at(&local, 22).unwrap_or(0));
        if comp == 0xFFFF_FFFF || uncomp == 0xFFFF_FFFF {
            let mut extra = &var[name_len..];
            let mut resolved = false;
            while extra.len() >= 4 {
                let id = u16_at(extra, 0).unwrap_or(0);
                let len = u16_at(extra, 2).map_or(0, usize::from);
                let Some(body) = extra.get(4..4 + len) else {
                    return false;
                };
                if id == 0x0001 {
                    if body.len() >= 16 {
                        if uncomp == 0xFFFF_FFFF {
                            let Some(u) = u64_at(body, 0) else {
                                return false;
                            };
                            uncomp = u;
                        }
                        if comp == 0xFFFF_FFFF {
                            let Some(c) = u64_at(body, 8) else {
                                return false;
                            };
                            comp = c;
                        }
                        resolved = true;
                    } else if body.len() == 8 && (uncomp == 0xFFFF_FFFF) != (comp == 0xFFFF_FFFF) {
                        let Some(val) = u64_at(body, 0) else {
                            return false;
                        };
                        if uncomp == 0xFFFF_FFFF {
                            uncomp = val;
                        } else {
                            comp = val;
                        }
                        resolved = true;
                    }
                    break;
                }
                extra = &extra[4 + len..];
            }
            if !resolved {
                return false;
            }
        }
        comp == v.compressed && uncomp == v.uncompressed
    } else {
        let local_comp = u64::from(u32_at(&local, 18).unwrap_or(0));
        let local_uncomp = u64::from(u32_at(&local, 22).unwrap_or(0));
        if (local_comp != 0 && local_comp != 0xFFFF_FFFF && local_comp != v.compressed)
            || (local_uncomp != 0 && local_uncomp != 0xFFFF_FFFF && local_uncomp != v.uncompressed)
        {
            return false;
        }
        let avail = archive_end.saturating_sub(data_end).min(24) as usize;
        if avail < 12 {
            return false;
        }
        let Ok(after) = read(data_end, avail) else {
            return false;
        };
        let desc_len = descriptor_len(&after, crc, v.compressed, v.uncompressed);
        desc_len > 0
            && data_end
                .checked_add(desc_len)
                .is_some_and(|e| e <= archive_end)
    }
}

fn resolve_single_record<R: Read + Seek>(
    r: &mut R,
    archive_end: u64,
    record: &[u8],
) -> Option<RecordValues> {
    let (compact, fixed) = record_readings(record)?;
    let Some(fv) = fixed else {
        return Some(compact);
    };
    let mut read = |pos: u64, len: usize| -> Result<Vec<u8>> {
        r.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0; len];
        r.read_exact(&mut buf)?;
        Ok(buf)
    };
    let c_ok = compact.disk == 0
        && local_header_matches(&mut read, archive_end, compact.offset, record, &compact);
    let f_ok = fv.disk == 0 && local_header_matches(&mut read, archive_end, fv.offset, record, &fv);
    match (c_ok, f_ok) {
        (true, false) => Some(compact),
        (false, true) => Some(fv),
        _ => None,
    }
}

/// The end record is authoritative: the set must have exactly the parts it
/// names, `this + 1`, no fewer and no more.
fn check_part_count(parts: &[Part], this: u64) -> Result<()> {
    let n = parts.len() - 1;
    let first = &parts[0].path;
    if this > n as u64 {
        let missing = storage::split_zip_segment(first, n).unwrap_or_else(|| first.clone());
        let why = format!(
            "{} is missing: this split ZIP has {} parts. Put the \
             missing parts next to {} and try again. Nothing was modified",
            missing.display(),
            this + 1,
            first.display()
        );
        return Err(super::MissingVolume::because(missing, why).into());
    }
    if this < n as u64 {
        bail!(
            "{} does not belong to this split ZIP, whose index says it has {} {}. Move it away \
             and try again. Nothing was modified",
            parts[this as usize].path.display(),
            this + 1,
            if this == 0 { "part" } else { "parts" }
        );
    }
    Ok(())
}

/// Reads a split set's end records and central directory through `read`,
/// which serves `len` bytes at an offset in the joined set, from `lowest`
/// up. Everything a later step relies on is checked here: the number of
/// segments the end record names, that every (disk, offset) lies inside
/// its segment, and that the central directory runs without a gap up to
/// the end records.
///
/// The real end record's own comment can hold a forged one, so every
/// record that fits the end of the set is read, and the set is accepted
/// only when exactly one of them holds together.
pub(super) fn parse_split(
    read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
    lowest: u64,
    parts: &[Part],
    mode: Zip64Mode,
) -> Result<SplitIndex> {
    let n = parts.len() - 1;
    let total = parts[n].start + parts[n].len;
    let want = (total - lowest).min(END_SEARCH);
    let t = read(total - want, want as usize)?;
    let candidates = eocd_candidates(&t);
    if candidates.is_empty() {
        return Err(damaged("the last part has no end record"));
    }
    if candidates.len() > MAX_END_RECORDS {
        return Err(damaged(&format!(
            "the last part ends in more than {MAX_END_RECORDS} end records, so the real one \
             cannot be told from a forged one"
        )));
    }
    let mut valid = Vec::new();
    let mut only = None;
    for &at in &candidates {
        match parse_end_record(&t, at, total - want, lowest, parts, read, mode) {
            Ok(index) => valid.push(index),
            // A lone record reports its own failure, so a set that is
            // merely damaged still says what is wrong with it.
            Err(e) if candidates.len() == 1 => only = Some(e),
            Err(_) => {}
        }
    }
    if valid.len() == 1 {
        return Ok(valid.remove(0));
    }
    if valid.is_empty() {
        return Err(only.unwrap_or_else(|| {
            damaged("no end record at the end of the last part holds together")
        }));
    }
    Err(damaged(
        "the last part ends in more than one readable index, so the real one cannot be told \
         from a forged one",
    ))
}

/// One end-of-archive record at `at` bytes into `t`, whose first byte sits
/// at `base` in the joined set.
fn parse_end_record(
    t: &[u8],
    at: usize,
    base: u64,
    lowest: u64,
    parts: &[Part],
    read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
    mode: Zip64Mode,
) -> Result<SplitIndex> {
    let eocd = base + at as u64;
    let short = |i: usize| u64::from(u16_at(t, at + i).unwrap_or(0));
    let word = |i: usize| u64::from(u32_at(t, at + i).unwrap_or(0));
    let comment = t[at + 22..at + 22 + short(20) as usize].to_vec();
    let (mut this, mut cd_disk) = (short(4), short(6));
    let (mut on_this, mut count) = (short(8), short(10));
    let (mut cd_size, mut cd_off) = (word(12), word(16));
    let mut end_start = eocd;
    // Checked first when the end record holds the count itself, so a
    // missing part is named as such and not as damage it causes further on.
    if this != 0xFFFF {
        check_part_count(parts, this)?;
    }

    let locator = (at >= 20)
        .then(|| &t[at - 20..at])
        .filter(|l| u32_at(l, 0) == Some(ZIP64_LOCATOR));
    if let Some(l) = locator {
        let field = |i| u64_at(l, i).unwrap_or(0);
        let disk = u64::from(u32_at(l, 4).unwrap_or(0));
        let disks = u64::from(u32_at(l, 16).unwrap_or(0));
        // The ZIP64 record is on a part past the last one here: the set
        // has a gap, which can't place the record. Name the gap instead.
        if disk >= parts.len() as u64 {
            check_part_count(parts, disk)?;
        }
        let record = joined(parts, disk, field(8))
            .ok_or_else(|| damaged("the ZIP64 end record is outside the set"))?;
        let loc = eocd - 20;
        if record.checked_add(56).is_none_or(|e| e > loc) || record < lowest {
            return Err(damaged("the ZIP64 end record overlaps its locator"));
        }
        let r = read(record, 56)?;
        let size = u64_at(&r, 4).unwrap_or(0);
        if u32_at(&r, 0) != Some(ZIP64_EOCD)
            || record.checked_add(12).and_then(|e| e.checked_add(size)) != Some(loc)
        {
            return Err(damaged(
                "there is no ZIP64 end record where its locator points",
            ));
        }
        // A saturated field is in the ZIP64 record; one that is not must
        // agree with it.
        let take = |short: u64, long: u64, full: u64| -> Result<u64> {
            if short == full || short == long {
                Ok(long)
            } else {
                Err(damaged("the end record and the ZIP64 end record disagree"))
            }
        };
        this = take(this, u64::from(u32_at(&r, 16).unwrap_or(0)), 0xFFFF)?;
        cd_disk = take(cd_disk, u64::from(u32_at(&r, 20).unwrap_or(0)), 0xFFFF)?;
        on_this = take(on_this, u64_at(&r, 24).unwrap_or(0), 0xFFFF)?;
        count = take(count, u64_at(&r, 32).unwrap_or(0), 0xFFFF)?;
        cd_size = take(cd_size, u64_at(&r, 40).unwrap_or(0), 0xFFFF_FFFF)?;
        cd_off = take(cd_off, u64_at(&r, 48).unwrap_or(0), 0xFFFF_FFFF)?;
        // Writers disagree on this count; only a wrong one that says
        // several parts is refused.
        if disks > 1 && disks != this + 1 {
            return Err(damaged("the ZIP64 locator counts another number of parts"));
        }
        end_start = record;
    }

    check_part_count(parts, this)?;
    if parts.len() == 1 && (on_this != count || at + 22 + comment.len() != t.len()) {
        return Err(damaged("inconsistent entry count or trailing data"));
    }
    if on_this > count {
        return Err(damaged(
            "the last part holds more entries than the whole archive",
        ));
    }
    let cd_start = joined(parts, cd_disk, cd_off)
        .ok_or_else(|| damaged("the central directory is outside the set"))?;
    if cd_start.checked_add(cd_size) != Some(end_start) || cd_start < lowest {
        return Err(damaged(
            "the central directory does not end where the end records begin",
        ));
    }
    if cd_size > MAX_INDEX {
        return Err(Unsupported(anyhow!(
            "the index of this split ZIP is larger than HatchZip keeps in memory. Nothing was \
             modified"
        ))
        .into());
    }
    let records = read(cd_start, cd_size as usize)?;

    let mut entries = Vec::new();
    let (mut saw_fixed, mut saw_padded_compact) = (false, false);
    let mut at = 0;
    while at < records.len() {
        let r = &records[at..];
        if r.len() < 46 || u32_at(r, 0) != Some(CDFH) {
            return Err(damaged("a record is not where the previous one ends"));
        }
        let field = |i| u16_at(r, i).map_or(0, usize::from);
        let len = 46 + field(28) + field(30) + field(32);
        let record = r
            .get(..len)
            .ok_or_else(|| damaged("a record runs past the central directory"))?;
        if field(8) & 0x2000 != 0 {
            return Err(Unsupported(anyhow!(
                "this split ZIP's central directory is encrypted, which HatchZip does not \
                 read. Nothing was modified"
            ))
            .into());
        }
        let (compact, fixed) =
            record_readings(record).ok_or_else(|| damaged("a record's ZIP64 field is missing"))?;
        let (v, header) = match (mode, fixed) {
            (_, None) | (Zip64Mode::Compact, _) => {
                let h = joined(parts, compact.disk, compact.offset)
                    .ok_or_else(|| damaged("an entry is recorded past the end of its part"))?;
                (compact, h)
            }
            (Zip64Mode::Fixed, Some(fv)) => {
                let h = joined(parts, fv.disk, fv.offset)
                    .ok_or_else(|| damaged("an entry is recorded past the end of its part"))?;
                saw_fixed = true;
                (fv, h)
            }
            (Zip64Mode::Probe, Some(fv)) => {
                let c_pos = joined(parts, compact.disk, compact.offset);
                let f_pos = joined(parts, fv.disk, fv.offset);
                let c_ok = c_pos
                    .is_some_and(|h| local_header_matches(read, cd_start, h, record, &compact));
                let f_ok =
                    f_pos.is_some_and(|h| local_header_matches(read, cd_start, h, record, &fv));
                match (c_ok, f_ok) {
                    (true, false) => {
                        saw_padded_compact = true;
                        (compact, c_pos.unwrap())
                    }
                    (false, true) => {
                        saw_fixed = true;
                        (fv, f_pos.unwrap())
                    }
                    (true, true) => {
                        return Err(damaged(
                            "a record's ZIP64 extra field matches two different local headers",
                        ));
                    }
                    (false, false) => {
                        return Err(damaged(
                            "a record's ZIP64 extra field does not match its local header",
                        ));
                    }
                }
            }
        };
        if saw_fixed && saw_padded_compact {
            return Err(damaged(
                "the central directory mixes incompatible ZIP64 extra field layouts",
            ));
        }
        entries.push((header, at..at + len, v));
        at += len;
    }
    if entries.len() as u64 != count {
        return Err(damaged(
            "the central directory holds another number of entries than the end record says",
        ));
    }
    Ok(SplitIndex {
        cd_start,
        records,
        entries,
        comment,
        zip64: locator.is_some(),
        fixed_zip64: saw_fixed,
    })
}

/// The index the zip crate is given for a split set: every record on disk 0
/// with its local header's offset in the joined set, and end records for a
/// ZIP that is one file. Records are rebuilt, not patched: the fixed
/// fields, a fresh ZIP64 field holding exactly the values that need it,
/// then every other extra field as stored. The archive comment is left
/// out. The crate looks for the end record from the end, and a comment
/// holding something like one could make it read another index than the
/// one checked here. The result depends on nothing but the stored index
/// and the part lengths, so a resume rebuilds it byte for byte.
fn normalize(index: &SplitIndex) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(index.records.len() + 1024);
    for (header, range, v) in &index.entries {
        let record = &index.records[range.clone()];
        let field = |i| u16_at(record, i).map_or(0, usize::from);
        let (name_len, extra_len) = (field(28), field(30));
        let mut fixed = record[..46].to_vec();
        let mut zip64 = Vec::new();
        for (at, value) in [(24, v.uncompressed), (20, v.compressed), (42, *header)] {
            let short = if value >= 0xFFFF_FFFF {
                zip64.extend(value.to_le_bytes());
                0xFFFF_FFFF
            } else {
                value as u32
            };
            fixed[at..at + 4].copy_from_slice(&short.to_le_bytes());
        }
        fixed[34..36].copy_from_slice(&0u16.to_le_bytes());
        let mut extra = Vec::new();
        if !zip64.is_empty() {
            extra.extend(1u16.to_le_bytes());
            extra.extend((zip64.len() as u16).to_le_bytes());
            extra.extend(zip64);
        }
        let mut rest = &record[46 + name_len..46 + name_len + extra_len];
        while rest.len() >= 4 {
            let id = u16_at(rest, 0).unwrap_or(0);
            let len = 4 + u16_at(rest, 2).map_or(0, usize::from);
            let Some(field) = rest.get(..len) else {
                break;
            };
            if id != 0x0001 {
                extra.extend_from_slice(field);
            }
            rest = &rest[len..];
        }
        // Whatever does not parse as a field stays as it was.
        extra.extend_from_slice(rest);
        let extra_len = u16::try_from(extra.len())
            .map_err(|_| damaged("a record's extra fields are too long"))?;
        fixed[30..32].copy_from_slice(&extra_len.to_le_bytes());
        out.extend(fixed);
        out.extend_from_slice(&record[46..46 + name_len]);
        out.extend(extra);
        out.extend_from_slice(&record[46 + name_len + field(30)..]);
    }
    let cd_size = out.len() as u64;
    let count = index.entries.len() as u64;
    end_records(&mut out, false, 0, count, cd_size, index.cd_start, &[]);
    Ok(out)
}

fn from_tail(tail: &Tail, at: u64, len: usize) -> Result<Vec<u8>> {
    at.checked_sub(tail.start)
        .and_then(|o| usize::try_from(o).ok())
        .and_then(|o| tail.bytes.get(o..o.checked_add(len)?))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| damaged("the saved index does not hold it"))
}

/// The first segment starts with the split marker, the marker of a split
/// that needed only one segment (APPNOTE 8.5.4), or straight with an entry.
fn check_split_start(storage: &Storage) -> Result<()> {
    let head = read_at(&mut storage.reader(None), 0, 4)?;
    if !matches!(&head[..], b"PK\x07\x08" | b"PK00" | b"PK\x03\x04") {
        return Err(Damaged(anyhow!(
            "{} does not start like the first part of a split ZIP. Nothing was modified",
            storage.primary().display()
        ))
        .into());
    }
    Ok(())
}

/// Every entry's local header is where the index says and agrees with it,
/// and so does the CRC-32 after an entry whose sizes follow its data, which
/// for an entry that spans segments is in a later one. A segment from
/// another copy of the archive, or renamed into the wrong place, fails here,
/// before anything is touched, rather than as a CRC error once the segments
/// before it are freed.
fn check_local_headers(storage: &Storage, index: &SplitIndex) -> Result<()> {
    let mut r = storage.reader(None);
    for (header, range, v) in &index.entries {
        let record = &index.records[range.clone()];
        let name = &record[46..46 + u16_at(record, 28).map_or(0, usize::from)];
        let wrong = || {
            Damaged(anyhow!(
                "'{}' is not where the index of this split ZIP says, or differs from it, so a \
                 part is damaged, in the wrong place or from another copy of the archive. \
                 Nothing was modified",
                String::from_utf8_lossy(name)
            ))
        };
        let local = read_at(&mut r, *header, 30 + name.len()).map_err(|_| wrong())?;
        let flags = u16_at(&local, 6).unwrap_or(0);
        if u32_at(&local, 0) != Some(LOCAL)
            || u16_at(&local, 8) != u16_at(record, 10)
            || flags & 1 != u16_at(record, 8).unwrap_or(0) & 1
            || &local[30..] != name
        {
            return Err(wrong().into());
        }
        let crc = u32_at(record, 16);
        let found = if flags & 0x0008 == 0 {
            u32_at(&local, 14)
        } else {
            let data_end = (header + 30 + name.len() as u64)
                .checked_add(u64::from(u16_at(&local, 28).unwrap_or(0)))
                .and_then(|d| d.checked_add(v.compressed))
                .ok_or_else(wrong)?;
            let d = read_at(&mut r, data_end, 8).map_err(|_| wrong())?;
            if u32_at(&d, 0) == Some(DESCRIPTOR) {
                u32_at(&d, 4)
            } else {
                u32_at(&d, 0)
            }
        };
        if found != crc {
            return Err(wrong().into());
        }
    }
    Ok(())
}

/// Opens a native split ZIP (`game.z01`, ..., `game.zip`). The zip crate
/// refuses a set, or reads its offsets, which count from the start of each
/// segment, as offsets in one file. So HatchZip reads the index itself and
/// gives the crate the same index rewritten for the joined set, as if it
/// were one file; decoding, the CRC checks and streaming stay the crate's
/// and the engine's, exactly as for a ZIP. `saved` is the tail a resumed
/// run saved, the index as stored, which is rewritten the same way.
pub(crate) fn open_split(
    storage: &Arc<Storage>,
    saved: Option<Arc<Tail>>,
    password: Option<&str>,
    names: NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
    mode: Zip64Mode,
) -> Result<Opened> {
    let parts = storage.parts();
    if let Some(p) = parts.iter().find(|p| p.len == 0) {
        return Err(Damaged(anyhow!(
            "{} is empty, so this split ZIP is damaged or incomplete. Nothing was modified",
            p.path.display()
        ))
        .into());
    }
    let index = match &saved {
        Some(t) => parse_split(
            &mut |at: u64, len: usize| from_tail(t, at, len),
            t.start,
            parts,
            mode,
        )?,
        None => {
            check_split_start(storage)?;
            let mut r = storage.reader(None);
            parse_split(
                &mut |at: u64, len: usize| read_at(&mut r, at, len),
                0,
                parts,
                mode,
            )?
        }
    };
    // A set whose index names no entries would be extracted in place by
    // deleting it, and by nothing else: no honest writer splits an empty
    // ZIP, and a forged empty index is exactly how a comment lies. Refused
    // before anything is touched.
    if index.entries.is_empty() {
        return Err(Unsupported(anyhow!(
            "this split ZIP's index names no entries, so extracting it in place would only \
             delete it. Nothing was modified"
        ))
        .into());
    }
    let normalized = normalize(&index)?;
    // On resume, what lies between the last entry's data and the index (a
    // data descriptor) is served from the saved tail too.
    let tail = Arc::new(match &saved {
        Some(t) => {
            let mut bytes = index
                .cd_start
                .checked_sub(t.start)
                .and_then(|n| t.bytes.get(..usize::try_from(n).ok()?))
                .ok_or_else(|| damaged("the saved index starts inside the central directory"))?
                .to_vec();
            bytes.extend(normalized);
            Tail {
                start: t.start,
                bytes,
            }
        }
        None => Tail {
            start: index.cd_start,
            bytes: normalized,
        },
    });
    let mut zip = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        storage.reader(Some(tail.clone())),
    )
    .map_err(|e| damaged(&e.to_string()))?;

    let (tail_start, duplicate) = match &saved {
        Some(t) => (t.start, None),
        None => {
            let (end, refusals) = fresh_checks(&mut zip, storage.reader(Some(tail.clone())))?;
            if end > index.cd_start {
                return Err(damaged("an entry's data runs into the central directory"));
            }
            check_local_headers(storage, &index)?;
            (end, refusals.duplicate)
        }
    };
    // What the crate reads must be the index checked above.
    let meta = zip.metadata();
    let same =
        meta.len() == index.entries.len()
            && zip.central_directory_start() == index.cd_start
            && index.entries.iter().enumerate().all(|(i, (header, _, _))| {
                meta.entry(i).is_ok_and(|e| e.header_start() == *header)
            });
    if !same {
        return Err(damaged("the zip library reads it differently"));
    }
    let refusals = Refusals {
        duplicate,
        fixed_zip64: index.fixed_zip64,
        ..Default::default()
    };
    listing(
        SPLIT,
        storage,
        zip,
        tail_start,
        password,
        refusals,
        names,
        rename_rule,
    )
}

/// [`rebuild_index`] for a native split ZIP. The records of the entries
/// left are copied as stored, since their disk numbers and offsets still
/// point at the same bytes. When the cut falls inside the `.zip`, the new
/// index goes there, after the entries, as for any ZIP. Otherwise the
/// `.zip` is gone and the new index becomes a new `.zip` of its own, the
/// disk after the segment the cut falls in, since every reader opens a set
/// from its `.zip`: an index alone on the last disk is a valid split ZIP.
/// Nothing is renamed, so nothing the journal names changes its meaning.
/// Returns the bytes and whether they are that new segment.
#[cfg(test)]
pub fn rebuild_split_index(parts: &[Part], tail: &Tail, keep: u64) -> Result<(Vec<u8>, bool)> {
    rebuild_split_index_with(parts, tail, keep, Zip64Mode::Compact)
}

pub(crate) fn rebuild_split_index_with(
    parts: &[Part],
    tail: &Tail,
    keep: u64,
    mode: Zip64Mode,
) -> Result<(Vec<u8>, bool)> {
    let index = parse_split(
        &mut |at: u64, len: usize| from_tail(tail, at, len),
        tail.start,
        parts,
        mode,
    )
    .map_err(|e| {
        anyhow!("{e:#}. The saved index is damaged; run extract to complete the extraction")
    })?;
    let mut out = Vec::new();
    let mut count = 0u64;
    for (header, range, _) in &index.entries {
        if *header < keep {
            out.extend_from_slice(&index.records[range.clone()]);
            count += 1;
        }
    }
    let n = parts.len() - 1;
    let k = parts
        .partition_point(|p| p.start < keep)
        .checked_sub(1)
        .ok_or_else(|| anyhow!("nothing is left of this split ZIP to restore"))?;
    let (disk, cd_offset, new_last) = if k == n {
        (n, keep - parts[n].start, false)
    } else {
        (k + 1, 0, true)
    };
    let disk = u32::try_from(disk).map_err(|_| anyhow!("this split ZIP has too many parts"))?;
    let cd_size = out.len() as u64;
    end_records(
        &mut out,
        index.zip64,
        disk,
        count,
        cd_size,
        cd_offset,
        &index.comment,
    );
    Ok((out, new_last))
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ::zip::write::{SimpleFileOptions, ZipWriter};

    use super::{parse_split as parse_split_mode, *};

    fn parse_split(
        read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
        lowest: u64,
        parts: &[Part],
    ) -> Result<SplitIndex> {
        parse_split_mode(read, lowest, parts, Zip64Mode::Probe)
    }

    /// The name zip 9.5 refuses on every system because of its `c:` folder.
    /// Windows can't create that folder, so it stays refused there.
    #[test]
    fn a_drive_like_folder_inside_a_name_is_accepted_where_it_can_be_made() {
        let name = "wine/dosdevices/c:/x.txt";
        let creatable = crate::platform::name_problem("c:").is_none();
        assert_eq!(
            drive_like_inside(name),
            creatable.then(|| ["wine", "dosdevices", "c:", "x.txt"]
                .iter()
                .collect::<PathBuf>())
        );
    }

    #[test]
    fn the_fallback_still_refuses_roots_drives_and_traversal() {
        for name in [
            "",
            "/etc/passwd",
            "/wine/c:/x",
            "\\etc\\passwd",
            "C:/x",
            "C:\\x",
            "c:x/y",
            "c:",
            "\\\\server\\share\\x",
            "//server/share/x",
            "\\\\?\\C:\\x",
            "../x",
            "a/../../x",
            "a/c:/../../x",
            "a/c:/x\0",
        ] {
            assert_eq!(drive_like_inside(name), None, "{name:?}");
        }
    }

    #[test]
    fn trailing_rename_rule_accepts_trailing_spaces_and_dots_and_refuses_traversal() {
        use crate::renames::{RenameRule, Renames};

        let takeout = "Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json";
        let expected: PathBuf = [
            "Takeout",
            "Google Fotos",
            "videos grandes ",
            "C0319.MP4.supplemental-metadata.json",
        ]
        .iter()
        .collect();
        assert_eq!(
            drive_like_inside_with(takeout, RenameRule::Trailing),
            Some(expected.clone())
        );

        let recorded = Renames::recorded(&[(
            PathBuf::from("Takeout/Google Fotos/videos grandes "),
            "videos grandes_".to_string(),
        )])
        .unwrap();
        let recorded_rule = RenameRule::Recorded {
            renames: &recorded,
            trailing: true,
        };
        assert_eq!(
            drive_like_inside_with(takeout, recorded_rule),
            Some(expected.clone())
        );

        // Leading single `/` is accepted consistently with `enclosed_name()`
        // under Trailing and Recorded, while still refused under Default.
        let leading = "/Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json";
        assert_eq!(drive_like_inside(leading), None);
        assert_eq!(
            drive_like_inside_with(leading, RenameRule::Trailing),
            Some(expected.clone())
        );
        assert_eq!(
            drive_like_inside_with(leading, recorded_rule),
            Some(expected)
        );

        // Traversal, UNC prefixes, leading backslashes and drives stay refused
        // even with Trailing and Recorded.
        for bad in [
            "../videos grandes /x.json",
            "Takeout/../videos grandes /x.json",
            "/../videos grandes /x.json",
            "/Takeout/../videos grandes /x.json",
            "/C:/videos grandes /x.json",
            "//server/share/videos grandes /x.json",
            "\\\\server\\share\\videos grandes \\x.json",
            "\\videos grandes \\x.json",
            "C:/videos grandes /x.json",
            "C:\\videos grandes \\x.json",
            "a/b\0 /x.json",
            "/",
        ] {
            assert_eq!(
                drive_like_inside_with(bad, RenameRule::Trailing),
                None,
                "Trailing: {bad:?}"
            );
            assert_eq!(
                drive_like_inside_with(bad, recorded_rule),
                None,
                "Recorded: {bad:?}"
            );
        }

        // Error messages under Windows rules stay UI-neutral (no CLI flag
        // text in core errors), report the actual unfixable component on
        // multi-problem paths, and set `TrailingName` only when Default is
        // active and trailing rename fixes every component.
        let win = crate::platform::windows_name_problem;
        let refusal = |name: &str, rule: RenameRule<'_>| {
            let candidate = zip_safe_path(name, true);
            let err = zip_name_refusal_with(name, candidate.as_deref(), rule, win);
            let refused = crate::archive::NameRefused(err, None);
            let hint = refused.trailing_hint();
            let msg = refused.to_string();
            assert!(!msg.contains("--rename-trailing"), "{msg}");
            (msg, hint)
        };

        let (msg, hint) = refusal(takeout, RenameRule::Default);
        assert!(
            msg.contains("Windows removes a trailing dot or space from names") && hint,
            "{msg} (hint={hint})"
        );

        let (msg, hint) = refusal(leading, RenameRule::Default);
        assert!(
            msg.contains("Windows removes a trailing dot or space from names") && hint,
            "{msg} (hint={hint})"
        );

        // Use `a|b` rather than `a:b`: on Windows `PathBuf::push("a:b")`
        // parses `a:` as a drive prefix, so `safe_path` refuses it as unsafe
        // before `windows_name_problem` runs.
        let multi = "videos grandes /a|b";
        let (msg_default, hint_default) = refusal(multi, RenameRule::Default);
        assert!(
            msg_default.contains("Windows removes a trailing dot or space from names")
                && !hint_default,
            "{msg_default} (hint={hint_default})"
        );
        let (msg_trailing, hint_trailing) = refusal(multi, RenameRule::Trailing);
        assert!(
            msg_trailing.contains("character that Windows does not allow") && !hint_trailing,
            "{msg_trailing} (hint={hint_trailing})"
        );
        let recorded_multi = Renames::recorded(&[(
            PathBuf::from("videos grandes "),
            "videos grandes_".to_string(),
        )])
        .unwrap();
        let (msg_recorded, hint_recorded) = refusal(
            multi,
            RenameRule::Recorded {
                renames: &recorded_multi,
                trailing: true,
            },
        );
        assert!(
            msg_recorded.contains("character that Windows does not allow") && !hint_recorded,
            "{msg_recorded} (hint={hint_recorded})"
        );

        // UNC paths never get a misleading trailing-rename hint.
        let (msg_unc, hint_unc) =
            refusal("//server/share/videos grandes /a.txt", RenameRule::Default);
        assert!(
            msg_unc.contains("outside the destination folder") && !hint_unc,
            "{msg_unc} (hint={hint_unc})"
        );
    }

    struct CountingReader<R> {
        inner: R,
        read: Arc<AtomicUsize>,
        calls: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read.fetch_add(n, Ordering::Relaxed);
            self.calls += 1;
            Ok(n)
        }
    }

    impl<R: Seek> Seek for CountingReader<R> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    fn stored_zip(len: usize) -> Vec<u8> {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        w.start_file(
            "data.bin",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        w.write_all(&vec![0xAB; len]).unwrap();
        w.finish().unwrap().into_inner()
    }

    fn zipcrypto_zip(password: &[u8]) -> Vec<u8> {
        use ::zip::unstable::write::FileOptionsExt;
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .with_deprecated_encryption(password)
            .unwrap();
        w.start_file("secret.txt", opts).unwrap();
        w.write_all(b"secret").unwrap();
        w.finish().unwrap().into_inner()
    }

    /// `café` in code page 1252 and in UTF-8.
    fn both_encodings() -> Vec<Vec<u8>> {
        vec![b"caf\xe9".to_vec(), b"caf\xc3\xa9".to_vec()]
    }

    fn opens(zip: &[u8], password: &[u8]) -> bool {
        ZipArchive::new(Cursor::new(zip))
            .unwrap()
            .by_index_decrypt(0, password)
            .is_ok()
    }

    /// The header of a ZipCrypto entry starts with random bytes, so of
    /// enough archives one passes or fails the header check as wanted.
    fn zipcrypto_zip_where(password: &[u8], wanted: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        (0..100_000)
            .map(|_| zipcrypto_zip(password))
            .find(|zip| wanted(zip))
            .expect("no archive with such a header")
    }

    /// Opens `bytes` as an archive whose password may be any of `candidates`.
    fn locked(bytes: &[u8], candidates: Vec<Vec<u8>>) -> (tempfile::TempDir, Zip, Unit) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("locked.zip");
        std::fs::write(&path, bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let zip = open_archive(|| storage.reader(None)).unwrap();
        let meta = zip.metadata();
        let unit = open(
            &storage,
            None,
            None,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )
        .unwrap()
        .units
        .remove(0);
        let format = Zip {
            storage,
            meta,
            passwords: Some(candidates),
            known: OnceLock::new(),
            refusal: None,
            duplicate: None,
            names: None,
            names_explicit: false,
            names_auto: false,
            fixed_zip64: false,
        };
        (tmp, format, unit)
    }

    struct ReadAll(Vec<u8>);

    impl Sink for ReadAll {
        fn item(&mut self, _item: &Item, data: &mut dyn Read) -> Result<()> {
            data.read_to_end(&mut self.0)?;
            Ok(())
        }
    }

    fn contents(format: &Zip, unit: &Unit) -> Result<Vec<u8>> {
        let mut sink = ReadAll(Vec::new());
        format.worker(1)?.extract(unit, &mut sink)?;
        Ok(sink.0)
    }

    fn ambiguous_zip(password: &[u8]) -> Vec<u8> {
        zipcrypto_zip_where(password, |z| both_encodings().iter().all(|c| opens(z, c)))
    }

    #[test]
    fn a_password_in_either_encoding_opens_the_entry() {
        for bytes in both_encodings() {
            // Only the right encoding passes the header check.
            let zip = zipcrypto_zip_where(&bytes, |z| {
                both_encodings()
                    .iter()
                    .all(|c| opens(z, c) == (*c == bytes))
            });
            let (_tmp, format, unit) = locked(&zip, both_encodings());
            assert_eq!(contents(&format, &unit).unwrap(), b"secret");
            // Whatever was settled before, as in an archive that mixes them.
            for known in 0..2 {
                let (_tmp, format, unit) = locked(&zip, both_encodings());
                format.known.set(known).unwrap();
                assert_eq!(contents(&format, &unit).unwrap(), b"secret");
            }
        }
    }

    /// The check in a ZipCrypto header is one byte, so the wrong encoding
    /// can pass it. The checksum of the data decides then, whichever
    /// encoding comes first, and every worker made afterwards starts with it.
    #[test]
    fn the_checksum_settles_which_encoding_is_right_when_both_pass_the_header() {
        for bytes in both_encodings() {
            let zip = ambiguous_zip(&bytes);
            let mut candidates = both_encodings();
            for _ in 0..2 {
                candidates.reverse();
                let (_tmp, format, unit) = locked(&zip, candidates.clone());
                assert_eq!(contents(&format, &unit).is_ok(), candidates[0] == bytes);
                format.settle_password(&unit, unit.size());
                assert_eq!(candidates[*format.known.get().unwrap()], bytes);
                assert_eq!(contents(&format, &unit).unwrap(), b"secret");
            }
        }
    }

    #[test]
    fn an_entry_over_the_limit_is_not_decoded_to_settle_the_encoding() {
        let [_, utf8] = &both_encodings()[..] else {
            unreachable!()
        };
        let zip = ambiguous_zip(utf8);
        let (_tmp, format, unit) = locked(&zip, vec![utf8.clone(), both_encodings().remove(0)]);
        format.settle_password(&unit, unit.size() - 1);
        assert_eq!(format.known.get(), None);
        assert_eq!(contents(&format, &unit).unwrap(), b"secret");
    }

    /// Through the engine's own password check, with the real code page.
    #[test]
    fn checking_the_password_settles_the_encoding() {
        let password = &run_time("caf\u{e9}");
        // UTF-8 and the Western European form, each a password some tool
        // encrypts with; the list has the other code pages after them.
        let candidates = zip_password_bytes(password);
        let ansi: Vec<u8> = password.chars().map(|c| c as u8).collect();
        assert!(candidates.contains(&ansi), "no Western European form");
        let pair = [candidates[0].clone(), ansi.clone()];
        let zip = zipcrypto_zip_where(&ansi, |z| pair.iter().all(|c| opens(z, c)));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("locked.zip");
        std::fs::write(&path, zip).unwrap();
        let open = || crate::engine::Job::open(&path, false, Some(password), Arc::default());
        assert!(open().unwrap().verify(&|_| {}).is_err());
        let job = open().unwrap();
        job.check_password().unwrap();
        job.verify(&|_| {}).unwrap();
    }

    /// UTF-8 first, then this system's ANSI code page, then every other
    /// Windows one that can write the password, each form once; a password
    /// in ASCII has one form.
    #[test]
    fn a_password_has_a_form_for_each_windows_code_page_that_writes_it() {
        // Made when the test runs, so no password is written in the source;
        // the random part is ASCII, which every code page writes as is.
        let tail = {
            use std::hash::{BuildHasher, Hasher};
            let n = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            format!("{n:016x}")
        };
        let with = |text: &str| format!("{text}{tail}");
        // The text as one byte a character, each below 256.
        let single = |text: &str| -> Vec<u8> {
            with(text)
                .chars()
                .map(|c| u8::try_from(u32::from(c)).unwrap())
                .collect()
        };

        let plain = with("plain");
        assert_eq!(zip_password_bytes(&plain), vec![plain.into_bytes()]);
        let western = with("caf\u{e9}");
        let forms = zip_password_bytes(&western);
        assert_eq!(forms[0], western.as_bytes(), "UTF-8 is not first");
        // Western European, which most code pages write the same.
        assert!(
            forms.contains(&single("caf\u{e9}")),
            "no Western European form"
        );
        // Central European writes \u{151}, at 0xf5, where Western European
        // has no form of it.
        let central = with("k\u{151}");
        let mut in_1250 = with("k").into_bytes();
        in_1250.insert(1, 0xf5);
        let forms = zip_password_bytes(&central);
        assert!(forms.contains(&in_1250), "no Central European form");
        for (i, f) in forms.iter().enumerate() {
            assert!(!forms[..i].contains(f), "form {i} is listed twice");
        }
    }

    /// A wrong password whose form in some code page passes ZipCrypto's
    /// one-byte check, as one in 256 does, decrypts to noise that fails its
    /// checksum. The password check says "wrong password" for that, not
    /// damage.
    #[test]
    fn a_wrong_password_that_passes_the_check_byte_is_still_wrong() {
        let wrong = &run_time("k\u{151}d");
        let right = run_time("right");
        let forms = zip_password_bytes(wrong);
        // UTF-8, then a code page form: Central European at least.
        assert!(forms.len() >= 2, "only {} forms", forms.len());
        let extra = forms[forms.len() - 1].clone();
        let zip = zipcrypto_zip_where(right.as_bytes(), |z| opens(z, &extra));
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("locked.zip");
        std::fs::write(&path, zip).unwrap();
        let job = crate::engine::Job::open(&path, false, Some(wrong), Arc::default()).unwrap();
        let err = job.check_password().unwrap_err();
        assert!(err.is::<WrongPassword>(), "{err:#}");
    }

    /// `text` with a random ASCII tail added when the test runs, so the
    /// passwords the tests use are not written in the source.
    fn run_time(text: &str) -> String {
        use std::hash::{BuildHasher, Hasher};
        let n = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        format!("{text}{n:016x}")
    }

    #[test]
    fn a_wrong_password_is_refused_in_every_encoding() {
        let candidates = both_encodings();
        let zip = zipcrypto_zip_where(b"right", |z| !candidates.iter().any(|c| opens(z, c)));
        let (_tmp, format, unit) = locked(&zip, candidates);
        format.settle_password(&unit, unit.size());
        assert_eq!(format.known.get(), None);
        let err = contents(&format, &unit).unwrap_err();
        assert!(err.is::<WrongPassword>(), "{err:#}");
    }

    #[test]
    fn buffered_fills_stop_before_the_next_entry() {
        let mut r = BufReader::with_capacity(
            256 * 1024,
            EntryReader {
                inner: Cursor::new(b"headerpayloadnext"),
                end: 13,
            },
        );
        r.seek(SeekFrom::Start(6)).unwrap();
        let mut byte = [0];
        r.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'p']);
        assert_eq!(r.get_ref().inner.position(), 13);
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"ayload");
        assert_eq!(r.get_ref().inner.position(), 13);
    }

    #[test]
    fn opening_the_index_batches_reads_across_entries() {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..1024 {
            w.start_file(format!("file-{i}"), SimpleFileOptions::default())
                .unwrap();
        }
        let bytes = w.finish().unwrap().into_inner();
        let zip = open_index(|| CountingReader {
            inner: Cursor::new(&bytes),
            read: Arc::default(),
            calls: 0,
        })
        .unwrap();
        let entries = zip.len();
        let calls = zip.into_inner().calls;
        assert!(calls < entries, "{calls} reads for {entries} entries");
    }

    #[test]
    fn opening_a_zip_does_not_read_the_entry_data() {
        const LEN: usize = 1 << 20;
        let bytes = stored_zip(LEN);
        let read = Arc::new(AtomicUsize::new(0));
        let mut zip = open_index(|| CountingReader {
            inner: Cursor::new(bytes.clone()),
            read: read.clone(),
            calls: 0,
        })
        .unwrap();

        let at_open = read.load(Ordering::Relaxed);
        assert!(
            at_open < LEN / 2,
            "opening read {at_open} bytes for a {LEN} byte entry"
        );
        assert!(!zip.has_overlapping_entries().unwrap());
        let local = read.load(Ordering::Relaxed) - at_open;
        assert!(local < 512, "checking a local header read {local} bytes");

        let mut out = Vec::new();
        zip.by_index(0).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), LEN);
    }

    #[test]
    fn opening_a_zip_with_a_prefix_still_finds_the_archive() {
        let mut bytes = vec![0x90; 8192];
        bytes.extend(stored_zip(4096));
        let read = Arc::new(AtomicUsize::new(0));
        let mut zip = open_index(|| CountingReader {
            inner: Cursor::new(bytes.clone()),
            read: read.clone(),
            calls: 0,
        })
        .unwrap();

        let mut out = Vec::new();
        zip.by_index(0).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out, vec![0xAB; 4096]);
    }

    /// Too many entries for the 16-bit counts, which the end-to-end tests
    /// can't afford to extract one by one.
    #[test]
    fn rebuilds_an_index_with_more_than_65535_entries() {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        for i in 0..70_000 {
            w.start_file(format!("f{i}"), opts).unwrap();
            w.write_all(i.to_string().as_bytes()).unwrap();
        }
        let bytes = w.finish().unwrap().into_inner();
        let keep = {
            let mut z = ZipArchive::new(Cursor::new(bytes.clone())).unwrap();
            z.by_index_raw(68_000).unwrap().header_start()
        };

        let tail = Tail {
            start: 0,
            bytes: bytes.clone(),
        };
        let mut restored = bytes[..keep as usize].to_vec();
        restored.extend(rebuild_index(&tail, keep).unwrap());

        let mut z = ZipArchive::new(Cursor::new(restored)).unwrap();
        assert_eq!(z.len(), 68_000);
        let mut last = String::new();
        z.by_name("f67999")
            .unwrap()
            .read_to_string(&mut last)
            .unwrap();
        assert_eq!(last, "67999");
        assert!(z.by_name("f68000").is_err());
    }

    /// `zip` as a native split ZIP behind the split marker, in segments of
    /// `size` bytes, with every record's offset and disk only in a ZIP64
    /// extra field when `zip64`: the joined bytes and the part layout.
    fn split_set(zip: &[u8], size: usize, zip64: bool) -> (Vec<u8>, Vec<Part>) {
        let eocd = zip.len() - 22;
        let (count, cd_len, cd_at) = (
            u16_at(zip, eocd + 10).unwrap() as usize,
            u32_at(zip, eocd + 12).unwrap() as usize,
            u32_at(zip, eocd + 16).unwrap() as usize,
        );
        let mut joined = b"PK\x07\x08".to_vec();
        joined.extend_from_slice(&zip[..cd_at]);
        let mut records = Vec::new();
        let mut at = cd_at;
        for _ in 0..count {
            let field = |i| u16_at(zip, at + i).unwrap() as usize;
            let len = 46 + field(28) + field(30) + field(32);
            records.push((
                zip[at..at + len].to_vec(),
                u32_at(zip, at + 42).unwrap() as usize + 4,
            ));
            at += len;
        }
        assert_eq!(at, cd_at + cd_len);
        let cd_size: usize = records
            .iter()
            .map(|(r, _)| r.len() + if zip64 { 16 } else { 0 })
            .sum();
        let cd_start = joined.len();
        let total = cd_start + cd_size + 22;
        let starts: Vec<usize> = (0..)
            .map(|i| i * size)
            .take_while(|&p| p + 22 <= total)
            .collect();
        let place = |p: usize| {
            let d = starts.partition_point(|&x| x <= p) - 1;
            (d, p - starts[d])
        };
        for (record, header) in &records {
            let (disk, off) = place(*header);
            let mut r = record.clone();
            if zip64 {
                r[34..36].copy_from_slice(&0xFFFFu16.to_le_bytes());
                r[42..46].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
                let name_end = 46 + u16_at(&r, 28).unwrap() as usize;
                let extra = u16_at(&r, 30).unwrap() + 16;
                r[30..32].copy_from_slice(&extra.to_le_bytes());
                let mut field = vec![1, 0, 12, 0];
                field.extend((off as u64).to_le_bytes());
                field.extend((disk as u32).to_le_bytes());
                r.splice(name_end..name_end, field);
            } else {
                r[34..36].copy_from_slice(&(disk as u16).to_le_bytes());
                r[42..46].copy_from_slice(&(off as u32).to_le_bytes());
            }
            joined.extend(r);
        }
        let (cd_disk, cd_off) = place(cd_start);
        joined.extend(EOCD.to_le_bytes());
        joined.extend(((starts.len() - 1) as u16).to_le_bytes());
        joined.extend((cd_disk as u16).to_le_bytes());
        joined.extend((count as u16).to_le_bytes());
        joined.extend((count as u16).to_le_bytes());
        joined.extend((cd_size as u32).to_le_bytes());
        joined.extend((cd_off as u32).to_le_bytes());
        joined.extend(0u16.to_le_bytes());
        assert_eq!(joined.len(), total);
        let parts = starts
            .iter()
            .enumerate()
            .map(|(i, &a)| Part {
                path: PathBuf::from(format!("game.z{:02}", i + 1)),
                start: a as u64,
                len: (starts.get(i + 1).copied().unwrap_or(total) - a) as u64,
            })
            .collect();
        (joined, parts)
    }

    fn many_files() -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        let mut files = Vec::new();
        for i in 0..30u32 {
            let data: Vec<u8> = (0..(i * 997) as usize)
                .map(|j| (j as u32 * 31 + i) as u8)
                .collect();
            let method = if i % 2 == 0 {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            };
            let name = format!("dir/file{i:02}.bin");
            w.start_file(
                &name,
                SimpleFileOptions::default().compression_method(method),
            )
            .unwrap();
            w.write_all(&data).unwrap();
            files.push((name, data));
        }
        (w.finish().unwrap().into_inner(), files)
    }

    fn read_joined(joined: &[u8]) -> impl FnMut(u64, usize) -> Result<Vec<u8>> + '_ {
        move |at, len| {
            let at = at as usize;
            joined
                .get(at..at + len)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| anyhow!("read past the end"))
        }
    }

    /// The zip crate reads a split set's entries through the rewritten
    /// index as if the set were one file, ZIP64 disk fields included, where
    /// the rewritten index is shorter than the stored one.
    #[test]
    fn a_split_index_reads_through_the_zip_crate_as_one_file() {
        let (zip, files) = many_files();
        for zip64 in [false, true] {
            let (joined, parts) = split_set(&zip, 7_000, zip64);
            assert!(parts.len() > 10);
            let index = parse_split(&mut read_joined(&joined), 0, &parts).unwrap();
            assert_eq!(index.entries.len(), files.len());
            let normalized = normalize(&index).unwrap();
            if zip64 {
                assert!(normalized.len() < joined.len() - index.cd_start as usize);
            }
            let mut bytes = joined[..index.cd_start as usize].to_vec();
            bytes.extend(&normalized);
            let mut z = ZipArchive::with_config(
                Config {
                    archive_offset: ArchiveOffset::Known(0),
                },
                Cursor::new(bytes),
            )
            .unwrap();
            assert_eq!(z.central_directory_start(), index.cd_start);
            for (i, (name, data)) in files.iter().enumerate() {
                let mut f = z.by_name(name).unwrap();
                assert_eq!(f.header_start(), index.entries[i].0, "{name}");
                let mut out = Vec::new();
                f.read_to_end(&mut out).unwrap();
                assert_eq!(&out, data, "{name}");
            }
        }
    }

    /// A resume rewrites the index from the saved tail alone, byte for byte
    /// as the fresh open did from the whole set.
    #[test]
    fn a_split_index_rewrites_the_same_from_the_saved_tail() {
        let (zip, _) = many_files();
        let (joined, parts) = split_set(&zip, 5_000, true);
        let fresh = parse_split(&mut read_joined(&joined), 0, &parts).unwrap();
        let lowest = fresh.cd_start - 7;
        let tail = Tail {
            start: lowest,
            bytes: joined[lowest as usize..].to_vec(),
        };
        let resumed = parse_split(
            &mut |at: u64, len: usize| from_tail(&tail, at, len),
            lowest,
            &parts,
        )
        .unwrap();
        assert_eq!(normalize(&fresh).unwrap(), normalize(&resumed).unwrap());
    }

    /// A restore's index names the disk the cut falls in, or the next one
    /// when it is a new `.zip` of its own, and reads back with the same
    /// parser as the set it came from.
    #[test]
    fn a_restored_split_index_reads_back() {
        let (zip, _) = many_files();
        let (joined, parts) = split_set(&zip, 7_000, false);
        let index = parse_split(&mut read_joined(&joined), 0, &parts).unwrap();
        let tail = Tail {
            start: index.cd_start,
            bytes: joined[index.cd_start as usize..].to_vec(),
        };
        let n = parts.len() - 1;
        let in_last = index
            .entries
            .iter()
            .map(|(h, _, _)| *h)
            .filter(|&h| h > parts[n].start)
            .min();
        let early = index.entries[12].0;
        for keep in [early].into_iter().chain(in_last) {
            let (bytes, new_last) = rebuild_split_index(&parts, &tail, keep).unwrap();
            let k = parts.partition_point(|p| p.start < keep) - 1;
            assert_eq!(new_last, k < n, "{keep}");
            let mut left: Vec<Part> = parts[..=k].to_vec();
            left[k].len = keep - left[k].start;
            let mut restored = joined[..keep as usize].to_vec();
            if new_last {
                left.push(Part {
                    path: PathBuf::from("game.zip"),
                    start: keep,
                    len: bytes.len() as u64,
                });
            } else {
                left[k].len += bytes.len() as u64;
            }
            restored.extend(&bytes);
            let back = parse_split(&mut read_joined(&restored), 0, &left).unwrap();
            let want = index.entries.iter().filter(|(h, _, _)| *h < keep).count();
            assert_eq!(back.entries.len(), want, "{keep}");
        }
    }

    /// A normal ZIP can hold a native split set as entries, as
    /// `zip outer.zip game.z01 game.z02 game.zip` does, which puts the last
    /// segment's end record near the outer one. Only the record nearest the
    /// end of the file says what the file is, so the set inside must not be
    /// refused as a lone segment.
    #[test]
    fn a_zip_that_stores_a_split_set_is_not_a_lone_segment() {
        let (zip, _) = many_files();
        let (joined, parts) = split_set(&zip, 7_000, false);
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (i, part) in parts.iter().enumerate() {
            let name = if i + 1 == parts.len() {
                "game.zip".to_string()
            } else {
                format!("game.z{:02}", i + 1)
            };
            w.start_file(&name, opts).unwrap();
            let from = part.start as usize;
            let to = from + part.len as usize;
            w.write_all(&joined[from..to]).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outer.zip");
        std::fs::write(&path, w.finish().unwrap().into_inner()).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let opened = open(
            &storage,
            None,
            None,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )
        .unwrap();
        assert_eq!(opened.units.len(), parts.len());
    }

    /// A forged end record planted as the real one's comment must not pass
    /// for the index. It names an empty archive and points its empty
    /// central directory at itself, so on its own it holds together; taking
    /// it at face value would delete every part with nothing extracted.
    #[test]
    fn a_forged_end_record_in_the_comment_is_refused() {
        let (zip, _) = many_files();
        let (mut joined, parts) = split_set(&zip, 7_000, false);
        let last = parts.len() - 1;
        let real = joined.len() - 22;
        assert_eq!(u32_at(&joined, real).unwrap(), EOCD);
        let mut fake = EOCD.to_le_bytes().to_vec();
        fake.extend_from_slice(&(last as u16).to_le_bytes());
        fake.extend_from_slice(&(last as u16).to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u32.to_le_bytes());
        let off = joined.len() - parts[last].start as usize;
        fake.extend_from_slice(&(off as u32).to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        // The real record's comment becomes the forged one, so both end
        // exactly at the end of the set, and the set grows by it.
        joined[real + 20..real + 22].copy_from_slice(&(fake.len() as u16).to_le_bytes());
        joined.extend_from_slice(&fake);
        let mut parts = parts;
        parts[last].len += fake.len() as u64;

        let err = match parse_split(&mut read_joined(&joined), 0, &parts) {
            Ok(_) => panic!("the forged end record passed for the index"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("more than one readable index"),
            "{err:#}"
        );
    }

    /// A comment can nest thousands of records, each claiming a central
    /// directory up to itself. Past a handful the tail is refused before
    /// any directory is read, in the split parser and in the rebuild.
    #[test]
    fn more_end_records_than_the_limit_are_refused() {
        let (zip, _) = many_files();
        let mut fake = EOCD.to_le_bytes().to_vec();
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u32.to_le_bytes());
        fake.extend_from_slice(&0u32.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(fake.len(), 22);
        let fakes: Vec<u8> = std::iter::repeat_n(fake, MAX_END_RECORDS)
            .flatten()
            .collect();

        // A split set whose last part ends with the real record and these
        // eight in its comment.
        let (mut joined, mut parts) = split_set(&zip, 7_000, false);
        let real = joined.len() - 22;
        joined[real + 20..real + 22].copy_from_slice(&(fakes.len() as u16).to_le_bytes());
        joined.extend_from_slice(&fakes);
        let last = parts.len() - 1;
        parts[last].len += fakes.len() as u64;
        let err = match parse_split(&mut read_joined(&joined), 0, &parts) {
            Ok(_) => panic!("a tail with more end records than the limit was read"),
            Err(e) => e,
        };
        assert!(
            err.to_string()
                .contains(&format!("more than {MAX_END_RECORDS} end records")),
            "{err:#}"
        );

        // And the saved tail a restore rebuilds, with the same comment.
        let eocd = zip.len() - 22;
        let cd_size = u32_at(&zip, eocd + 12).unwrap() as usize;
        let cd_start = eocd - cd_size;
        let mut forged = zip.clone();
        forged[eocd + 20..eocd + 22].copy_from_slice(&(fakes.len() as u16).to_le_bytes());
        forged.extend_from_slice(&fakes);
        let tail = Tail {
            start: cd_start as u64,
            bytes: forged[cd_start..].to_vec(),
        };
        assert!(rebuild_index(&tail, tail.start).is_err());
    }

    /// A signature in the comment that does not hold together is just
    /// bytes: the real record still names every entry.
    #[test]
    fn a_broken_signature_in_the_comment_is_ignored() {
        let (zip, files) = many_files();
        let (mut joined, parts) = split_set(&zip, 7_000, false);
        let real = joined.len() - 22;
        let mut fake = EOCD.to_le_bytes().to_vec();
        fake.extend_from_slice(&((parts.len() - 1) as u16).to_le_bytes());
        fake.extend_from_slice(&((parts.len() - 1) as u16).to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        // Two entries its empty central directory does not hold.
        fake.extend_from_slice(&2u16.to_le_bytes());
        fake.extend_from_slice(&0u32.to_le_bytes());
        let off = joined.len() - parts[parts.len() - 1].start as usize;
        fake.extend_from_slice(&(off as u32).to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        joined[real + 20..real + 22].copy_from_slice(&(fake.len() as u16).to_le_bytes());
        joined.extend_from_slice(&fake);
        let mut parts = parts;
        let last = parts.len() - 1;
        parts[last].len += fake.len() as u64;

        let index = parse_split(&mut read_joined(&joined), 0, &parts).unwrap();
        assert_eq!(index.entries.len(), files.len());
    }

    /// A saved tail whose end holds two readable records is refused: which
    /// is the real one cannot be told, and a forged one must not become
    /// the index of the archive a restore writes back.
    #[test]
    fn a_tail_with_two_readable_end_records_is_refused() {
        let (zip, _) = many_files();
        let eocd = zip.len() - 22;
        let cd_size = u32_at(&zip, eocd + 12).unwrap() as usize;
        let cd_start = eocd - cd_size;
        let mut forged = zip.clone();
        let fake_at = forged.len();
        let mut fake = EOCD.to_le_bytes().to_vec();
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u32.to_le_bytes());
        // Its empty central directory starts at itself, so it holds
        // together as a whole empty archive.
        fake.extend_from_slice(&(fake_at as u32).to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        forged[eocd + 20..eocd + 22].copy_from_slice(&(fake.len() as u16).to_le_bytes());
        forged.extend_from_slice(&fake);
        let tail = Tail {
            start: cd_start as u64,
            bytes: forged[cd_start..].to_vec(),
        };

        let err = match rebuild_index(&tail, cd_start as u64) {
            Ok(_) => panic!("a tail with two readable end records was trusted"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("the saved ZIP index is damaged"),
            "{err:#}"
        );
    }

    /// Bytes after the end record are not part of the archive, and a
    /// download tool can append them. Both readers still take the record
    /// the archive wrote: the split parser, and the rebuild a restore does.
    #[test]
    fn bytes_after_the_end_record_do_not_hide_the_index() {
        use std::io::Cursor;
        let (zip, files) = many_files();
        let appended = b"bytes a download tool appended";

        // A split set with the bytes after its last segment.
        let (mut joined, mut parts) = split_set(&zip, 7_000, false);
        let last = parts.len() - 1;
        joined.extend_from_slice(appended);
        parts[last].len += appended.len() as u64;
        let index = parse_split(&mut read_joined(&joined), 0, &parts).unwrap();
        assert_eq!(index.entries.len(), files.len());

        // And the saved tail of a plain ZIP, which a restore rebuilds.
        let eocd = zip.len() - 22;
        let cd_size = u32_at(&zip, eocd + 12).unwrap() as usize;
        let cd_start = eocd - cd_size;
        let mut tail = Tail {
            start: cd_start as u64,
            bytes: zip[cd_start..].to_vec(),
        };
        tail.bytes.extend_from_slice(appended);
        let rebuilt = rebuild_index(&tail, tail.start).unwrap();
        let mut archive = zip[..cd_start].to_vec();
        archive.extend(rebuilt);
        let z = ZipArchive::new(Cursor::new(archive)).unwrap();
        assert_eq!(z.len(), files.len());
    }

    /// A record in the comment that does not hold together is ignored by
    /// the rebuild, as the split parser ignores it: the real record still
    /// names every entry.
    #[test]
    fn a_broken_record_in_the_comment_does_not_stop_the_rebuild() {
        use std::io::Cursor;
        let (zip, files) = many_files();
        let eocd = zip.len() - 22;
        let cd_size = u32_at(&zip, eocd + 12).unwrap() as usize;
        let cd_start = eocd - cd_size;
        let mut forged = zip.clone();
        let mut fake = EOCD.to_le_bytes().to_vec();
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        // Two entries its empty central directory does not hold.
        fake.extend_from_slice(&2u16.to_le_bytes());
        fake.extend_from_slice(&0u32.to_le_bytes());
        fake.extend_from_slice(&(forged.len() as u32).to_le_bytes());
        fake.extend_from_slice(&0u16.to_le_bytes());
        forged[eocd + 20..eocd + 22].copy_from_slice(&(fake.len() as u16).to_le_bytes());
        forged.extend_from_slice(&fake);
        let tail = Tail {
            start: cd_start as u64,
            bytes: forged[cd_start..].to_vec(),
        };
        let rebuilt = rebuild_index(&tail, tail.start).unwrap();
        let mut archive = zip[..cd_start].to_vec();
        archive.extend(rebuilt);
        let z = ZipArchive::new(Cursor::new(archive)).unwrap();
        assert_eq!(z.len(), files.len());
    }

    /// Why a ZIP of `bytes` would be refused in place, opened fresh.
    fn in_place_refusal(bytes: &[u8]) -> Option<String> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.zip");
        std::fs::write(&path, bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        open(
            &storage,
            None,
            None,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )
        .unwrap()
        .format
        .refuses_in_place()
    }

    /// An end record naming no entries whose empty central directory sits
    /// at `at`, as a comment can hold one.
    fn empty_end_record(at: usize) -> Vec<u8> {
        let mut r = EOCD.to_le_bytes().to_vec();
        r.extend_from_slice(&[0; 12]);
        r.extend_from_slice(&(at as u32).to_le_bytes());
        r.extend_from_slice(&0u16.to_le_bytes());
        r
    }

    fn with_comment(mut zip: Vec<u8>, comment: &[u8]) -> Vec<u8> {
        let real = zip.len() - 22;
        assert_eq!(u32_at(&zip, real), Some(EOCD));
        zip[real + 20..real + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        zip.extend_from_slice(comment);
        zip
    }

    /// The zip crate takes the record in the comment and reads an empty
    /// archive. That stays readable, but cutting the file by it would
    /// remove every entry with nothing extracted.
    #[test]
    fn an_empty_end_record_in_the_comment_refuses_in_place() {
        let zip = stored_zip(4096);
        let len = zip.len();
        let bytes = with_comment(zip, &empty_end_record(len));
        let why = in_place_refusal(&bytes).expect("in place should be refused");
        assert!(why.contains("Nothing was modified"), "{why}");
    }

    /// A whole ZIP in the comment holds together where it lies too, and its
    /// entries are not the archive's.
    #[test]
    fn a_whole_zip_in_the_comment_refuses_in_place() {
        let decoy = stored_zip(100);
        let bytes = with_comment(stored_zip(4096), &decoy);
        let why = in_place_refusal(&bytes).expect("in place should be refused");
        assert!(why.contains("more than one readable index"), "{why}");

        // ZIP64 archive whose ~65 KiB comment puts the real ZIP64 EOCD past END_SEARCH.
        let mut zip64 = stored_zip(4096);
        let eocd = zip64.len() - 22;
        let cd_size = u64::from(u32_at(&zip64, eocd + 12).unwrap());
        let cd_offset = u64::from(u32_at(&zip64, eocd + 16).unwrap());
        zip64.truncate(eocd);
        let mut comment = vec![b'x'; 65_500 - decoy.len()];
        comment.extend_from_slice(&decoy);
        end_records(&mut zip64, true, 0, 1, cd_size, cd_offset, &comment);
        let why = in_place_refusal(&zip64).expect("ZIP64 with decoy should be refused");
        assert!(why.contains("more than one readable index"), "{why}");
    }

    /// A ZIP of stored entries named and filled as given, in that order.
    fn stored_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            w.start_file(
                *name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    /// A stored ZIP as the last entry puts its end record near the
    /// archive's own, where it holds together too. It is the entry's
    /// data, so the archive still extracts in place, with or without a
    /// comment of its own or of the archive.
    #[test]
    fn a_stored_zip_as_the_last_entry_extracts_in_place() {
        let big = vec![0x5A; 200_000];
        let inner = stored_zip(100);
        let inner_commented = with_comment(stored_zip(100), b"inner comment");
        let nested = stored_entries(&[("a.zip", &with_comment(stored_zip(50), b"x"))]);
        for (name, data) in [
            ("inner.zip", &inner),
            ("lib.jar", &inner_commented),
            ("nested.zip", &nested),
        ] {
            let bytes = stored_entries(&[("big.bin", &big), (name, data)]);
            assert_eq!(in_place_refusal(&bytes), None, "{name}");
            let bytes = with_comment(bytes, b"outer comment");
            assert_eq!(in_place_refusal(&bytes), None, "{name} with a comment");
        }
        // The same with only the inner ZIP stored, so the archive's own
        // records are the only bytes after it.
        let bytes = stored_entries(&[("lib.jar", &inner)]);
        assert_eq!(in_place_refusal(&bytes), None);
    }

    /// An entry's data does not excuse a whole ZIP in the comment: it lies
    /// past the archive's central directory, so it is still counted.
    #[test]
    fn a_zip_in_the_comment_refuses_with_a_stored_zip_entry_too() {
        let bytes = stored_entries(&[("big.bin", &[0x5A; 4096]), ("lib.jar", &stored_zip(100))]);
        let bytes = with_comment(bytes, &stored_zip(100));
        let why = in_place_refusal(&bytes).expect("in place should be refused");
        assert!(why.contains("more than one readable index"), "{why}");
    }

    /// A second index in the comment whose one stored entry spans the real
    /// central directory and end record, CRC included, is the record the
    /// crate reads. The real index lies inside that entry's data, yet it is
    /// still counted, so the archive is refused in place.
    #[test]
    fn an_index_in_the_comment_whose_entry_covers_the_real_one_refuses() {
        let mut bytes = stored_entries(&[("big.bin", &[0x5A; 4096])]);
        let real = bytes.len() - 22;
        let cd_at = u32_at(&bytes, real + 16).unwrap() as usize;
        let local = 30 + 7 + u16_at(&bytes, 28).unwrap() as usize;
        let mut record = bytes[cd_at..real].to_vec();
        assert_eq!(u32_at(&record, 0), Some(CDFH));
        let second_cd = bytes.len();
        let comment_len = record.len() + 22;
        bytes[real + 20..real + 22].copy_from_slice(&(comment_len as u16).to_le_bytes());
        let size = (second_cd - local) as u32;
        let crc = crc32fast::hash(&bytes[local..second_cd]);
        record[16..20].copy_from_slice(&crc.to_le_bytes());
        record[20..24].copy_from_slice(&size.to_le_bytes());
        record[24..28].copy_from_slice(&size.to_le_bytes());
        let mut end = EOCD.to_le_bytes().to_vec();
        end.extend_from_slice(&[0; 4]);
        end.extend_from_slice(&1u16.to_le_bytes());
        end.extend_from_slice(&1u16.to_le_bytes());
        end.extend_from_slice(&(record.len() as u32).to_le_bytes());
        end.extend_from_slice(&(second_cd as u32).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&record);
        bytes.extend_from_slice(&end);

        let mut z = ZipArchive::new(Cursor::new(bytes.clone())).unwrap();
        assert_eq!(z.central_directory_start(), second_cd as u64);
        let mut read = Vec::new();
        z.by_index(0).unwrap().read_to_end(&mut read).unwrap();
        assert_eq!(read, bytes[local..second_cd]);

        let why = in_place_refusal(&bytes).expect("in place should be refused");
        assert!(why.contains("more than one readable index"), "{why}");
    }

    /// The inner ZIP's record names one part, so a split set whose last
    /// entry is a stored ZIP reads through its own record alone.
    #[test]
    fn a_split_set_with_a_stored_zip_as_the_last_entry_parses() {
        let zip = stored_entries(&[("big.bin", &[0x5A; 20_000]), ("lib.jar", &stored_zip(100))]);
        let (joined, parts) = split_set(&zip, 7_000, false);
        assert!(parts.len() > 2);
        let index = parse_split(&mut read_joined(&joined), 0, &parts).unwrap();
        assert_eq!(index.entries.len(), 2);
    }

    /// With no second record to contradict it, an empty index still
    /// accounts for none of the bytes before it.
    #[test]
    fn an_empty_index_after_data_refuses_in_place() {
        let empty64 = |prefix: &[u8]| {
            let mut b = prefix.to_vec();
            end_records(&mut b, true, 0, 0, 0, prefix.len() as u64, &[]);
            let rec = prefix.len();
            b[rec + 48..rec + 56].copy_from_slice(&0u64.to_le_bytes());
            let eocd = b.len() - 22;
            b[eocd + 8..eocd + 12].copy_from_slice(&[0xFF; 4]);
            b[eocd + 12..eocd + 20].copy_from_slice(&[0xFF; 8]);
            b
        };
        assert_eq!(in_place_refusal(&empty64(&[])), None);

        let mut bytes = stored_zip(4096);
        let cut = bytes.len() - 22;
        bytes.truncate(cut);
        let with = |end: &[u8]| {
            let mut b = bytes.clone();
            b.extend_from_slice(end);
            b
        };
        let mut broken = empty_end_record(0);
        broken[12..16].copy_from_slice(&64u32.to_le_bytes());
        for bad in [
            with(&empty_end_record(cut)),
            with(&empty_end_record(0)),
            with_comment(stored_zip(4096), &broken),
            empty64(&bytes),
        ] {
            let why = in_place_refusal(&bad).expect("in place should be refused");
            assert!(why.contains("names no entries"), "{why}");
        }
    }

    /// An empty ZIP, bare or with a comment, and a ZIP whose comment holds
    /// a signature that does not hold together, extract in place as before.
    #[test]
    fn empty_zips_and_stray_signatures_extract_in_place() {
        let mut commented = empty_end_record(0);
        commented[20..22].copy_from_slice(&5u16.to_le_bytes());
        commented.extend_from_slice(b"hello");
        assert_eq!(in_place_refusal(&empty_end_record(0)), None);
        assert_eq!(in_place_refusal(&commented), None);

        let mut stray = EOCD.to_le_bytes().to_vec();
        stray.extend_from_slice(&[0xFF; 30]);
        assert_eq!(
            in_place_refusal(&with_comment(stored_zip(4096), &stray)),
            None
        );
        // A record that fits but claims a directory that is not there.
        let mut broken = empty_end_record(0);
        broken[8..10].copy_from_slice(&1u16.to_le_bytes());
        broken[10..12].copy_from_slice(&1u16.to_le_bytes());
        broken[12..16].copy_from_slice(&64u32.to_le_bytes());
        assert_eq!(
            in_place_refusal(&with_comment(stored_zip(4096), &broken)),
            None
        );
    }

    #[test]
    fn zip64_end_in_ignores_overflowing_size() {
        let mut t = vec![0u8; 60];
        t[0..4].copy_from_slice(&ZIP64_EOCD.to_le_bytes());
        t[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(zip64_end_in(&t, 60), None);
    }

    #[test]
    fn explicit_name_encoding_decodes_unflagged_gbk_that_looks_like_utf8() {
        // GBK bytes for "目录/a.txt" are also valid UTF-8 ("Ŀ¼/a.txt").
        let raw_name = b"\xC4\xBF\xC2\xBC/a.txt";
        assert_eq!(std::str::from_utf8(raw_name).unwrap(), "Ŀ¼/a.txt");

        let mut buf = Vec::new();
        let lfh_off = 0u32;
        buf.extend_from_slice(&LOCAL.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags (no UTF-8 bit)
        buf.extend_from_slice(&0u16.to_le_bytes()); // stored
        buf.extend_from_slice(&[0u8; 4]); // time + date
        buf.extend_from_slice(&crc32fast::hash(b"hi").to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(raw_name);
        buf.extend_from_slice(b"hi");

        let cd_off = buf.len() as u32;
        buf.extend_from_slice(&CDFH.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&crc32fast::hash(b"hi").to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&[0u8; 12]);
        buf.extend_from_slice(&lfh_off.to_le_bytes());
        buf.extend_from_slice(raw_name);

        let cd_size = buf.len() as u32 - cd_off;
        buf.extend_from_slice(&EOCD.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_off.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        let mut zip = ZipArchive::new(std::io::Cursor::new(buf)).unwrap();
        let (auto_units, auto_enc, auto_exp) = units(
            &mut zip,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )
        .unwrap();
        assert_eq!(auto_enc, None);
        assert!(!auto_exp);
        assert_eq!(auto_units[0].items[0].path, PathBuf::from("Ŀ¼/a.txt"));

        // Resuming an auto-detected GBK run must keep valid-UTF-8 unflagged names as UTF-8.
        let (det_units, det_enc, det_exp) = units(
            &mut zip,
            NameMode::Detected(NameEncoding::Gbk),
            crate::renames::RenameRule::Default,
        )
        .unwrap();
        assert_eq!(det_enc, None);
        assert!(!det_exp);
        assert_eq!(det_units[0].items[0].path, PathBuf::from("Ŀ¼/a.txt"));

        let (gbk_units, gbk_enc, gbk_exp) = units(
            &mut zip,
            NameMode::Explicit(NameEncoding::Gbk),
            crate::renames::RenameRule::Default,
        )
        .unwrap();
        assert_eq!(gbk_enc, Some(NameEncoding::Gbk));
        assert!(gbk_exp);
        assert_eq!(gbk_units[0].items[0].path, PathBuf::from("目录/a.txt"));

        let (cp437_units, cp437_enc, cp437_exp) = units(
            &mut zip,
            NameMode::Explicit(NameEncoding::Cp437),
            crate::renames::RenameRule::Default,
        )
        .unwrap();
        assert_eq!(cp437_enc, Some(NameEncoding::Cp437));
        assert!(cp437_exp);
        assert_eq!(cp437_units[0].items[0].path, PathBuf::from("─┐┬╝/a.txt"));
    }

    /// A ZIP of stored entries whose names are given as raw bytes, none of
    /// them flagged as UTF-8.
    fn unflagged_zip(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut records = Vec::new();
        for (name, data) in entries {
            let at = buf.len() as u32;
            let mut fields = Vec::new();
            fields.extend_from_slice(&0u16.to_le_bytes()); // flags (no UTF-8 bit)
            fields.extend_from_slice(&0u16.to_le_bytes()); // stored
            fields.extend_from_slice(&[0u8; 4]); // time + date
            fields.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
            fields.extend_from_slice(&(data.len() as u32).to_le_bytes());
            fields.extend_from_slice(&(data.len() as u32).to_le_bytes());
            fields.extend_from_slice(&(name.len() as u16).to_le_bytes());
            fields.extend_from_slice(&0u16.to_le_bytes()); // extra length
            buf.extend_from_slice(&LOCAL.to_le_bytes());
            buf.extend_from_slice(&20u16.to_le_bytes());
            buf.extend_from_slice(&fields);
            buf.extend_from_slice(name);
            buf.extend_from_slice(data);
            records.extend_from_slice(&CDFH.to_le_bytes());
            records.extend_from_slice(&20u16.to_le_bytes());
            records.extend_from_slice(&20u16.to_le_bytes());
            records.extend_from_slice(&fields);
            records.extend_from_slice(&[0u8; 10]); // comment, disk, attributes
            records.extend_from_slice(&at.to_le_bytes());
            records.extend_from_slice(name);
        }
        let cd_at = buf.len() as u32;
        buf.extend_from_slice(&records);
        buf.extend_from_slice(&EOCD.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(records.len() as u32).to_le_bytes());
        buf.extend_from_slice(&cd_at.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    /// The names left below a cut can be detected as another encoding than
    /// the whole archive's: here GBK with both names, CP437 with the first
    /// alone. Restore reads the restored archive as the run did, so it lists
    /// the entries under the names they had.
    #[test]
    fn a_restored_archive_keeps_the_encoding_the_run_detected() {
        let bytes = unflagged_zip(&[(b"_\xd3\xdf V", b"one"), (b"\xa3\xd0", b"two")]);
        let tmp = tempfile::tempdir().unwrap();
        let open_at = |name: &str, bytes: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            Arc::new(Storage::open(&path, false).unwrap())
        };
        let first = |opened: &super::super::Opened| opened.units[0].items[0].path.clone();

        let whole = super::super::open(&open_at("whole.zip", &bytes), None, None, None).unwrap();
        let detected = whole.format.name_encoding();
        assert_eq!(detected, Some(NameEncoding::Gbk));
        assert_eq!(first(&whole), PathBuf::from("_舆 V"));

        let keep = whole.units[1].start;
        let tail = Tail {
            start: 0,
            bytes: bytes.clone(),
        };
        let mut restored = bytes[..keep as usize].to_vec();
        restored.extend(rebuild_index(&tail, keep).unwrap());
        let storage = open_at("restored.zip", &restored);

        let again = super::super::open(&storage, None, None, None).unwrap();
        assert_eq!(again.format.name_encoding(), Some(NameEncoding::Cp437));
        assert_eq!(first(&again), PathBuf::from("_╙▀ V"));

        let as_run = super::super::open_as_detected(&storage, None, detected).unwrap();
        assert_eq!(as_run.units.len(), 1);
        assert_eq!(first(&as_run), first(&whole));
    }

    #[test]
    fn refuses_zip_whose_central_directory_holds_more_entries_than_eocd() -> Result<()> {
        let mut buf = Vec::new();
        {
            let mut w = ::zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = ::zip::write::SimpleFileOptions::default()
                .compression_method(::zip::CompressionMethod::Stored);
            w.start_file("a.txt", opts)?;
            std::io::Write::write_all(&mut w, b"one")?;
            w.start_file("b.txt", opts)?;
            std::io::Write::write_all(&mut w, b"two")?;
            w.finish()?;
        }
        // Patch the EOCD entry counts (this disk & total) from 2 down to 1.
        let eocd = buf.len() - 22;
        assert_eq!(u32_at(&buf, eocd), Some(EOCD));
        buf[eocd + 8..eocd + 10].copy_from_slice(&1u16.to_le_bytes());
        buf[eocd + 10..eocd + 12].copy_from_slice(&1u16.to_le_bytes());

        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("short-count.zip");
        std::fs::write(&path, &buf)?;
        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(
            &storage,
            None,
            None,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )?;
        let why = opened
            .format
            .refuses_in_place()
            .expect("undercounted EOCD must be refused in place");
        assert!(why.contains("holds 2 entries"), "{why}");
        assert!(why.contains("lists 1"), "{why}");
        assert_eq!(std::fs::read(&path)?, buf);
        Ok(())
    }

    #[test]
    fn normal_zip_with_matching_eocd_count_is_allowed_in_place() -> Result<()> {
        let mut buf = Vec::new();
        {
            let mut w = ::zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = ::zip::write::SimpleFileOptions::default()
                .compression_method(::zip::CompressionMethod::Stored);
            w.start_file("a.txt", opts)?;
            std::io::Write::write_all(&mut w, b"one")?;
            w.start_file("b.txt", opts)?;
            std::io::Write::write_all(&mut w, b"two")?;
            w.finish()?;
        }
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("normal.zip");
        std::fs::write(&path, &buf)?;
        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(
            &storage,
            None,
            None,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )?;
        assert_eq!(opened.format.refuses_in_place(), None);
        assert_eq!(opened.units.len(), 2);
        Ok(())
    }

    #[test]
    fn refuses_65538_entry_zip_with_wrapped_eocd_count() -> Result<()> {
        let count = 65_538u32;
        let mut local = Vec::new();
        let mut cd = Vec::new();
        for i in 0..count {
            let name = format!("f{i}");
            let nb = name.as_bytes();
            let offset = local.len() as u32;
            local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            local.extend_from_slice(&10u16.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(&0u32.to_le_bytes());
            local.extend_from_slice(&0u32.to_le_bytes());
            local.extend_from_slice(&0u32.to_le_bytes());
            local.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(nb);

            cd.extend_from_slice(&CDFH.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&10u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(nb);
        }
        let cd_offset = local.len() as u32;
        let cd_size = cd.len() as u32;
        let mut buf = local;
        buf.extend_from_slice(&cd);
        let wrapped = (count & 0xFFFF) as u16;
        buf.extend_from_slice(&EOCD.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&wrapped.to_le_bytes());
        buf.extend_from_slice(&wrapped.to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("wrapped.zip");
        std::fs::write(&path, &buf)?;
        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(
            &storage,
            None,
            None,
            NameMode::Auto,
            crate::renames::RenameRule::Default,
        )?;
        let why = opened
            .format
            .refuses_in_place()
            .expect("wrapped EOCD count must be refused in place");
        assert!(why.contains("holds 65538 entries"), "{why}");
        assert!(why.contains("lists 2"), "{why}");
        assert_eq!(std::fs::read(&path)?, buf);
        Ok(())
    }

    #[test]
    fn non_strict_and_padded_zip64_extra_blocks_probe_local_headers_and_version_journals()
    -> Result<()> {
        fn cdfh(
            name: &[u8],
            crc: u32,
            uncompressed32: u32,
            compressed32: u32,
            offset32: u32,
            disk16: u16,
            zip64_body: &[u8],
        ) -> Vec<u8> {
            let extra_len = (4 + zip64_body.len()) as u16;
            let mut r = Vec::new();
            r.extend_from_slice(&CDFH.to_le_bytes());
            r.extend_from_slice(&45u16.to_le_bytes());
            r.extend_from_slice(&45u16.to_le_bytes());
            r.extend_from_slice(&0u16.to_le_bytes());
            r.extend_from_slice(&0u16.to_le_bytes());
            r.extend_from_slice(&0u16.to_le_bytes());
            r.extend_from_slice(&0u16.to_le_bytes());
            r.extend_from_slice(&crc.to_le_bytes());
            r.extend_from_slice(&compressed32.to_le_bytes());
            r.extend_from_slice(&uncompressed32.to_le_bytes());
            r.extend_from_slice(&(name.len() as u16).to_le_bytes());
            r.extend_from_slice(&extra_len.to_le_bytes());
            r.extend_from_slice(&0u16.to_le_bytes());
            r.extend_from_slice(&disk16.to_le_bytes());
            r.extend_from_slice(&0u16.to_le_bytes());
            r.extend_from_slice(&0u32.to_le_bytes());
            r.extend_from_slice(&offset32.to_le_bytes());
            r.extend_from_slice(name);
            r.extend_from_slice(&0x0001u16.to_le_bytes());
            r.extend_from_slice(&(zip64_body.len() as u16).to_le_bytes());
            r.extend_from_slice(zip64_body);
            r
        }

        fn local_entry(name: &[u8], payload: &[u8], zip64_sizes: bool) -> (Vec<u8>, u32) {
            let crc = crc32fast::hash(payload);
            let mut out = Vec::new();
            let extra = if zip64_sizes {
                let mut e = Vec::with_capacity(20);
                e.extend_from_slice(&0x0001u16.to_le_bytes());
                e.extend_from_slice(&16u16.to_le_bytes());
                e.extend_from_slice(&(payload.len() as u64).to_le_bytes());
                e.extend_from_slice(&(payload.len() as u64).to_le_bytes());
                e
            } else {
                Vec::new()
            };
            out.extend_from_slice(&LOCAL.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            let sz32 = if zip64_sizes {
                0xFFFF_FFFFu32
            } else {
                payload.len() as u32
            };
            out.extend_from_slice(&sz32.to_le_bytes());
            out.extend_from_slice(&sz32.to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(&extra);
            out.extend_from_slice(payload);
            (out, crc)
        }

        // 1. Strict 24-byte (all 3 64-bit fields saturated) and strict 28-byte (all 4 saturated)
        //    read identically with no fixed-vs-compact disagreement.
        let mut strict24_body = Vec::new();
        strict24_body.extend_from_slice(&5_000_000_000u64.to_le_bytes());
        strict24_body.extend_from_slice(&4_200_000_000u64.to_le_bytes());
        strict24_body.extend_from_slice(&4_500_000_000u64.to_le_bytes());
        let strict24 = cdfh(
            b"entry.bin",
            0,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0,
            &strict24_body,
        );
        let (c24, f24) = record_readings(&strict24).expect("strict 24-byte ZIP64");
        assert!(f24.is_none());
        assert_eq!(
            c24,
            RecordValues {
                uncompressed: 5_000_000_000,
                compressed: 4_200_000_000,
                offset: 4_500_000_000,
                disk: 0,
            }
        );

        let mut strict28_body = strict24_body.clone();
        strict28_body.extend_from_slice(&70_000u32.to_le_bytes());
        let strict28 = cdfh(
            b"entry.bin",
            0,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0xFFFF,
            &strict28_body,
        );
        let (c28, f28) = record_readings(&strict28).expect("strict 28-byte ZIP64");
        assert!(f28.is_none());
        assert_eq!(
            c28,
            RecordValues {
                uncompressed: 5_000_000_000,
                compressed: 4_200_000_000,
                offset: 4_500_000_000,
                disk: 70_000,
            }
        );

        // 2. Paired-sizes branch: 16-byte [uncompressed, compressed] and 20-byte
        //    [uncompressed, compressed, disk] when offset is unsaturated and only compressed size
        //    is saturated. Verified against local header sizes.
        let payload = b"paired-sizes-payload";
        let (entry_bytes, crc) = local_entry(b"paired.bin", payload, true);
        for with_disk in [false, true] {
            let mut joined = b"PK".to_vec();
            let offset = joined.len() as u64;
            joined.extend_from_slice(&entry_bytes);
            let cd_start = joined.len() as u64;
            let mut body = Vec::new();
            let fake_other = if with_disk { 999u64 } else { 777u64 };
            body.extend_from_slice(&fake_other.to_le_bytes());
            body.extend_from_slice(&(payload.len() as u64).to_le_bytes());
            if with_disk {
                body.extend_from_slice(&0u32.to_le_bytes());
            }
            let rec = cdfh(
                b"paired.bin",
                crc,
                payload.len() as u32,
                0xFFFF_FFFF,
                offset as u32,
                if with_disk { 0xFFFF } else { 0 },
                &body,
            );
            joined.extend_from_slice(&rec);
            end_records(&mut joined, false, 0, 1, rec.len() as u64, cd_start, &[]);
            let parts = vec![Part {
                path: PathBuf::from("paired.zip"),
                start: 0,
                len: joined.len() as u64,
            }];
            let parsed = parse_split(&mut read_joined(&joined), 0, &parts)?;
            assert!(parsed.fixed_zip64);
            assert_eq!(parsed.entries[0].0, offset);
            assert_eq!(parsed.entries[0].2.compressed, payload.len() as u64);
            assert_eq!(parsed.entries[0].2.disk, 0);
        }

        // 3. Disambiguation when compact and fixed-slot disagree on a 24-byte 0x0001 block:
        //    - Padded compact record [real_offset, 99, 88] falls back to compact (fixed_zip64=false).
        //    - Neither matches -> refused.
        //    - Both match -> refused.
        let (local_a, crc_a) = local_entry(b"a.bin", b"hello", false);
        {
            let mut joined = b"PK".to_vec();
            joined.extend_from_slice(&local_a);
            let cd_start = joined.len() as u64;
            let mut body = Vec::new();
            body.extend_from_slice(&4u64.to_le_bytes());
            body.extend_from_slice(&99u64.to_le_bytes());
            body.extend_from_slice(&88u64.to_le_bytes());
            let rec = cdfh(b"a.bin", crc_a, 5, 5, 0xFFFF_FFFF, 0, &body);
            joined.extend_from_slice(&rec);
            end_records(&mut joined, false, 0, 1, rec.len() as u64, cd_start, &[]);
            let parts = vec![Part {
                path: PathBuf::from("padded.zip"),
                start: 0,
                len: joined.len() as u64,
            }];
            let parsed = parse_split(&mut read_joined(&joined), 0, &parts)?;
            assert!(
                !parsed.fixed_zip64,
                "padded compact must not force new journal version"
            );
            assert_eq!(parsed.entries[0].0, 4);
        }
        {
            let mut joined = b"PK".to_vec();
            joined.extend_from_slice(&local_a);
            let cd_start = joined.len() as u64;
            let mut body = Vec::new();
            body.extend_from_slice(&12u64.to_le_bytes());
            body.extend_from_slice(&5u64.to_le_bytes());
            body.extend_from_slice(&16u64.to_le_bytes());
            let rec = cdfh(b"a.bin", crc_a, 5, 5, 0xFFFF_FFFF, 0, &body);
            joined.extend_from_slice(&rec);
            end_records(&mut joined, false, 0, 1, rec.len() as u64, cd_start, &[]);
            let parts = vec![Part {
                path: PathBuf::from("neither.zip"),
                start: 0,
                len: joined.len() as u64,
            }];
            assert!(parse_split(&mut read_joined(&joined), 0, &parts).is_err());
        }
        {
            let mut joined = b"PK".to_vec();
            let off1 = joined.len() as u64;
            joined.extend_from_slice(&local_a);
            let off2 = joined.len() as u64;
            joined.extend_from_slice(&local_a);
            let cd_start = joined.len() as u64;
            let mut body = Vec::new();
            body.extend_from_slice(&off1.to_le_bytes());
            body.extend_from_slice(&5u64.to_le_bytes());
            body.extend_from_slice(&off2.to_le_bytes());
            let rec = cdfh(b"a.bin", crc_a, 5, 5, 0xFFFF_FFFF, 0, &body);
            joined.extend_from_slice(&rec);
            end_records(&mut joined, false, 0, 1, rec.len() as u64, cd_start, &[]);
            let parts = vec![Part {
                path: PathBuf::from("both.zip"),
                start: 0,
                len: joined.len() as u64,
            }];
            assert!(parse_split(&mut read_joined(&joined), 0, &parts).is_err());
        }

        // 4. Rebuild a single-file ZIP index whose entries carry 24-byte full ZIP64 blocks while
        //    sizes stay unsaturated in the fixed CDFH fields.
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        w.start_file("a.txt", opts)?;
        w.write_all(b"alpha")?;
        w.start_file("b.txt", opts)?;
        w.write_all(b"bravo")?;
        let base = w.finish()?.into_inner();
        let eocd = base.len() - 22;
        let cd_len = u32_at(&base, eocd + 12).unwrap() as usize;
        let cd_at = u32_at(&base, eocd + 16).unwrap() as usize;

        let mut custom_cd = Vec::new();
        let mut offsets = Vec::new();
        let mut at = cd_at;
        for _ in 0..2 {
            let nlen = u16_at(&base, at + 28).unwrap() as usize;
            let elen = u16_at(&base, at + 30).unwrap() as usize;
            let clen = u16_at(&base, at + 32).unwrap() as usize;
            let len = 46 + nlen + elen + clen;
            let mut r = base[at..at + len].to_vec();
            let orig_uncomp = u32_at(&r, 24).unwrap() as u64;
            let orig_comp = u32_at(&r, 20).unwrap() as u64;
            let orig_off = u32_at(&r, 42).unwrap() as u64;
            offsets.push(orig_off);
            r[42..46].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            let mut field = Vec::with_capacity(28);
            field.extend_from_slice(&0x0001u16.to_le_bytes());
            field.extend_from_slice(&24u16.to_le_bytes());
            field.extend_from_slice(&orig_uncomp.to_le_bytes());
            field.extend_from_slice(&orig_comp.to_le_bytes());
            field.extend_from_slice(&orig_off.to_le_bytes());
            let new_elen = (elen + field.len()) as u16;
            r[30..32].copy_from_slice(&new_elen.to_le_bytes());
            r.splice(46 + nlen..46 + nlen, field);
            custom_cd.extend_from_slice(&r);
            at += len;
        }
        assert_eq!(at, cd_at + cd_len);

        let mut archive = base[..cd_at].to_vec();
        archive.extend_from_slice(&custom_cd);
        end_records(
            &mut archive,
            false,
            0,
            2,
            custom_cd.len() as u64,
            cd_at as u64,
            &[],
        );
        let tail = Tail {
            start: 0,
            bytes: archive,
        };
        let rebuilt = rebuild_index(&tail, offsets[1])?;
        let rebuilt_eocd = rebuilt.len() - 22;
        assert_eq!(u16_at(&rebuilt, rebuilt_eocd + 10), Some(1));

        // 5. Split ZIP with non-strict 24-byte and 28-byte ZIP64 extra blocks where sizes stay
        //    unsaturated: fresh open sets fixed_zip64=true, session::begin writes journal v27,
        //    and resume/restore use Zip64Mode::Fixed while existing journals stay Compact.
        let (zip, files) = many_files();
        for full_len in [24usize, 28usize] {
            let (mut joined, mut parts) = split_set(&zip, 7_000, false);
            let orig = parse_split(&mut read_joined(&joined), 0, &parts)?;
            let prefix_len = orig.cd_start as usize;
            let mut new_cd = Vec::new();
            for (_, range, _) in &orig.entries {
                let mut r = orig.records[range.clone()].to_vec();
                let nlen = u16_at(&r, 28).unwrap() as usize;
                let elen = u16_at(&r, 30).unwrap() as usize;
                let uncomp = u32_at(&r, 24).unwrap() as u64;
                let comp = u32_at(&r, 20).unwrap() as u64;
                let off = u32_at(&r, 42).unwrap() as u64;
                let disk = u16_at(&r, 34).unwrap() as u32;
                r[42..46].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
                if full_len == 28 {
                    r[34..36].copy_from_slice(&0xFFFFu16.to_le_bytes());
                }
                let mut field = Vec::with_capacity(4 + full_len);
                field.extend_from_slice(&0x0001u16.to_le_bytes());
                field.extend_from_slice(&(full_len as u16).to_le_bytes());
                field.extend_from_slice(&uncomp.to_le_bytes());
                field.extend_from_slice(&comp.to_le_bytes());
                field.extend_from_slice(&off.to_le_bytes());
                if full_len == 28 {
                    field.extend_from_slice(&disk.to_le_bytes());
                }
                r[30..32].copy_from_slice(&((elen + field.len()) as u16).to_le_bytes());
                r.splice(46 + nlen..46 + nlen, field);
                new_cd.extend_from_slice(&r);
            }
            let last_idx = parts.len() - 1;
            let cd_off = orig.cd_start - parts[last_idx].start;
            joined.truncate(prefix_len);
            joined.extend_from_slice(&new_cd);
            end_records(
                &mut joined,
                false,
                last_idx as u32,
                orig.entries.len() as u64,
                new_cd.len() as u64,
                cd_off,
                &[],
            );
            parts[last_idx].len = joined.len() as u64 - parts[last_idx].start;

            let parsed = parse_split(&mut read_joined(&joined), 0, &parts)?;
            assert!(parsed.fixed_zip64);
            assert_eq!(
                parsed
                    .entries
                    .iter()
                    .map(|(h, _, _)| *h)
                    .collect::<Vec<_>>(),
                orig.entries.iter().map(|(h, _, _)| *h).collect::<Vec<_>>()
            );

            let tmp = tempfile::tempdir()?;
            let mut z01_path = PathBuf::new();
            for (idx_p, p) in parts.iter().enumerate() {
                let fname = if idx_p + 1 == parts.len() {
                    "set.zip".to_string()
                } else {
                    format!("set.z{:02}", idx_p + 1)
                };
                let fpath = tmp.path().join(fname);
                if idx_p == 0 {
                    z01_path = fpath.clone();
                }
                let slice = &joined[p.start as usize..(p.start + p.len) as usize];
                std::fs::write(&fpath, slice)?;
            }
            let job = crate::engine::Job::open(&z01_path, true, None, Default::default())?;
            assert!(job.fixed_zip64());
            let paths = crate::journal::Paths::for_archive(&z01_path);
            let out_dir = tmp.path().join("out");
            let journal = crate::session::begin(&job, &paths, out_dir, true, None)?;
            assert!(journal.fixed_zip64);
            let raw_j: serde_json::Value = serde_json::from_slice(&std::fs::read(&paths.journal)?)?;
            assert_eq!(raw_j["version"], 27);
            let (loaded, saved_tail) = crate::journal::Journal::load(&paths)?;
            assert!(loaded.fixed_zip64);
            let resumed =
                crate::engine::Job::resume(&loaded, saved_tail, false, None, Default::default())?;
            assert_eq!(resumed.units.len(), files.len());

            let normalized = normalize(&parsed)?;
            let mut one_file = joined[..parsed.cd_start as usize].to_vec();
            one_file.extend_from_slice(&normalized);
            let mut z = ZipArchive::with_config(
                Config {
                    archive_offset: ArchiveOffset::Known(0),
                },
                Cursor::new(one_file),
            )?;
            for (name, data) in &files {
                let mut out = Vec::new();
                z.by_name(name)?.read_to_end(&mut out)?;
                assert_eq!(&out, data);
            }
        }
        Ok(())
    }
}
