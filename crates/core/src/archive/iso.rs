//! An ISO 9660 disc image: 2048-byte sectors, volume descriptors from sector
//! 16, and directories whose records point at each file's data, its extent.
//! Every file's data is one or more extents of its own, so a unit is the
//! data at one place on the disc, from its lowest sector to where the next
//! unit's starts. The descriptors, path tables and directories sit in front
//! of the data in the images mkisofs, xorriso, genisoimage and hdiutil
//! write, so cutting the data from the end leaves them whole: a resumed run
//! reads them again and skips the files whose data is gone.
//!
//! Names come from Rock Ridge where the image has it (Unix names, modes and
//! links), else from Joliet (UTF-16 names), else from the plain ISO 9660
//! names with their `;1` version dropped.
//!
//! Restore keeps the front and rewrites each directory sector without the
//! records of files already extracted, in every tree the image has, and
//! shrinks the volume size in each descriptor to what is left.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};

use super::storage::{Reader, Storage, Tail};
use super::{
    Codec, Damaged, Format, Item, Kind, Opened, Sink, Stream, Unit, Worker, safe_unix_path,
};
use crate::fsutil;

pub const NAME: &str = "iso";
pub(crate) const SECTOR: u64 = 2048;
/// Descriptors are read from here, after the 32 KiB system area.
const FIRST_DESCRIPTOR: u64 = 16;
/// More than any image needs; stops a damaged image from reading forever.
const MOST_DESCRIPTORS: u64 = 64;
const MOST_DEPTH: usize = 64;
const MOST_DIRECTORY_BYTES: u64 = 512 << 20;
const MOST_RECORDS: usize = 4_000_000;
/// How much of a folder is read at once.
const DIRECTORY_PIECE: u64 = 1 << 20;

/// Whether the file holds an ISO 9660 volume descriptor where one belongs.
pub(crate) fn is_iso(at: &mut impl FnMut(u64, &mut [u8]) -> Result<bool>) -> Result<bool> {
    for offset in [0x8001, 0x8801, 0x9001] {
        let mut id = [0u8; 5];
        if at(offset, &mut id)? && (id == *b"CD001" || id == *b"BEA01") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One directory record, as much of it as is used here.
#[derive(Clone)]
struct Record {
    extent: u64,
    size: u64,
    flags: u8,
    name: Vec<u8>,
    system_use: Vec<u8>,
    date: [u8; 7],
    /// File unit size or gap set: the data alternates with other data.
    interleaved: bool,
}

const DIR: u8 = 0x02;
const ASSOCIATED: u8 = 0x04;
const MULTI_EXTENT: u8 = 0x80;

/// A volume descriptor's root and what kind of names its tree has.
struct Volume {
    root: Record,
    joliet: bool,
}

/// A file, folder or link found in the tree that gives the names.
pub(super) struct Found {
    pub(super) path: PathBuf,
    pub(super) kind: Kind,
    /// The extents holding its data, in order: byte offset and length. An
    /// offset of [`ZEROS`] is a stretch the image does not record, read as
    /// zeros.
    pub(super) extents: Vec<(u64, u64)>,
    pub(super) size: u64,
    pub(super) mode: Option<u32>,
    pub(super) mtime: Option<SystemTime>,
    /// A link's target, or a small file's data kept in its UDF entry.
    pub(super) target: Option<Vec<u8>>,
    /// The UDF record naming it, which restore takes out of its folder.
    pub(super) fid: Option<super::udf::Fid>,
}

/// An extent offset that stands for zeros the image does not record.
pub(super) const ZEROS: u64 = u64::MAX;

/// The data of one unit: files whose data starts at the same place, which
/// an image may share between several names.
struct Group {
    /// Index into `found` of each item of the unit, in item order.
    members: Vec<usize>,
}

struct Iso {
    storage: Arc<Storage>,
    found: Vec<Found>,
    groups: Vec<Group>,
    in_place: Option<String>,
}

pub fn open(storage: &Arc<Storage>, tail: Option<Arc<Tail>>) -> Result<Opened> {
    let resuming = tail.as_ref().map(|t| t.start);
    let len = storage.original_len();
    let mut reader = storage.reader(tail);
    let scan = scan(&mut reader, len)?;
    let Scan {
        found,
        mut metadata_end,
        unlisted,
        unread,
        mixed_names,
        declared_data,
        other_extents,
        udf,
        ..
    } = scan;
    metadata_end = metadata_end.next_multiple_of(SECTOR);

    // Group by where the data starts. Folders and files without data go with
    // the lowest group, which is cut last: until then a restore keeps their
    // records, so a folder never hides files still in the image.
    let mut by_start: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    let mut no_data = Vec::new();
    for (i, f) in found.iter().enumerate() {
        match f.extents.iter().find(|e| e.1 > 0 && e.0 != ZEROS) {
            Some(&(start, _)) if has_data(f) => by_start.entry(start).or_default().push(i),
            _ => no_data.push(i),
        }
    }
    for (&start, members) in &by_start {
        for &i in members {
            for &(at, n) in &found[i].extents {
                if at != ZEROS && at + n > len {
                    return Err(cut_short(&found[i].path, start, resuming.is_some()));
                }
            }
        }
    }
    let mut in_place = if mixed_names {
        Some(
            "only some of the image's Rock Ridge records hold their names, so the names it lists \
             could change as files are cut from it"
                .to_string(),
        )
    } else {
        unlisted.map(|what| {
            format!(
                "the image holds {what}, which is not one of its files, so extracting it in place \
                 would delete it unseen"
            )
        })
    };
    if unread && in_place.is_none() {
        in_place = Some(
            "part of the image's Rock Ridge data, which holds its links and permissions, can't be \
             read, so extracting it in place could leave empty files where links belong"
                .to_string(),
        );
    }
    if declared_data && in_place.is_none() {
        in_place = Some(
            "a link or folder in the image also points at file data, so cutting that file \
             from the image would take the link or folder with it"
                .to_string(),
        );
    }
    let starts: Vec<u64> = by_start.keys().copied().collect();
    if in_place.is_none() {
        let first = starts.first().copied();
        if first.is_some_and(|start| start < metadata_end) {
            in_place = Some(
                "the image keeps folder records or its UDF anchor after the start of file data, so \
                 its files can't be cut from the end one by one"
                    .to_string(),
            );
        } else if has_unlisted_tree_extent(&other_extents, &found, first.filter(|_| udf)) {
            in_place = Some(
                "another ISO 9660 tree's names list a file that extracting in place would \
                 delete unseen"
                    .to_string(),
            );
        }
    }
    for (n, (&start, members)) in by_start.iter().enumerate() {
        let next = starts.get(n + 1).copied().unwrap_or(len);
        let reaches = members
            .iter()
            .flat_map(|&i| found[i].extents.iter())
            .filter(|e| e.0 != ZEROS)
            .map(|&(at, n)| at + n)
            .max()
            .unwrap_or(start);
        let behind = members
            .iter()
            .flat_map(|&i| found[i].extents.iter())
            .any(|&(at, n)| n > 0 && at != ZEROS && at < start);
        if (reaches > next || behind) && in_place.is_none() {
            in_place = Some(
                "files in the image share or interleave their data, so they can't be cut from \
                 the end one by one"
                    .to_string(),
            );
        }
    }

    let mut groups: Vec<(u64, Vec<usize>)> = by_start.into_iter().collect();
    match groups.first_mut() {
        Some(first) => first.1.extend(no_data),
        None if !no_data.is_empty() => groups.push((metadata_end.min(len), no_data)),
        None => {}
    }
    // A resumed run's image passed this when it started; by now the blocks
    // of links already made may be cut and read as zeros.
    if resuming.is_none()
        && let Some(f) = found
            .iter()
            .find(|f| f.kind == Kind::Symlink && f.target.as_ref().is_none_or(|t| t.is_empty()))
    {
        bail!(
            "'{}' is a link whose target HatchZip can't read. Nothing was modified",
            f.path.display()
        );
    }
    let mut units = Vec::new();
    let mut kept = Vec::new();
    for (start, members) in groups {
        if resuming.is_some_and(|r| start >= r) {
            continue;
        }
        let items = members
            .iter()
            .map(|&i| {
                let f = &found[i];
                Item {
                    path: f.path.clone(),
                    size: f.size,
                    kind: f.kind.clone(),
                    mode: f.mode,
                    mtime: f.mtime,
                }
            })
            .collect();
        units.push(Unit {
            start,
            key: kept.len(),
            items,
            encrypted: false,
        });
        kept.push(Group { members });
    }
    super::size_links(units.iter_mut().flat_map(|u: &mut Unit| &mut u.items));
    Ok(Opened {
        name: NAME,
        format: Box::new(Iso {
            storage: storage.clone(),
            found,
            groups: kept,
            in_place,
        }),
        units,
        tail_start: resuming.unwrap_or(len),
    })
}

fn cut_short(path: &Path, _start: u64, resuming: bool) -> anyhow::Error {
    let state = if resuming {
        "This run cut nothing more from it"
    } else {
        "Nothing was modified"
    };
    Damaged(anyhow::Error::new(super::CutShort(format!(
        "this disc image ends before the data of '{}', so it is incomplete. {state}; \
         download or create it again",
        path.display()
    ))))
    .into()
}

pub(super) fn damaged(why: &str) -> anyhow::Error {
    Damaged(anyhow!(
        "this disc image can't be read: {why}. Nothing was modified; download or create it again"
    ))
    .into()
}

/// What a walk of the image found.
struct Scan {
    found: Vec<Found>,
    /// Where the last descriptor, path table, folder or continuation area
    /// ends.
    metadata_end: u64,
    /// Every folder's extent in every tree, for restore.
    folders: Vec<(u64, u64)>,
    /// Where each volume descriptor lies.
    descriptors: Vec<u64>,
    /// Bytes no file lists, which a cut would free unseen: a boot image,
    /// a partition table, data past the volume or an associated file.
    unlisted: Option<&'static str>,
    /// Part of the Rock Ridge tree beside a UDF one can't be read, so links
    /// may be among the UDF tree's empty files.
    unread: bool,
    /// The names come from Joliet because some Rock Ridge records have no
    /// `NM`, but others have one.
    mixed_names: bool,
    /// A Rock Ridge link or moved folder declares data; see [`Names`].
    declared_data: bool,
    /// File extents found only in directory trees not used for naming.
    other_extents: Vec<(u64, u64)>,
    udf: bool,
    /// The UDF tree's folders, for restore.
    udf_folders: super::udf::Folders,
}

fn scan(reader: &mut Reader, len: u64) -> Result<Scan> {
    let mut primary = None;
    let mut joliet = None;
    let mut others = Vec::new();
    let mut descriptors = Vec::new();
    let mut metadata_end = 0;
    let mut path_tables = Vec::new();
    let mut found_end = false;
    let mut udf = false;
    let mut unlisted = None;
    let mut volume_end = None;
    // ISO 9660's descriptors, then UDF's recognition sequence (BEA01,
    // NSR02 or NSR03, TEA01), either of which may be missing.
    for n in 0..MOST_DESCRIPTORS {
        let at = (FIRST_DESCRIPTOR + n) * SECTOR;
        if at + SECTOR > len {
            break;
        }
        let sector = read_at(reader, at, SECTOR, len)?;
        match &sector[1..6] {
            b"CD001" => {}
            b"NSR02" | b"NSR03" => {
                udf = true;
                metadata_end = at + SECTOR;
                continue;
            }
            b"BEA01" | b"BOOT2" | b"CDW02" => {
                metadata_end = at + SECTOR;
                continue;
            }
            b"TEA01" => {
                metadata_end = at + SECTOR;
                break;
            }
            _ if found_end => break,
            _ => return Err(damaged("a volume descriptor is malformed")),
        }
        metadata_end = at + SECTOR;
        match sector[0] {
            0 => unlisted = Some("a boot image"),
            255 => found_end = true,
            1 | 2 => {
                if u16::from_le_bytes([sector[128], sector[129]]) as u64 != SECTOR {
                    bail!(damaged("its sectors are not 2048 bytes"));
                }
                let root = record(&sector[156..190])
                    .ok_or_else(|| damaged("a root folder record is malformed"))?;
                let size = le32(&sector[132..]) as u64;
                for table in [le32(&sector[140..]), le32(&sector[144..])] {
                    if table != 0 {
                        path_tables.push((table as u64 * SECTOR, size));
                    }
                }
                for table in [be32(&sector[148..]), be32(&sector[152..])] {
                    if table != 0 {
                        path_tables.push((table as u64 * SECTOR, size));
                    }
                }
                descriptors.push(at);
                if sector[0] == 1 {
                    volume_end = Some(le32(&sector[80..]) as u64 * SECTOR);
                }
                let escape = &sector[88..120];
                let is_joliet = sector[0] == 2
                    && [b"%/@", b"%/C", b"%/E"]
                        .iter()
                        .any(|e| escape.windows(3).any(|w| w == *e));
                let volume = Volume {
                    root,
                    joliet: is_joliet,
                };
                if sector[0] == 1 && primary.is_none() {
                    primary = Some(volume);
                } else if is_joliet && joliet.is_none() {
                    joliet = Some(volume);
                } else {
                    others.push(volume);
                }
            }
            _ => {}
        }
    }
    if primary.is_some() && !found_end {
        bail!(damaged("its volume descriptors have no end"));
    }
    if primary.is_none() && !udf {
        bail!(damaged("it has no primary volume descriptor"));
    }
    for (at, size) in path_tables {
        metadata_end = metadata_end.max(at + size);
    }
    if volume_end.is_some_and(|end| len > end) {
        unlisted = Some("data past the end of its volume, such as an added partition");
    }
    // Hybrid images keep an MBR or GPT for USB boot here.
    let system_area = read_at(reader, 0, FIRST_DESCRIPTOR * SECTOR, len)?;
    if system_area.iter().any(|&b| b != 0) {
        unlisted = Some("a partition table or boot code in its 32 KiB system area");
    }

    let mut folders = Vec::new();
    let mut budget = MOST_DIRECTORY_BYTES;
    let mut found = Vec::new();
    let mut udf_folders = Default::default();
    let root = |v: &Volume| (v.root.extent, v.root.size);
    let mut walked = HashSet::new();
    let mut associated = false;
    let mut other_extents = Vec::new();
    let mut mixed_names = false;
    let mut declared_data = false;
    // UDF gives the names where the image has it: on a Windows image the
    // ISO 9660 side holds only a note saying so.
    if udf {
        (found, udf_folders) = super::udf::scan(reader, len, &mut metadata_end, &mut budget)?;
    } else if let Some(primary) = &primary {
        // Rock Ridge shows in the root's own "." record.
        let root_entries = read_dir(reader, &primary.root, len, &mut budget)?;
        let skip = root_entries
            .first()
            .and_then(|dot| susp_skip(&dot.system_use));
        let from = match (skip, &joliet) {
            (Some(_), _) | (None, None) => primary,
            (None, Some(j)) => j,
        };
        let names = walk(
            reader,
            from,
            skip.is_some(),
            skip.unwrap_or(0),
            len,
            &mut budget,
            Some(&mut found),
            &mut other_extents,
            &mut folders,
            &mut metadata_end,
            &mut associated,
            None,
        )?;
        walked.insert(root(from));
        declared_data = names.declared_data;
        // hdiutil writes Rock Ridge without NM entries, so its plain names
        // are cut to 8.3 and upper case; Joliet has the real ones then.
        if names.without
            && let Some(j) = &joliet
            && walked.insert(root(j))
        {
            // Restore takes out the records of the files it cuts. Were those
            // all that lack a name, the image would read its Rock Ridge
            // names again, which list what the Joliet tree may not.
            mixed_names = names.with;
            let rock_ridge = std::mem::take(&mut found);
            other_extents.extend(rock_ridge.iter().flat_map(|f| f.extents.iter().copied()));
            walk(
                reader,
                j,
                false,
                0,
                len,
                &mut budget,
                Some(&mut found),
                &mut other_extents,
                &mut folders,
                &mut metadata_end,
                &mut associated,
                None,
            )?;
            if !take_links_and_modes_by_extent(&mut found, &rock_ridge) {
                unlisted = Some("links that only its Rock Ridge names list");
            }
        }
    }
    // Restore needs every descriptor, but several can name the same tree.
    for other in primary.iter().chain(&joliet).chain(&others) {
        if walked.insert(root(other)) {
            walk(
                reader,
                other,
                false,
                0,
                len,
                &mut budget,
                None,
                &mut other_extents,
                &mut folders,
                &mut metadata_end,
                &mut associated,
                None,
            )?;
        }
    }
    let mut unread = false;
    if udf
        && let Some(primary) = &primary
        && let Some(rock_ridge) = rock_ridge_tree(reader, primary, len)?
    {
        metadata_end = metadata_end.max(rock_ridge.metadata_end);
        unread = rock_ridge.unread;
        if !take_links_and_modes(&mut found, &rock_ridge.found) {
            unlisted = Some("links that only its Rock Ridge names list");
        }
    }
    if associated {
        unlisted = Some("associated files, such as Mac resource forks");
    }
    Ok(Scan {
        found,
        metadata_end,
        folders,
        descriptors,
        unlisted,
        unread,
        mixed_names,
        declared_data,
        other_extents,
        udf,
        udf_folders,
    })
}

/// What the Rock Ridge fields beside a UDF tree say.
struct RockRidgeTree {
    found: Vec<Found>,
    /// Where the last of them ends.
    metadata_end: u64,
    /// Some of them can't be read, so `found` may lack links.
    unread: bool,
}

/// The primary tree as its Rock Ridge fields describe it, for an image whose
/// names come from UDF. `None` when it has none: the image is complete
/// without them. When only some can be read, the links among those still
/// come out right in a run that keeps the image.
fn rock_ridge_tree(
    reader: &mut Reader,
    primary: &Volume,
    len: u64,
) -> Result<Option<RockRidgeTree>> {
    let mut budget = MOST_DIRECTORY_BYTES;
    let root = read_dir(reader, &primary.root, len, &mut budget)?;
    let Some(skip) = root.first().and_then(|dot| susp_skip(&dot.system_use)) else {
        return Ok(None);
    };
    let mut found = Vec::new();
    let mut metadata_end = 0;
    let mut unread = false;
    let walked = walk(
        reader,
        primary,
        true,
        skip,
        len,
        &mut budget,
        Some(&mut found),
        &mut Vec::new(),
        &mut Vec::new(),
        &mut metadata_end,
        &mut false,
        Some(&mut unread),
    );
    match walked {
        Ok(_) => {}
        // The drive failed, which says nothing about the image.
        Err(e) if e.is::<std::io::Error>() => return Err(e),
        Err(_) => unread = true,
    }
    Ok(Some(RockRidgeTree {
        found,
        metadata_end,
        unread,
    }))
}

/// Gives the UDF tree's files what only Rock Ridge records of them. mkisofs
/// writes both trees with `-udf -R`, but in UDF it records a symbolic link
/// as an empty file, and every file as read-only and not executable. Returns
/// whether every link found its place.
fn take_links_and_modes(found: &mut [Found], rock_ridge: &[Found]) -> bool {
    // It writes `_` in a UDF name for the characters Joliet can't hold.
    let key = |path: &Path| -> String {
        let held = |c: char| !c.is_control() && !"*:;?\\".contains(c);
        path.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
            .replace(|c| !held(c), "_")
    };
    let mut at: HashMap<String, Option<usize>> = HashMap::new();
    for (i, f) in found.iter().enumerate() {
        // Two names that read alike could each be either one.
        at.entry(key(&f.path))
            .and_modify(|i| *i = None)
            .or_insert(Some(i));
    }
    let mut placed = true;
    for r in rock_ridge {
        let same = at.get(&key(&r.path)).copied().flatten();
        let Some(f) = same.map(|i| &mut found[i]) else {
            // A link held as data is in the image's bytes, which the check
            // for data no file lists covers.
            placed &= r.kind != Kind::Symlink || !r.extents.is_empty();
            continue;
        };
        if r.kind == Kind::Symlink && f.kind == Kind::File {
            if f.size > 0 {
                placed = false;
                continue;
            }
            f.kind = Kind::Symlink;
            f.size = r.size;
            f.target.clone_from(&r.target);
            f.extents.clear();
        }
        if r.kind == f.kind && r.mode.is_some() {
            f.mode = r.mode;
        }
    }
    placed
}

/// Entries sharing at least one recorded byte with another entry.
fn overlapping_entries(entries: &[Found]) -> Vec<bool> {
    let mut ranges = Vec::new();
    for (owner, entry) in entries.iter().enumerate() {
        for &(start, len) in &entry.extents {
            if len != 0
                && start != ZEROS
                && let Some(end) = start.checked_add(len)
            {
                ranges.push((start, end, owner));
            }
        }
    }
    ranges.sort_unstable();
    let mut shared = vec![false; entries.len()];
    let mut furthest = 0;
    let mut furthest_owner = 0;
    for (start, end, owner) in ranges {
        // Any other earlier range still active here already overlapped
        // the furthest one. If their owners differ, both are already marked.
        if start < furthest && owner != furthest_owner {
            shared[owner] = true;
            shared[furthest_owner] = true;
        }
        if end > furthest {
            furthest = end;
            furthest_owner = owner;
        }
    }
    shared
}

fn take_links_and_modes_by_extent(found: &mut [Found], rock_ridge: &[Found]) -> bool {
    let mut at: HashMap<Vec<(u64, u64)>, Vec<usize>> = HashMap::new();
    for (i, f) in found.iter().enumerate() {
        if !f.extents.is_empty() {
            at.entry(f.extents.clone()).or_default().push(i);
        }
    }
    let mut rr_by_extent: HashMap<&[(u64, u64)], Vec<usize>> = HashMap::new();
    for (i, r) in rock_ridge.iter().enumerate() {
        if !r.extents.is_empty() {
            rr_by_extent
                .entry(r.extents.as_slice())
                .or_default()
                .push(i);
        }
    }

    let mut overlaps = None;
    let mut placed = true;
    for (ri, r) in rock_ridge.iter().enumerate() {
        if r.kind != Kind::Symlink {
            continue;
        }
        let Some(targets) = (!r.extents.is_empty())
            .then(|| at.get(r.extents.as_slice()))
            .flatten()
            .filter(|t| t.len() == 1)
        else {
            placed = false;
            continue;
        };
        let target_idx = targets[0];
        let (rr_shared, found_shared) = overlaps
            .get_or_insert_with(|| (overlapping_entries(rock_ridge), overlapping_entries(found)));
        if rr_shared[ri] || found_shared[target_idx] || found[target_idx].kind != Kind::File {
            placed = false;
            continue;
        }
        let f = &mut found[target_idx];
        f.kind = Kind::Symlink;
        f.size = r.size;
        f.target.clone_from(&r.target);
        if r.mode.is_some() {
            f.mode = r.mode;
        }
    }

    for (extents, rr_indices) in rr_by_extent {
        if !rr_indices.iter().all(|&i| rock_ridge[i].kind == Kind::File) {
            continue;
        }
        let Some(mode) = rock_ridge[rr_indices[0]].mode else {
            continue;
        };
        if !rr_indices.iter().all(|&i| rock_ridge[i].mode == Some(mode)) {
            continue;
        }
        if let Some(targets) = at.get(extents) {
            for &fi in targets {
                if found[fi].kind == Kind::File {
                    found[fi].mode = Some(mode);
                }
            }
        }
    }
    placed
}

const UDF_NOTE_EXEMPT_BYTES: u64 = 4 * SECTOR;

fn has_unlisted_tree_extent(
    other: &[(u64, u64)],
    found: &[Found],
    udf_exempt_before: Option<u64>,
) -> bool {
    let mut ranges: Vec<(u64, u64)> = found
        .iter()
        .filter(|f| has_data(f))
        .flat_map(|f| f.extents.iter().copied())
        .filter(|&(at, n)| n > 0 && at != ZEROS)
        .filter_map(|(at, n)| at.checked_add(n).map(|end| (at, end)))
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut exempt = 0u64;
    let mut notes = HashSet::new();
    for &(at, n) in other.iter().filter(|&&(at, n)| n > 0 && at != ZEROS) {
        let Some(end) = at.checked_add(n) else {
            return true;
        };
        if udf_exempt_before.is_some_and(|first| end <= first) {
            // The same Windows README can appear in several trees.
            if notes.insert((at, n)) {
                exempt = exempt.saturating_add(n);
                if exempt > UDF_NOTE_EXEMPT_BYTES {
                    return true;
                }
            }
            continue;
        }
        let i = merged.partition_point(|&(s, _)| s <= at);
        if i == 0 || merged[i - 1].1 < end {
            return true;
        }
    }
    false
}

/// Whether the records a Rock Ridge walk named have an `NM` entry, and
/// whether one it made a link or a moved folder declares data.
#[derive(Default)]
struct Names {
    with: bool,
    without: bool,
    /// Restore keeps or drops a record by the data it declares, so it would
    /// drop such a link or folder with whichever file's data lies there,
    /// while extraction puts it in the lowest unit.
    declared_data: bool,
}

/// `unread` is for a tree that only adds to the names of another: it is set
/// where Rock Ridge fields can't be read, and the walk goes on. Without it
/// such a field fails the walk.
#[allow(clippy::too_many_arguments)]
fn walk(
    reader: &mut Reader,
    volume: &Volume,
    rock_ridge: bool,
    skip: usize,
    len: u64,
    budget: &mut u64,
    mut found: Option<&mut Vec<Found>>,
    other_extents: &mut Vec<(u64, u64)>,
    folders: &mut Vec<(u64, u64)>,
    metadata_end: &mut u64,
    associated: &mut bool,
    mut unread: Option<&mut bool>,
) -> Result<Names> {
    let mut names = Names::default();
    let mut seen = HashSet::new();
    let mut stack = vec![(volume.root.clone(), PathBuf::new(), 0usize)];
    let mut records = 0usize;
    while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > MOST_DEPTH {
            bail!(damaged("its folders nest too deep"));
        }
        if !seen.insert(dir.extent) {
            continue;
        }
        folders.push((dir.extent, dir.size));
        *metadata_end = (*metadata_end).max(dir.extent + dir.size);
        let entries = read_dir(reader, &dir, len, budget)?;
        let mut i = 0;
        while i < entries.len() {
            let r = &entries[i];
            i += 1;
            records += 1;
            if records > MOST_RECORDS {
                bail!(damaged("it holds too many folder records"));
            }
            if r.flags & ASSOCIATED != 0 {
                *associated = true;
                continue;
            }
            if r.name == [0] || r.name == [1] {
                continue;
            }
            let rr = if rock_ridge {
                rock_ridge_fields(reader, r, skip, len, metadata_end)?
            } else {
                RockRidge::default()
            };
            if let Some(why) = rr.unread {
                match unread.as_deref_mut() {
                    Some(unread) => *unread = true,
                    None => return Err(why),
                }
            }
            if rr.relocated {
                continue;
            }
            if rock_ridge {
                names.with |= rr.name.is_some();
                names.without |= rr.name.is_none();
            }
            let name = match &rr.name {
                Some(n) => n.clone(),
                None if volume.joliet => joliet_name(&r.name),
                None => plain_name(&r.name),
            };
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                bail!(damaged("a name in it is invalid"));
            }
            let path = prefix.join(&name);
            let is_dir = r.flags & DIR != 0 || rr.child.is_some();
            if is_dir {
                let mut sub = r.clone();
                if let Some(child) = rr.child {
                    names.declared_data |= r.flags & DIR == 0 && r.size > 0;
                    sub.extent = child;
                    sub.size = SECTOR;
                    let dot = read_dir(reader, &sub, len, budget)?;
                    if let Some(d) = dot.first() {
                        sub.size = d.size;
                    }
                }
                if let Some(found) = found.as_deref_mut() {
                    found.push(Found {
                        path: checked(&path)?,
                        kind: Kind::Dir,
                        extents: Vec::new(),
                        size: 0,
                        mode: rr.mode,
                        mtime: time(&r.date),
                        target: None,
                        fid: None,
                    });
                }
                stack.push((sub, path, depth + 1));
                continue;
            }
            let mut extents = vec![(r.extent, r.size)];
            let mut interleaved = r.interleaved;
            let mut last = r;
            while last.flags & MULTI_EXTENT != 0 {
                let Some(next) = entries.get(i) else {
                    bail!(damaged("a file's last part is missing"));
                };
                i += 1;
                extents.push((next.extent, next.size));
                interleaved |= next.interleaved;
                last = next;
            }
            // Its data is spread in units between other data, which would be
            // read as one run and come out wrong.
            if interleaved && found.is_some() {
                bail!(
                    "'{}' is recorded interleaved, which HatchZip can't read yet. Nothing was \
                     modified",
                    path.display()
                );
            }
            let Some(found) = found.as_deref_mut() else {
                other_extents.extend(extents.into_iter().filter(|&(at, n)| n > 0 && at != ZEROS));
                continue;
            };
            if rr.link.is_some() && !rr.link_in_data {
                names.declared_data |= extents.iter().any(|e| e.1 > 0);
            }
            let (kind, size, target) = match rr.link {
                Some(target) => (Kind::Symlink, target.len() as u64, Some(target)),
                None => (Kind::File, extents.iter().map(|e| e.1).sum(), None),
            };
            found.push(Found {
                path: checked(&path)?,
                kind,
                // A target held as data goes with the unit it lies in, so a
                // cut never takes it before the link is made.
                extents: if target.is_none() || rr.link_in_data {
                    extents
                } else {
                    Vec::new()
                },
                size,
                mode: rr.mode,
                mtime: time(&r.date),
                target,
                fid: None,
            });
        }
    }
    Ok(names)
}

fn checked(path: &Path) -> Result<PathBuf> {
    let text = path.to_string_lossy();
    safe_unix_path(&text).ok_or_else(|| {
        anyhow!("'{text}' would be written outside the destination folder; extraction refused")
    })
}

pub(super) fn read_at(reader: &mut Reader, at: u64, n: u64, len: u64) -> Result<Vec<u8>> {
    if at.checked_add(n).is_none_or(|end| end > len) {
        return Err(Damaged(anyhow::Error::new(super::CutShort(
            "this disc image ends inside its folder records, so it is incomplete. Nothing was \
             modified; download or create it again"
                .into(),
        )))
        .into());
    }
    reader
        .seek(SeekFrom::Start(at))
        .context("reading the disc image")?;
    let mut buf = vec![0u8; n as usize];
    reader
        .read_exact(&mut buf)
        .context("reading the disc image")?;
    Ok(buf)
}

/// The records of folder `dir`. A record never crosses a sector; a zero
/// length byte ends the records of a sector.
fn read_dir(reader: &mut Reader, dir: &Record, len: u64, budget: &mut u64) -> Result<Vec<Record>> {
    let size = dir.size.next_multiple_of(SECTOR);
    *budget = budget
        .checked_sub(size)
        .ok_or_else(|| damaged("its folders are larger than any disc's"))?;
    let mut out = Vec::new();
    // In pieces, so a damaged size costs reads, not one huge allocation.
    let mut at = 0;
    while at < size {
        let n = DIRECTORY_PIECE.min(size - at);
        let data = read_at(reader, dir.extent + at, n, len)?;
        for_records(&data, &mut out)?;
        at += n;
    }
    Ok(out)
}

/// Parses the records of whole sectors in `data` into `out`.
fn for_records(data: &[u8], out: &mut Vec<Record>) -> Result<()> {
    for sector in data.chunks(SECTOR as usize) {
        let mut at = 0;
        while at < sector.len() && sector[at] != 0 {
            let n = sector[at] as usize;
            let raw = sector
                .get(at..at + n)
                .ok_or_else(|| damaged("a folder record runs past its sector"))?;
            out.push(record(raw).ok_or_else(|| damaged("a folder record is malformed"))?);
            at += n;
        }
    }
    Ok(())
}

fn record(raw: &[u8]) -> Option<Record> {
    if raw.len() < 34 || (raw[0] as usize) < 34 || raw[0] as usize > raw.len() {
        return None;
    }
    let total = raw[0] as usize;
    let name_len = raw[32] as usize;
    let name_end = 33 + name_len;
    if name_end > total {
        return None;
    }
    let su_start = name_end + name_len.is_multiple_of(2) as usize;
    let mut date = [0u8; 7];
    date.copy_from_slice(&raw[18..25]);
    Some(Record {
        extent: le32(&raw[2..]) as u64 * SECTOR,
        size: le32(&raw[10..]) as u64,
        flags: raw[25],
        name: raw[33..name_end].to_vec(),
        system_use: raw.get(su_start..total).unwrap_or_default().to_vec(),
        date,
        interleaved: raw[26] != 0 || raw[27] != 0,
    })
}

pub(super) fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn plain_name(raw: &[u8]) -> String {
    let mut name = String::from_utf8_lossy(raw).into_owned();
    if let Some(at) = name.rfind(';') {
        name.truncate(at);
    }
    while name.ends_with('.') {
        name.pop();
    }
    name
}

fn joliet_name(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    let mut name = String::from_utf16_lossy(&units);
    if let Some(at) = name.rfind(';') {
        name.truncate(at);
    }
    name
}

/// The recording date: years since 1900, month, day, hour, minute, second
/// and the offset from GMT in 15-minute steps.
fn time(d: &[u8; 7]) -> Option<SystemTime> {
    if d[1] == 0 || d[2] == 0 {
        return None;
    }
    let days = days_from_civil(1900 + d[0] as i64, d[1] as i64, d[2] as i64);
    let secs = days * 86_400 + d[3] as i64 * 3600 + d[4] as i64 * 60 + d[5] as i64
        - (d[6] as i8) as i64 * 15 * 60;
    fsutil::from_epoch_secs(secs)
}

pub(super) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The bytes the SUSP entries of every record skip, from the root's "."
/// record's `SP` entry; `None` when the image has no SUSP and so no Rock
/// Ridge. On a CD-ROM XA disc, as `mkisofs -XA -R` writes, the entries come
/// after 14 bytes of XA attributes. Without an `SP`, a Rock Ridge `PX` there
/// shows where the entries start, as Linux takes it.
fn susp_skip(su: &[u8]) -> Option<usize> {
    let xa = if su.get(6..8) == Some(b"XA") { 14 } else { 0 };
    let su = su.get(xa..)?;
    if su.len() >= 7 && &su[..2] == b"SP" && su[4] == 0xBE && su[5] == 0xEF {
        return Some(su[6] as usize);
    }
    let mut at = 0;
    while at + 4 <= su.len() && su[at + 2] >= 4 {
        if &su[at..at + 2] == b"PX" {
            return Some(xa);
        }
        at += su[at + 2] as usize;
    }
    None
}

#[derive(Default)]
struct RockRidge {
    name: Option<String>,
    mode: Option<u32>,
    /// A link's target, empty when it can't be read.
    link: Option<Vec<u8>>,
    /// The target is the record's data, which stays in the image.
    link_in_data: bool,
    /// A folder moved elsewhere to keep the tree shallow (`CL`).
    child: Option<u64>,
    /// The moved folder itself, listed again where it was moved to (`RE`).
    relocated: bool,
    /// Why some of its fields can't be read, where that can matter.
    unread: Option<anyhow::Error>,
}

fn rock_ridge_fields(
    reader: &mut Reader,
    r: &Record,
    skip: usize,
    len: u64,
    metadata_end: &mut u64,
) -> Result<RockRidge> {
    let mut out = RockRidge::default();
    let mut name = Vec::new();
    let mut named = false;
    let mut link: Vec<u8> = Vec::new();
    let mut linked = false;
    let mut link_continues = false;
    // Whether more of the target follows the `SL` entries read so far, and
    // whether one of them is malformed.
    let mut more = true;
    let mut broken = false;
    // A field that runs past the end, with whatever follows it.
    let mut cut = false;
    let mut area = r.system_use.get(skip..).unwrap_or_default().to_vec();
    let mut hops = 0;
    loop {
        let mut next = None;
        let mut at = 0;
        while at + 4 <= area.len() {
            let n = area[at + 2] as usize;
            if n < 4 || at + n > area.len() {
                // Zeros are padding.
                cut |= area[at..].iter().any(|&b| b != 0);
                break;
            }
            let e = &area[at..at + n];
            match &e[..2] {
                b"NM" if n >= 5 => {
                    let flags = e[4];
                    if flags & 0x06 == 0 {
                        name.extend_from_slice(&e[5..]);
                        named = true;
                    }
                }
                b"PX" if n >= 12 => out.mode = Some(le32(&e[4..])),
                b"SL" if n >= 5 => {
                    linked = true;
                    more = e[4] & 0x01 != 0;
                    let mut c = 5;
                    while c + 2 <= n {
                        let flags = e[c];
                        let clen = e[c + 1] as usize;
                        let text = e.get(c + 2..c + 2 + clen).unwrap_or_else(|| {
                            broken = true;
                            &[]
                        });
                        if !link.is_empty() && !link_continues {
                            link.push(b'/');
                        }
                        more = e[4] & 0x01 != 0 || flags & 0x01 != 0;
                        match flags & 0x0E {
                            0x02 => link.extend_from_slice(b"."),
                            0x04 => link.extend_from_slice(b".."),
                            0x08 => link.clear(),
                            _ => link.extend_from_slice(text),
                        }
                        if flags & 0x08 != 0 {
                            link.push(b'/');
                            link_continues = true;
                        } else {
                            link_continues = flags & 0x01 != 0;
                        }
                        c += 2 + clen;
                    }
                }
                b"CL" if n >= 12 => out.child = Some(le32(&e[4..]) as u64 * SECTOR),
                b"RE" => out.relocated = true,
                b"CE" if n >= 28 => {
                    next = Some((
                        le32(&e[4..]) as u64 * SECTOR + le32(&e[12..]) as u64,
                        le32(&e[20..]) as u64,
                    ))
                }
                b"ST" => break,
                _ => {}
            }
            at += n;
        }
        let Some((ce, ce_len)) = next else { break };
        hops += 1;
        if hops > 32 || ce_len > SECTOR {
            out.unread = Some(damaged("a Rock Ridge continuation is malformed"));
            break;
        }
        area = match read_at(reader, ce, ce_len, len) {
            Ok(area) => area,
            // The drive failed, which says nothing about the image.
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            Err(e) => {
                out.unread = Some(e);
                break;
            }
        };
        *metadata_end = (*metadata_end).max(ce + ce_len);
    }
    if named {
        out.name = Some(String::from_utf8_lossy(&name).into_owned());
    }
    // `PX` says that a record is a link even where its target is lost.
    if linked {
        let lost = more || broken;
        out.link = Some(if lost { Vec::new() } else { link });
    } else if super::is_symlink_mode(out.mode) {
        // hdiutil writes no `SL`: the target is the record's data.
        out.link = Some(data_target(reader, r, len)?.unwrap_or_default());
        out.link_in_data = true;
    } else if cut && out.mode.is_none() && r.size == 0 && r.flags & DIR == 0 {
        // Nothing left tells an empty file from a link.
        out.unread = Some(damaged("a Rock Ridge field is malformed"));
    }
    out.mode = out.mode.map(|m| m & 0o7777);
    Ok(out)
}

/// The most bytes of data taken as a link's target, as Linux's `PATH_MAX`.
const MOST_LINK_BYTES: u64 = 4096;

/// The target a link without `SL` holds as its data, as `hdiutil makehybrid`
/// writes it; `None` when there is none that can be read.
fn data_target(reader: &mut Reader, r: &Record, len: u64) -> Result<Option<Vec<u8>>> {
    let whole = r.flags & (DIR | MULTI_EXTENT) == 0 && !r.interleaved;
    if !whole || r.size == 0 || r.size > MOST_LINK_BYTES {
        return Ok(None);
    }
    match read_at(reader, r.extent, r.size, len) {
        // Zeros are what a cut leaves, never a path.
        Ok(target) => Ok(Some(target).filter(|t| !t.contains(&0))),
        // The drive failed, which says nothing about the image.
        Err(e) if e.is::<std::io::Error>() => Err(e),
        Err(_) => Ok(None),
    }
}

impl Format for Iso {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(IsoWorker {
            fmt: self,
            reader: self.storage.reader(None),
        }))
    }

    fn stream(&self, unit: &Unit) -> Result<Option<Stream>> {
        let group = &self.groups[unit.key];
        if self.in_place.is_some() || group.members.len() != 1 {
            return Ok(None);
        }
        let f = &self.found[group.members[0]];
        match f.extents.as_slice() {
            [(at, n)] if f.kind == Kind::File && *at == unit.start => Ok(Some(Stream {
                data_start: *at,
                packed: *n,
                codec: Codec::Stored,
                crc: None,
            })),
            _ => Ok(None),
        }
    }

    fn refuses_in_place(&self) -> Option<String> {
        self.in_place.clone()
    }
}

struct IsoWorker<'a> {
    fmt: &'a Iso,
    reader: Reader,
}

impl Worker for IsoWorker<'_> {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        let group = &self.fmt.groups[unit.key];
        for (item, &i) in unit.items.iter().zip(&group.members) {
            let f = &self.fmt.found[i];
            if let Some(target) = &f.target {
                sink.item(item, &mut std::io::Cursor::new(target))?;
                continue;
            }
            if f.kind != Kind::File {
                sink.item(item, &mut std::io::empty())?;
                continue;
            }
            let mut parts = Extents {
                reader: &mut self.reader,
                left: f.extents.iter().copied().collect(),
                current: None,
                zeros: false,
            };
            sink.item(item, &mut parts)?;
        }
        Ok(())
    }
}

/// A file's extents read one after another.
struct Extents<'a> {
    reader: &'a mut Reader,
    left: VecDeque<(u64, u64)>,
    current: Option<u64>,
    zeros: bool,
}

impl Read for Extents<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.current {
                Some(0) | None => {
                    let Some((at, n)) = self.left.pop_front() else {
                        return Ok(0);
                    };
                    self.zeros = at == ZEROS;
                    if !self.zeros {
                        self.reader.seek(SeekFrom::Start(at))?;
                    }
                    self.current = Some(n);
                }
                Some(left) => {
                    let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                    if self.zeros {
                        buf[..want].fill(0);
                        self.current = Some(left - want as u64);
                        return Ok(want);
                    }
                    let got = self.reader.read(&mut buf[..want])?;
                    if got == 0 {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                    self.current = Some(left - got as u64);
                    return Ok(got);
                }
            }
        }
    }
}

/// Bytes to write over the image, each at its offset.
type Patches = Vec<(u64, Vec<u8>)>;

/// Whether the item's unit is where its data lies: a file, or a UDF link
/// whose target is a block of its own.
fn has_data(f: &Found) -> bool {
    matches!(f.kind, Kind::File | Kind::Symlink)
}

/// Where a file's recorded data starts, if it has any.
fn first_data(f: &Found) -> Option<u64> {
    f.extents
        .iter()
        .find(|e| e.1 > 0 && e.0 != ZEROS)
        .map(|e| e.0)
}

/// The patches that make the image at `keep` bytes whole again: every
/// folder rewritten without the records of files whose data lies at or
/// past `keep`, and each descriptor's volume size cut to `keep`. Folders
/// and files without data went with the lowest unit, so they stay listed
/// while anything is left. A UDF image also gets its closing anchor back,
/// appended past `keep`, since UDF readers look for one in the last sector.
pub fn rebuild(storage: &Storage, keep: u64) -> Result<(Vec<u8>, Patches)> {
    let len = storage.original_len();
    let mut reader = storage.reader(None);
    let scan = scan(&mut reader, len)?;
    let first_start = scan
        .found
        .iter()
        .filter(|f| has_data(f))
        .filter_map(first_data)
        .min();
    let gone = |r: &Record| -> bool {
        if r.flags & DIR != 0 || r.name == [0] || r.name == [1] {
            return false;
        }
        match (r.size > 0, first_start) {
            (true, _) => r.extent >= keep,
            (false, Some(first)) => first >= keep,
            (false, None) => false,
        }
    };
    let mut patches = Vec::new();
    let mut done = HashSet::new();
    for &(extent, size) in &scan.folders {
        if !done.insert(extent) {
            continue;
        }
        let size = size.next_multiple_of(SECTOR);
        for s in 0..size / SECTOR {
            let sector = read_at(&mut reader, extent + s * SECTOR, SECTOR, len)?;
            let mut out = Vec::with_capacity(SECTOR as usize);
            let mut at = 0;
            let mut changed = false;
            // A file in several extents goes as a whole: its records follow
            // each other and are all at or past `keep` together.
            while at < sector.len() && sector[at] != 0 {
                let n = sector[at] as usize;
                let raw = &sector[at..at + n];
                let r = record(raw).ok_or_else(|| damaged("a folder record is malformed"))?;
                if gone(&r) {
                    changed = true;
                } else {
                    out.extend_from_slice(raw);
                    // mkisofs gives an empty file or a link the sector the
                    // next file's data starts at. Once that is cut, bsdtar
                    // refuses the image for it, so it points nowhere.
                    if r.flags & DIR == 0 && r.size == 0 && r.extent >= keep {
                        let kept = out.len() - n;
                        out[kept + 2..kept + 10].fill(0);
                        changed = true;
                    }
                }
                at += n;
            }
            if changed {
                out.resize(SECTOR as usize, 0);
                patches.push((extent + s * SECTOR, out));
            }
        }
    }
    let mut out = HashSet::new();
    for f in &scan.found {
        let start = match first_data(f) {
            Some(at) if has_data(f) => Some(at),
            _ => first_start,
        };
        if let Some(fid) = f.fid
            && start.is_some_and(|s| s >= keep)
        {
            out.insert(fid);
        }
    }
    patches.extend(super::udf::without(
        &mut reader,
        len,
        &scan.udf_folders,
        &out,
        keep,
        &scan
            .found
            .iter()
            .flat_map(|f| f.extents.iter().copied())
            .collect::<Vec<_>>(),
    )?);
    let mut append = Vec::new();
    if scan.udf {
        append = super::udf::closing_anchor(&mut reader, len, keep / SECTOR)?;
        patches.extend(super::udf::partitions_ending_at(
            &mut reader,
            len,
            keep / SECTOR,
        )?);
    }
    let total = keep + append.len() as u64;
    let sectors = u32::try_from(total / SECTOR).context("the image is too large")?;
    for at in scan.descriptors {
        let mut both = sectors.to_le_bytes().to_vec();
        both.extend(sectors.to_be_bytes());
        patches.push((at + 80, both));
    }
    Ok((append, patches))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_turn_into_times() {
        let t = time(&[124, 3, 1, 12, 0, 0, 0]).unwrap();
        let secs = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_709_294_400);
        assert!(time(&[0; 7]).is_none());
    }

    #[test]
    fn plain_and_joliet_names_drop_their_version() {
        assert_eq!(plain_name(b"README.TXT;1"), "README.TXT");
        assert_eq!(plain_name(b"NOEXT.;1"), "NOEXT");
        let j: Vec<u8> = "caf\u{e9}.txt;1"
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        assert_eq!(joliet_name(&j), "caf\u{e9}.txt");
    }

    fn both32(v: u32) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&v.to_le_bytes());
        b[4..].copy_from_slice(&v.to_be_bytes());
        b
    }

    fn dir_record(extent: u32, size: u32, flags: u8, name: &[u8], su: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; 33];
        r.extend_from_slice(name);
        if name.len().is_multiple_of(2) {
            r.push(0);
        }
        r.extend_from_slice(su);
        if !r.len().is_multiple_of(2) {
            r.push(0);
        }
        r[0] = r.len() as u8;
        r[2..10].copy_from_slice(&both32(extent));
        r[10..18].copy_from_slice(&both32(size));
        r[18..25].copy_from_slice(&[124, 3, 1, 12, 0, 0, 0]);
        r[25] = flags;
        r[32] = name.len() as u8;
        r
    }

    fn two_tree_iso(
        primary: &[(&str, u32, &[u8], Vec<u8>)],
        joliet: &[(&str, u32, &[u8])],
        rock_ridge: bool,
    ) -> Vec<u8> {
        let sec = SECTOR as usize;
        let mut img = vec![0u8; 26 * sec];
        let desc = |kind: u8, root: u32, is_joliet: bool| {
            let mut s = vec![0u8; sec];
            s[0] = kind;
            s[1..6].copy_from_slice(b"CD001");
            s[6] = 1;
            if kind != 255 {
                s[80..88].copy_from_slice(&both32(26));
                if is_joliet {
                    s[88..91].copy_from_slice(b"%/E");
                }
                s[128..130].copy_from_slice(&(SECTOR as u16).to_le_bytes());
                s[130..132].copy_from_slice(&(SECTOR as u16).to_be_bytes());
                let r = dir_record(root, SECTOR as u32, DIR, &[0], &[]);
                s[156..156 + r.len()].copy_from_slice(&r);
            }
            s
        };
        img[16 * sec..17 * sec].copy_from_slice(&desc(1, 20, false));
        img[17 * sec..18 * sec].copy_from_slice(&desc(2, 21, true));
        img[18 * sec..19 * sec].copy_from_slice(&desc(255, 0, false));

        let dot_su: &[u8] = if rock_ridge {
            &[b'S', b'P', 7, 1, 0xBE, 0xEF, 0]
        } else {
            &[]
        };
        let mut pd = [
            dir_record(20, SECTOR as u32, DIR, &[0], dot_su),
            dir_record(20, SECTOR as u32, DIR, &[1], &[]),
        ]
        .concat();
        for &(name, sector, data, ref su) in primary {
            pd.extend(dir_record(
                sector,
                data.len() as u32,
                0,
                name.as_bytes(),
                su,
            ));
            let at = sector as usize * sec;
            img[at..at + data.len()].copy_from_slice(data);
        }
        img[20 * sec..20 * sec + pd.len()].copy_from_slice(&pd);

        let mut jd = [
            dir_record(21, SECTOR as u32, DIR, &[0], &[]),
            dir_record(21, SECTOR as u32, DIR, &[1], &[]),
        ]
        .concat();
        for &(name, sector, data) in joliet {
            let enc: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
            jd.extend(dir_record(sector, data.len() as u32, 0, &enc, &[]));
            let at = sector as usize * sec;
            img[at..at + data.len()].copy_from_slice(data);
        }
        img[21 * sec..21 * sec + jd.len()].copy_from_slice(&jd);
        img
    }

    fn rr_nm(name: &str) -> Vec<u8> {
        let mut su = vec![b'N', b'M', (5 + name.len()) as u8, 1, 0];
        su.extend_from_slice(name.as_bytes());
        su
    }

    fn open_iso(bytes: &[u8]) -> Result<(Opened, PathBuf, tempfile::TempDir)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.iso");
        std::fs::write(&path, bytes)?;
        let storage = Arc::new(Storage::open(&path, false)?);
        let opened = open(&storage, None)?;
        Ok((opened, path, dir))
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_in_a_rock_ridge_name_is_part_of_it() -> Result<()> {
        let name = r"a\x2db.mount";
        let iso = two_tree_iso(&[("A.TXT;1", 23, b"unit", rr_nm(name))], &[], true);
        let (opened, _path, _dir) = open_iso(&iso)?;
        assert_eq!(opened.units[0].items[0].path, Path::new(name));
        Ok(())
    }

    #[test]
    fn rock_ridge_is_found_behind_xa_attributes_and_without_its_marker() {
        let sp = |skip: u8| [b"SP\x07\x01\xBE\xEF", &[skip][..]].concat();
        let px = [&b"PX\x24\x01"[..], &[0; 32]].concat();
        let xa = b"\0\0\0\0\x8D\x55XA\0\0\0\0\0\0".to_vec();
        for (what, su, want) in [
            ("a marker", sp(0), Some(0)),
            ("one that skips", sp(3), Some(3)),
            ("one behind XA", [xa.clone(), sp(14)].concat(), Some(14)),
            ("no marker", px.clone(), Some(0)),
            ("none behind XA", [xa.clone(), px].concat(), Some(14)),
            ("XA alone", xa, None),
            ("other fields", b"RR\x05\x01\x89".to_vec(), None),
            ("nothing", Vec::new(), None),
        ] {
            assert_eq!(susp_skip(&su), want, "{what}");
        }
    }

    /// Its `PX` says the record is a link. It came out as an empty file.
    #[test]
    fn a_rock_ridge_link_without_its_target_is_refused() -> Result<()> {
        let mut px = [&b"PX\x24\x01"[..], &[0; 32]].concat();
        px[4..12].copy_from_slice(&both32(0o120777));
        let sl = |flags: u8, part: u8, name: &str| -> Vec<u8> {
            let n = name.len() as u8;
            [b"SL", &[7 + n, 1, flags, part, n][..], name.as_bytes()].concat()
        };
        let image = |target: &[u8]| {
            let su = [rr_nm("link"), px.clone(), target.to_vec()].concat();
            let file = ("A.TXT;1", 23, &b"data"[..], rr_nm("a.txt"));
            two_tree_iso(&[file, ("LINK.;1", 24, b"", su)], &[], true)
        };
        let mut long = sl(0, 0, "a.txt");
        long[2] = 200;
        for (what, target) in [
            ("no target", Vec::new()),
            ("a field past the record", long),
            ("a field that goes on", sl(1, 0, "a")),
            ("a name that goes on", sl(0, 1, "a")),
        ] {
            let e = open_iso(&image(&target)).err().expect(what);
            assert!(
                format!("{e:#}").contains("'link' is a link"),
                "{what}: {e:#}"
            );
        }
        for (target, want) in [
            (sl(0, 0, "a.txt"), "a.txt"),
            ([sl(1, 1, "a."), sl(0, 0, "txt")].concat(), "a.txt"),
            (sl(0, 8, ""), "/"),
        ] {
            let (opened, _path, _dir) = open_iso(&image(&target))?;
            let link = opened.units[0]
                .items
                .iter()
                .find(|i| i.kind == Kind::Symlink);
            assert_eq!(link.expect(want).size, want.len() as u64, "{want}");
        }
        Ok(())
    }

    /// `hdiutil makehybrid` writes a link's `PX` but no `SL`, and its target
    /// as the record's data.
    #[test]
    fn a_rock_ridge_link_held_as_data_is_made() -> Result<()> {
        let mut px = [&b"PX\x24\x01"[..], &[0; 32]].concat();
        px[4..12].copy_from_slice(&both32(0o120777));
        let image = |target: &[u8]| {
            let su = [rr_nm("link"), px.clone()].concat();
            let file = ("A.TXT;1", 23, &b"data"[..], rr_nm("a.txt"));
            two_tree_iso(&[file, ("LINK.;1", 24, target, su)], &[], true)
        };
        let (opened, _path, _dir) = open_iso(&image(b"a.txt"))?;
        let items = opened.units.iter().flat_map(|u| &u.items);
        let link = items.clone().find(|i| i.kind == Kind::Symlink);
        assert_eq!(link.expect("the link").size, 5);
        // What a cut leaves is no target.
        let e = open_iso(&image(b"a\0txt")).err().expect("zeros");
        assert!(format!("{e:#}").contains("'link' is a link"), "{e:#}");
        Ok(())
    }

    /// Found by the iso fuzz target. One record without `NM` makes the image
    /// take its Joliet names, which have no link. Once restore took that
    /// record out with its file, the image took its Rock Ridge names again
    /// and listed the link.
    #[test]
    fn rock_ridge_names_on_only_some_records_are_refused_in_place() -> Result<()> {
        let link = [rr_nm("link"), b"SL\x0c\x01\x00\x00\x05a.txt".to_vec()].concat();
        let image = |b_named: bool| {
            let b = if b_named { rr_nm("b.txt") } else { Vec::new() };
            two_tree_iso(
                &[
                    ("A.TXT;1", 23, b"first", rr_nm("a.txt")),
                    ("B.TXT;1", 24, b"second", b),
                    ("LINK.;1", 0, b"", link.clone()),
                ],
                &[("a.txt", 23, b"first"), ("b.txt", 24, b"second")],
                true,
            )
        };

        let (opened, path, _dir) = open_iso(&image(false))?;
        let why = opened.format.refuses_in_place().expect("mixed names");
        assert!(why.contains("only some"), "{why}");
        let names = |o: &Opened| -> Vec<PathBuf> {
            let mut n: Vec<_> = o
                .units
                .iter()
                .flat_map(|u| &u.items)
                .map(|i| i.path.clone())
                .collect();
            n.sort();
            n
        };
        assert_eq!(names(&opened), [Path::new("a.txt"), Path::new("b.txt")]);
        // What a restore at B's data would have left lists the link.
        let keep = 24 * SECTOR;
        let (append, patches) = rebuild(&Storage::open(&path, false)?, keep)?;
        let mut cut = std::fs::read(&path)?[..keep as usize].to_vec();
        for (at, patch) in patches {
            cut[at as usize..at as usize + patch.len()].copy_from_slice(&patch);
        }
        cut.extend_from_slice(&append);
        let (restored, _path, _dir) = open_iso(&cut)?;
        assert_eq!(names(&restored), [Path::new("a.txt"), Path::new("link")]);

        let (opened, _path, _dir) = open_iso(&image(true))?;
        assert_eq!(opened.format.refuses_in_place(), None);
        Ok(())
    }

    /// A Rock Ridge link whose record also gives it B's data goes with the
    /// lowest unit, but restore drops records by the data they give, so a
    /// cut at B's data took the link out of the image too.
    #[test]
    fn a_rock_ridge_link_that_points_at_file_data_is_refused_in_place() -> Result<()> {
        let link = [rr_nm("link"), b"SL\x0c\x01\x00\x00\x05a.txt".to_vec()].concat();
        let image = |link_data: &'static [u8]| {
            two_tree_iso(
                &[
                    ("A.TXT;1", 23, b"first", rr_nm("a.txt")),
                    ("B.TXT;1", 24, b"second", rr_nm("b.txt")),
                    ("LINK.;1", 24, link_data, link.clone()),
                ],
                &[],
                true,
            )
        };

        let (opened, path, _dir) = open_iso(&image(b"second"))?;
        let why = opened.format.refuses_in_place().expect("link with data");
        assert!(why.contains("points at file data"), "{why}");
        let first = opened.units.iter().map(|u| u.start).min();
        let lowest = opened.units.iter().find(|u| Some(u.start) == first);
        assert!(
            lowest.is_some_and(|u| u.items.iter().any(|i| i.path == Path::new("link"))),
            "the link goes with the lowest unit"
        );
        // What a restore at B's data would have left has no link.
        let keep = 24 * SECTOR;
        let (append, patches) = rebuild(&Storage::open(&path, false)?, keep)?;
        let mut cut = std::fs::read(&path)?[..keep as usize].to_vec();
        for (at, patch) in patches {
            cut[at as usize..at as usize + patch.len()].copy_from_slice(&patch);
        }
        cut.extend_from_slice(&append);
        let (restored, _path, _dir) = open_iso(&cut)?;
        let names: Vec<_> = restored
            .units
            .iter()
            .flat_map(|u| &u.items)
            .map(|i| i.path.clone())
            .collect();
        assert_eq!(names, [Path::new("a.txt")]);

        let (opened, _path, _dir) = open_iso(&image(b""))?;
        assert_eq!(opened.format.refuses_in_place(), None);
        Ok(())
    }

    #[test]
    fn file_only_in_secondary_tree_is_refused_in_place() -> Result<()> {
        let cases = [
            two_tree_iso(
                &[
                    ("A.TXT;1", 23, b"shared", Vec::new()),
                    ("ONLY.TXT;1", 24, b"hidden", Vec::new()),
                ],
                &[("a.txt;1", 23, b"shared")],
                false,
            ),
            two_tree_iso(
                &[("A.TXT;1", 23, b"shared", rr_nm("a.txt"))],
                &[("a.txt;1", 23, b"shared"), ("only.txt;1", 24, b"hidden")],
                true,
            ),
            // Non-UDF image with an unlisted file sitting before the first named file.
            two_tree_iso(
                &[("A.TXT;1", 24, b"shared", rr_nm("a.txt"))],
                &[("hidden.txt;1", 23, b"note"), ("a.txt;1", 24, b"shared")],
                true,
            ),
            two_tree_iso(&[], &[("hidden.txt;1", 23, b"secret")], true),
            two_tree_iso(
                &[("EMPTY.TXT;1", 23, b"", rr_nm("empty.txt"))],
                &[("hidden.txt;1", 24, b"secret")],
                true,
            ),
        ];
        for bytes in cases {
            let (opened, _path, _dir) = open_iso(&bytes)?;
            let why = opened
                .format
                .refuses_in_place()
                .expect("unlisted tree file must be refused in place");
            assert!(why.contains("names list"), "{why}");
        }
        Ok(())
    }

    fn extra_tree_iso(joliet: bool, sector: u32) -> Vec<u8> {
        let mut iso = two_tree_iso(&[], &[("a.txt;1", 23, b"data")], false);
        let sec = SECTOR as usize;
        // Move the terminator one sector along and insert a third tree.
        iso.copy_within(17 * sec..19 * sec, 18 * sec);
        if !joliet {
            iso[18 * sec + 88..18 * sec + 91].fill(0);
        }
        let root = dir_record(22, sec as u32, DIR, &[0], &[]);
        iso[18 * sec + 156..18 * sec + 190].copy_from_slice(&root);
        let name = if joliet {
            "other;1"
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect()
        } else {
            b"OTHER;1".to_vec()
        };
        let mut dir = root;
        dir.extend(dir_record(22, sec as u32, DIR, &[1], &[]));
        dir.extend(dir_record(sector, 4, 0, &name, &[]));
        iso[22 * sec..22 * sec + dir.len()].copy_from_slice(&dir);
        if sector == 24 {
            iso[24 * sec..24 * sec + 4].copy_from_slice(b"more");
        }
        iso
    }

    fn assert_unlisted(iso: &[u8]) -> Result<()> {
        let (opened, path, _dir) = open_iso(iso)?;
        let why = opened.format.refuses_in_place().expect("unlisted file");
        assert!(why.contains("names list"), "{why}");
        assert_eq!(std::fs::read(path)?, iso);
        Ok(())
    }

    #[test]
    fn extra_joliet_tree_with_unlisted_data_is_refused() -> Result<()> {
        assert_unlisted(&extra_tree_iso(true, 24))
    }

    #[test]
    fn non_joliet_supplementary_tree_with_unlisted_data_is_refused() -> Result<()> {
        assert_unlisted(&extra_tree_iso(false, 24))
    }

    #[test]
    fn extra_primary_tree_with_unlisted_data_is_refused() -> Result<()> {
        let mut iso = extra_tree_iso(false, 24);
        iso[18 * SECTOR as usize] = 1;
        assert_unlisted(&iso)
    }

    #[test]
    fn a_supplementary_tree_can_share_the_listed_data() -> Result<()> {
        let (opened, _path, _dir) = open_iso(&extra_tree_iso(false, 23))?;
        assert_eq!(opened.format.refuses_in_place(), None);
        Ok(())
    }

    #[test]
    fn duplicate_descriptors_share_a_walk_but_are_all_restored() -> Result<()> {
        let mut iso = two_tree_iso(&[], &[("a.txt;1", 23, b"data")], false);
        let sec = SECTOR as usize;
        iso.copy_within(17 * sec..19 * sec, 18 * sec);
        let (opened, path, _dir) = open_iso(&iso)?;
        assert_eq!(opened.format.refuses_in_place(), None);
        let storage = Arc::new(Storage::open(&path, false)?);
        let scanned = scan(&mut storage.reader(None), iso.len() as u64)?;
        assert_eq!(scanned.descriptors, [16 * SECTOR, 17 * SECTOR, 18 * SECTOR]);
        assert_eq!(scanned.folders.len(), 2);
        assert!(scanned.other_extents.is_empty());
        Ok(())
    }

    #[test]
    fn shared_extents_and_udf_readme_below_first_are_allowed() -> Result<()> {
        let shared = two_tree_iso(
            &[("A.TXT;1", 23, b"shared", rr_nm("a.txt"))],
            &[("a.txt;1", 23, b"shared")],
            true,
        );
        let (opened, _path, _dir) = open_iso(&shared)?;
        assert_eq!(opened.format.refuses_in_place(), None);
        Ok(())
    }

    #[test]
    fn two_trees_can_list_the_same_udf_note() {
        let note = (50, UDF_NOTE_EXEMPT_BYTES);
        assert!(!has_unlisted_tree_extent(&[note, note], &[], Some(100_000)));
        assert!(has_unlisted_tree_extent(
            &[note, (10_000, 1)],
            &[],
            Some(100_000)
        ));
    }

    #[test]
    fn unlisted_tree_extent_merges_and_checks_bounds() {
        let file = |at, n| Found {
            path: PathBuf::from("f"),
            kind: Kind::File,
            extents: vec![(at, n)],
            size: n,
            mode: None,
            mtime: None,
            target: None,
            fid: None,
        };
        let found = [file(100_000, 50), file(100_050, 50)];
        assert!(!has_unlisted_tree_extent(&[(100_020, 60)], &found, None));
        assert!(has_unlisted_tree_extent(&[(50, 10)], &found, None));
        assert!(!has_unlisted_tree_extent(
            &[(50, 133)],
            &found,
            Some(100_000)
        ));
        assert!(has_unlisted_tree_extent(
            &[(50, UDF_NOTE_EXEMPT_BYTES + 1)],
            &found,
            Some(100_000)
        ));
        assert!(has_unlisted_tree_extent(
            &[(100_080, 40)],
            &found,
            Some(100_000)
        ));
        assert!(has_unlisted_tree_extent(
            &[(u64::MAX - 5, 10)],
            &found,
            Some(100_000)
        ));
    }

    fn extent_entry(kind: Kind, extents: Vec<(u64, u64)>) -> Found {
        Found {
            path: PathBuf::new(),
            size: 1,
            mode: None,
            mtime: None,
            target: (kind == Kind::Symlink).then(|| b"x".to_vec()),
            kind,
            extents,
            fid: None,
        }
    }

    #[test]
    fn only_recorded_bytes_shared_by_different_entries_count() {
        let entries = [
            extent_entry(Kind::File, vec![(10, 10), (12, 4)]),
            extent_entry(Kind::File, vec![(20, 100)]),
            extent_entry(Kind::File, vec![(22, 2), (50, 1)]),
            extent_entry(Kind::File, vec![(119, 2)]),
            extent_entry(Kind::File, vec![(ZEROS, 1), (15, 0), (12, u64::MAX)]),
        ];
        assert_eq!(
            overlapping_entries(&entries),
            [false, true, true, true, false]
        );

        let mut found = [
            extent_entry(Kind::File, vec![(10, 5)]),
            extent_entry(Kind::File, vec![(14, 1)]),
        ];
        let links = [extent_entry(Kind::Symlink, vec![(10, 5)])];
        assert!(!take_links_and_modes_by_extent(&mut found, &links));
        assert_eq!(found[0].kind, Kind::File);
    }

    #[test]
    fn many_disjoint_rock_ridge_links_carry_over_by_extent() {
        let mut found: Vec<_> = (0..20_000)
            .map(|i| extent_entry(Kind::File, vec![(i, 1)]))
            .collect();
        let links: Vec<_> = (0..20_000)
            .rev()
            .map(|i| extent_entry(Kind::Symlink, vec![(i, 1)]))
            .collect();
        assert!(take_links_and_modes_by_extent(&mut found, &links));
        assert!(found.iter().all(|f| f.kind == Kind::Symlink));
    }

    #[test]
    fn rock_ridge_links_and_modes_carry_over_to_joliet_by_extent() {
        let mut joliet = vec![
            Found {
                path: PathBuf::from("game/pak.bin"),
                kind: Kind::File,
                extents: vec![(40_960, 128)],
                size: 128,
                mode: None,
                mtime: None,
                target: None,
                fid: None,
            },
            Found {
                path: PathBuf::from("game/latest"),
                kind: Kind::File,
                extents: vec![(43_008, 7)],
                size: 7,
                mode: None,
                mtime: None,
                target: None,
                fid: None,
            },
        ];
        let rock_ridge = vec![
            Found {
                path: PathBuf::from("GAME/PAK.BIN"),
                kind: Kind::File,
                extents: vec![(40_960, 128)],
                size: 128,
                mode: Some(0o755),
                mtime: None,
                target: None,
                fid: None,
            },
            Found {
                path: PathBuf::from("GAME/LATEST"),
                kind: Kind::Symlink,
                extents: vec![(43_008, 7)],
                size: 7,
                mode: Some(0o777),
                mtime: None,
                target: Some(b"pak.bin".to_vec()),
                fid: None,
            },
        ];
        assert!(take_links_and_modes_by_extent(&mut joliet, &rock_ridge));
        assert_eq!(joliet[0].mode, Some(0o755));
        assert_eq!(joliet[1].kind, Kind::Symlink);
        assert_eq!(joliet[1].target.as_deref(), Some(&b"pak.bin"[..]));
        assert_eq!(joliet[1].extents, vec![(43_008, 7)]);
        assert!(!has_unlisted_tree_extent(
            &[(40_960, 128), (43_008, 7)],
            &joliet,
            None
        ));

        let unplaced = [Found {
            path: PathBuf::from("GAME/SL_LINK"),
            kind: Kind::Symlink,
            extents: Vec::new(),
            size: 7,
            mode: Some(0o777),
            mtime: None,
            target: Some(b"pak.bin".to_vec()),
            fid: None,
        }];
        assert!(!take_links_and_modes_by_extent(&mut joliet, &unplaced));

        let mut shared = vec![Found {
            path: PathBuf::from("game/shared"),
            kind: Kind::File,
            extents: vec![(45_056, 7)],
            size: 7,
            mode: None,
            mtime: None,
            target: None,
            fid: None,
        }];
        let dup_rr = [
            Found {
                path: PathBuf::from("GAME/FILE"),
                kind: Kind::File,
                extents: vec![(45_056, 7)],
                size: 7,
                mode: Some(0o644),
                mtime: None,
                target: None,
                fid: None,
            },
            Found {
                path: PathBuf::from("GAME/LINK"),
                kind: Kind::Symlink,
                extents: vec![(45_056, 7)],
                size: 7,
                mode: Some(0o777),
                mtime: None,
                target: Some(b"pak.bin".to_vec()),
                fid: None,
            },
        ];
        assert!(!take_links_and_modes_by_extent(&mut shared, &dup_rr));
        assert_eq!(shared[0].kind, Kind::File);
        assert_eq!(shared[0].mode, None);

        // Overlapping symlink and file extents (prefix or multi-extent) skip carry-over.
        for file_extents in [vec![(51_200, 6)], vec![(51_200, 7), (53_248, 7)]] {
            let mut j = vec![Found {
                path: PathBuf::from("game/private"),
                kind: Kind::File,
                extents: vec![(51_200, 7)],
                size: 7,
                mode: None,
                mtime: None,
                target: None,
                fid: None,
            }];
            let rr = [
                Found {
                    path: PathBuf::from("GAME/LINK"),
                    kind: Kind::Symlink,
                    extents: vec![(51_200, 7)],
                    size: 7,
                    mode: Some(0o777),
                    mtime: None,
                    target: Some(b"pak.bin".to_vec()),
                    fid: None,
                },
                Found {
                    path: PathBuf::from("GAME/PRIV"),
                    kind: Kind::File,
                    extents: file_extents,
                    size: 6,
                    mode: Some(0o600),
                    mtime: None,
                    target: None,
                    fid: None,
                },
            ];
            assert!(!take_links_and_modes_by_extent(&mut j, &rr));
            assert_eq!(j[0].kind, Kind::File);
        }

        // Hard-linked regular files sharing the same PX mode keep that mode.
        let mut hardlinks = vec![
            Found {
                path: PathBuf::from("a"),
                kind: Kind::File,
                extents: vec![(61_440, 16)],
                size: 16,
                mode: None,
                mtime: None,
                target: None,
                fid: None,
            },
            Found {
                path: PathBuf::from("b"),
                kind: Kind::File,
                extents: vec![(61_440, 16)],
                size: 16,
                mode: None,
                mtime: None,
                target: None,
                fid: None,
            },
        ];
        let rr_hardlinks = [
            Found {
                path: PathBuf::from("A"),
                kind: Kind::File,
                extents: vec![(61_440, 16)],
                size: 16,
                mode: Some(0o600),
                mtime: None,
                target: None,
                fid: None,
            },
            Found {
                path: PathBuf::from("B"),
                kind: Kind::File,
                extents: vec![(61_440, 16)],
                size: 16,
                mode: Some(0o600),
                mtime: None,
                target: None,
                fid: None,
            },
        ];
        assert!(take_links_and_modes_by_extent(
            &mut hardlinks,
            &rr_hardlinks
        ));
        assert_eq!(hardlinks[0].mode, Some(0o600));
        assert_eq!(hardlinks[1].mode, Some(0o600));
    }
}
