//! UDF, the file system of Windows and Blu-ray images, read for the units
//! `iso.rs` cuts. An anchor at sector 256 points at the volume descriptors,
//! which say where each partition starts and where the file set lies; from
//! there every folder is a file of identifier records, each pointing at a
//! file entry that lists the extents of its data.
//!
//! Physical and sparable partitions map blocks straight onto the image; a
//! UDF 2.50 metadata partition maps them through its metadata file. Virtual
//! partitions, written on CD-R a session at a time, are refused.
//!
//! Restore marks the identifier records of files already extracted deleted,
//! as an editor deleting them would, and corrects their checksums.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Result, bail};

use super::Kind;
use super::iso::{Found, SECTOR, ZEROS, damaged, days_from_civil, le32, read_at};
use super::storage::Reader;
use crate::fsutil;

const ANCHOR: u64 = 256;
const MOST_DEPTH: usize = 64;
const MOST_ENTRIES: usize = 4_000_000;
const MOST_EXTENTS: usize = 1_000_000;
/// For all files together, so a damaged image can't take all memory.
const MOST_ALL_EXTENTS: usize = 4_000_000;

/// A file identifier record as it lies in the image, for restore to mark it
/// deleted: its bytes and where each of them is.
#[derive(Clone, Debug)]
pub(crate) struct Fid {
    bytes: Vec<u8>,
    at: Vec<u64>,
    /// The folder's file entry, when the record lies inside it: its CRC
    /// covers the record, so it needs [`reseal`] once records change.
    pub(crate) entry: Option<u64>,
}

impl Fid {
    /// The bytes that change when the record is marked deleted: the
    /// characteristics, the body's CRC and the tag's checksum.
    pub(crate) fn deleted(&self) -> Vec<(u64, Vec<u8>)> {
        let mut b = self.bytes.clone();
        b[18] |= 0x04;
        let crc_len = u16::from_le_bytes([b[10], b[11]]) as usize;
        let body = &b[16..(16 + crc_len).min(b.len())];
        let crc = crc_itu(body).to_le_bytes();
        b[8] = crc[0];
        b[9] = crc[1];
        b[4] = tag_checksum(&b);
        [4, 8, 9, 18]
            .into_iter()
            .map(|i| (self.at[i], vec![b[i]]))
            .collect()
    }
}

/// The CRC and checksum of the file entry at `at` once `patches` are
/// written over it.
pub(crate) fn reseal(
    reader: &mut Reader,
    len: u64,
    at: u64,
    patches: &[(u64, Vec<u8>)],
) -> Result<Vec<(u64, Vec<u8>)>> {
    let mut d = read_at(reader, at, SECTOR, len)?;
    for (p, bytes) in patches {
        for (i, &b) in bytes.iter().enumerate() {
            if let Some(o) = (p + i as u64).checked_sub(at).filter(|&o| o < SECTOR) {
                d[o as usize] = b;
            }
        }
    }
    let crc_len = le16(&d[10..]) as usize;
    let crc = crc_itu(&d[16..(16 + crc_len).min(d.len())]).to_le_bytes();
    d[8] = crc[0];
    d[9] = crc[1];
    let sum = tag_checksum(&d);
    Ok(vec![(at + 8, crc.to_vec()), (at + 4, vec![sum])])
}

fn tag_checksum(tag: &[u8]) -> u8 {
    tag[..16]
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 4)
        .fold(0u8, |s, (_, &b)| s.wrapping_add(b))
}

/// CRC-ITU-T, x^16 + x^12 + x^5 + 1 from zero, as ECMA-167 7.2.6 asks.
fn crc_itu(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap_or_default())
}

/// How a partition's blocks map onto the image.
enum Space {
    /// Block `n` is at this byte offset plus `n` sectors.
    Physical(u64),
    /// Through a metadata file: logical start, image offset and length.
    Mapped(Vec<(u64, u64, u64)>),
}

struct Volume {
    spaces: Vec<Space>,
}

impl Volume {
    /// Where block `block` of partition `part` lies, `n` bytes of it.
    fn place(&self, part: u16, block: u32, n: u64) -> Result<u64> {
        let logical = block as u64 * SECTOR;
        match self.spaces.get(part as usize) {
            Some(Space::Physical(start)) => Ok(start + logical),
            Some(Space::Mapped(map)) => map
                .iter()
                .find(|&&(l, _, len)| logical >= l && logical + n <= l + len)
                .map(|&(l, at, _)| at + logical - l)
                .ok_or_else(|| damaged("a block lies outside its metadata partition")),
            None => Err(damaged("a partition it names does not exist")),
        }
    }
}

fn tag_id(b: &[u8]) -> u16 {
    le16(b)
}

pub(crate) fn scan(
    reader: &mut Reader,
    len: u64,
    metadata_end: &mut u64,
    budget: &mut u64,
) -> Result<Vec<Found>> {
    let anchor = read_at(reader, ANCHOR * SECTOR, SECTOR, len)?;
    if tag_id(&anchor) != 2 {
        bail!(damaged("its UDF anchor is missing"));
    }
    // A partition may start below it; a cut must not reach it while
    // anything is left, or a resumed run could not find the files.
    *metadata_end = (*metadata_end).max((ANCHOR + 1) * SECTOR);
    let (vds_len, vds_at) = (le32(&anchor[16..]) as u64, le32(&anchor[20..]) as u64);
    let mut partitions: Vec<(u16, u64)> = Vec::new();
    let mut lvd = None;
    for n in 0..(vds_len / SECTOR).min(64) {
        let at = (vds_at + n) * SECTOR;
        let d = read_at(reader, at, SECTOR, len)?;
        *metadata_end = (*metadata_end).max(at + SECTOR);
        match tag_id(&d) {
            5 => partitions.push((le16(&d[22..]), le32(&d[188..]) as u64 * SECTOR)),
            6 if lvd.is_none() => lvd = Some(d),
            8 => break,
            _ => {}
        }
    }
    let lvd = lvd.ok_or_else(|| damaged("it has no UDF logical volume"))?;
    if le32(&lvd[212..]) as u64 != SECTOR {
        bail!(damaged("its UDF blocks are not 2048 bytes"));
    }
    let start_of = |number: u16| {
        partitions
            .iter()
            .find(|p| p.0 == number)
            .map(|p| p.1)
            .ok_or_else(|| damaged("a UDF partition map names a missing partition"))
    };
    let maps = le32(&lvd[268..]) as usize;
    let mut spaces = Vec::new();
    let mut metadata_maps = Vec::new();
    let mut at = 440;
    for _ in 0..maps.min(16) {
        let (kind, n) = (
            lvd.get(at).copied(),
            lvd.get(at + 1).copied().unwrap_or(0) as usize,
        );
        let map = lvd
            .get(at..at + n)
            .filter(|_| n >= 6)
            .ok_or_else(|| damaged("a UDF partition map is malformed"))?;
        match kind {
            Some(1) => spaces.push(Space::Physical(start_of(le16(&map[4..]))?)),
            Some(2) if n >= 64 => {
                let id = &map[5..28];
                if id.starts_with(b"*UDF Sparable Partition") {
                    spaces.push(Space::Physical(start_of(le16(&map[38..]))?));
                } else if id.starts_with(b"*UDF Metadata Partition") {
                    metadata_maps.push((spaces.len(), le16(&map[38..]), le32(&map[40..])));
                    spaces.push(Space::Mapped(Vec::new()));
                } else {
                    bail!(
                        "this disc image's UDF partition is written a session at a time, which \
                         HatchZip can't read yet. Nothing was modified; 7-Zip can extract it"
                    );
                }
            }
            _ => bail!(damaged("a UDF partition map is malformed")),
        }
        at += n;
    }
    let mut volume = Volume { spaces };
    // A metadata partition's blocks are the data of its metadata file, a
    // file entry in the partition under it.
    for (index, number, file_at) in metadata_maps {
        // A space of its own past the maps, which no record names.
        let under = volume.spaces.len() as u16;
        volume.spaces.push(Space::Physical(start_of(number)?));
        let entry = Entry::read(reader, &volume, under, file_at, len, metadata_end)?;
        let mut map = Vec::new();
        let mut logical = 0;
        for &(at, n) in &entry.extents {
            if at != ZEROS {
                map.push((logical, at, n));
                *metadata_end = (*metadata_end).max(at + n);
            }
            logical += n;
        }
        volume.spaces[index] = Space::Mapped(map);
    }

    let (fsd_block, fsd_part) = (le32(&lvd[252..]), le16(&lvd[256..]));
    let fsd_at = volume.place(fsd_part, fsd_block, SECTOR)?;
    let fsd = read_at(reader, fsd_at, SECTOR, len)?;
    *metadata_end = (*metadata_end).max(fsd_at + SECTOR);
    if tag_id(&fsd) != 256 {
        bail!(damaged("its UDF file set is missing"));
    }
    let (root_block, root_part) = (le32(&fsd[404..]), le16(&fsd[408..]));
    let mut found = Vec::new();
    let mut all_extents = 0;
    let mut seen = HashSet::new();
    let mut stack = vec![(root_part, root_block, PathBuf::new(), 0usize)];
    while let Some((part, block, prefix, depth)) = stack.pop() {
        if depth > MOST_DEPTH {
            bail!(damaged("its folders nest too deep"));
        }
        if !seen.insert((part, block)) {
            continue;
        }
        let dir = Entry::read(reader, &volume, part, block, len, metadata_end)?;
        let (data, map) = dir.data(reader, len, budget)?;
        for &(at, n) in &dir.extents {
            if at != ZEROS {
                *metadata_end = (*metadata_end).max(at + n);
            }
        }
        let mut off = 0usize;
        while off + 38 <= data.len() {
            if tag_id(&data[off..]) != 257 {
                bail!(damaged("a UDF folder record is malformed"));
            }
            let chars = data[off + 18];
            let fi_len = data[off + 19] as usize;
            let iu_len = le16(&data[off + 36..]) as usize;
            let total = (38 + iu_len + fi_len).next_multiple_of(4);
            let rec = data
                .get(off..off + total.min(data.len() - off))
                .ok_or_else(|| damaged("a UDF folder record runs past its folder"))?;
            let name_raw = rec
                .get(38 + iu_len..38 + iu_len + fi_len)
                .ok_or_else(|| damaged("a UDF folder record runs past its folder"))?;
            let fid = Fid {
                bytes: rec.to_vec(),
                at: (off..off + rec.len()).map(|o| place_in(&map, o)).collect(),
                entry: dir.embedded.as_ref().map(|_| dir.at),
            };
            let (child_block, child_part) = (le32(&rec[24..]), le16(&rec[28..]));
            off += total;
            // Parent and deleted records name nothing to extract.
            if chars & 0x08 != 0 || chars & 0x04 != 0 {
                continue;
            }
            if found.len() > MOST_ENTRIES {
                bail!(damaged("it holds too many files"));
            }
            let name = dstring(name_raw);
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                bail!(damaged("a name in it is invalid"));
            }
            let path = prefix.join(&name);
            let text = path.to_string_lossy().into_owned();
            let safe = super::safe_path(&text).ok_or_else(|| {
                anyhow::anyhow!(
                    "'{text}' would be written outside the destination folder; extraction refused"
                )
            })?;
            let entry = Entry::read(reader, &volume, child_part, child_block, len, metadata_end)?;
            all_extents += entry.extents.len();
            if all_extents > MOST_ALL_EXTENTS {
                bail!(damaged("its files have too many extents"));
            }
            let (kind, extents, size, target) = match entry.file_type {
                4 => {
                    stack.push((child_part, child_block, path.clone(), depth + 1));
                    (Kind::Dir, Vec::new(), 0, None)
                }
                5 => match entry.embedded.clone() {
                    Some(bytes) => (Kind::File, Vec::new(), entry.size, Some(bytes)),
                    None => (Kind::File, entry.extents.clone(), entry.size, None),
                },
                12 => {
                    let (raw, _) = entry.data(reader, len, budget)?;
                    let target = link_target(&raw);
                    let n = target.len() as u64;
                    // Its block goes with the unit it lies in, so a cut never
                    // takes it before the link is made.
                    (Kind::Symlink, entry.extents.clone(), n, Some(target))
                }
                other => bail!(
                    "'{text}' is a UDF entry of type {other}, which HatchZip cannot create. \
                     Nothing was modified; 7-Zip can extract the image"
                ),
            };
            found.push(Found {
                path: safe,
                kind,
                extents,
                size,
                mode: entry.mode,
                mtime: entry.mtime,
                target,
                fid: Some(fid),
            });
        }
    }
    Ok(found)
}

/// The anchor of sector 256 made over for sector `at`, the last of an
/// image cut short by a restore.
pub(crate) fn closing_anchor(reader: &mut Reader, len: u64, at: u64) -> Result<Vec<u8>> {
    let mut anchor = read_at(reader, ANCHOR * SECTOR, SECTOR, len)?;
    let at = u32::try_from(at).map_err(|_| damaged("it is larger than UDF allows"))?;
    anchor[12..16].copy_from_slice(&at.to_le_bytes());
    anchor[4] = tag_checksum(&anchor);
    Ok(anchor)
}

/// The partition descriptors that reach past sector `end`, cut to end
/// there, so a restored image claims no blocks it no longer holds. Both
/// descriptor sequences are patched, the reserve one where it is kept.
pub(crate) fn partitions_ending_at(
    reader: &mut Reader,
    len: u64,
    end: u64,
) -> Result<Vec<(u64, Vec<u8>)>> {
    let anchor = read_at(reader, ANCHOR * SECTOR, SECTOR, len)?;
    let mut patches = Vec::new();
    let mut seen = HashSet::new();
    for field in [16, 24] {
        let (vds_len, vds_at) = (
            le32(&anchor[field..]) as u64,
            le32(&anchor[field + 4..]) as u64,
        );
        for n in 0..(vds_len / SECTOR).min(64) {
            let at = (vds_at + n) * SECTOR;
            if at + SECTOR > end * SECTOR || !seen.insert(at) {
                break;
            }
            let mut d = read_at(reader, at, SECTOR, len)?;
            match tag_id(&d) {
                5 => {}
                8 => break,
                _ => continue,
            }
            let start = le32(&d[188..]) as u64;
            if start + le32(&d[192..]) as u64 <= end {
                continue;
            }
            let blocks = u32::try_from(end.saturating_sub(start))
                .map_err(|_| damaged("it is larger than UDF allows"))?;
            d[192..196].copy_from_slice(&blocks.to_le_bytes());
            let crc_len = le16(&d[10..]) as usize;
            let crc = crc_itu(&d[16..(16 + crc_len).min(d.len())]).to_le_bytes();
            d[8..10].copy_from_slice(&crc);
            d[4] = tag_checksum(&d);
            patches.push((at + 4, vec![d[4]]));
            patches.push((at + 8, crc.to_vec()));
            patches.push((at + 192, blocks.to_le_bytes().to_vec()));
        }
    }
    Ok(patches)
}

/// Where byte `offset` of a folder's data lies in the image.
fn place_in(map: &[(u64, u64, u64)], offset: usize) -> u64 {
    let o = offset as u64;
    map.iter()
        .find(|&&(l, _, n)| o >= l && o < l + n)
        .map_or(ZEROS, |&(l, at, _)| at + o - l)
}

/// A UDF name: a compression byte, 8 for one byte per character or 16 for
/// two, big endian, then the characters.
fn dstring(raw: &[u8]) -> String {
    match raw.split_first() {
        Some((8 | 254, rest)) => rest.iter().map(|&b| b as char).collect(),
        Some((16 | 255, rest)) => {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::new(),
    }
}

/// A symbolic link's target: its path components joined with `/`, or the
/// data as text when it is no components, as hdiutil writes it. Empty when
/// it is neither; the link is refused then.
fn link_target(raw: &[u8]) -> Vec<u8> {
    if let Some(target) = components(raw) {
        return target;
    }
    let text = std::str::from_utf8(raw).unwrap_or_default();
    if text.contains('\0') {
        return Vec::new();
    }
    text.as_bytes().to_vec()
}

/// ECMA-167 path components, or `None` when the data is not a whole run of
/// valid ones naming something.
fn components(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < raw.len() {
        let (kind, n) = (*raw.get(at)?, *raw.get(at + 1)? as usize);
        let id = raw.get(at + 4..at + 4 + n)?;
        let part = match kind {
            1 | 2 => {
                out.clear();
                out.push(b'/');
                at += 4 + n;
                continue;
            }
            3 => b"..".to_vec(),
            4 => b".".to_vec(),
            5 if !id.is_empty() => dstring(id).into_bytes(),
            _ => return None,
        };
        if !out.is_empty() && out.last() != Some(&b'/') {
            out.push(b'/');
        }
        out.extend(part);
        at += 4 + n;
    }
    (!out.is_empty()).then_some(out)
}

/// Where stretches of a file's data lie: logical offset, image offset and
/// length.
type Stretches = Vec<(u64, u64, u64)>;

/// A file entry, as much of it as is used here.
struct Entry {
    file_type: u8,
    size: u64,
    mode: Option<u32>,
    mtime: Option<SystemTime>,
    extents: Vec<(u64, u64)>,
    embedded: Option<Vec<u8>>,
    /// Where embedded data lies in the image, for restore to find a
    /// folder's records there.
    embedded_at: u64,
    /// Where the entry itself lies.
    at: u64,
}

impl Entry {
    fn read(
        reader: &mut Reader,
        volume: &Volume,
        part: u16,
        block: u32,
        len: u64,
        metadata_end: &mut u64,
    ) -> Result<Entry> {
        let at = volume.place(part, block, SECTOR)?;
        let d = read_at(reader, at, SECTOR, len)?;
        *metadata_end = (*metadata_end).max(at + SECTOR);
        let (mtime_at, ea_at) = match tag_id(&d) {
            261 => (84, 168),
            266 => (92, 208),
            _ => bail!(damaged("a UDF file entry is malformed")),
        };
        let file_type = d[27];
        let ad_kind = d[34] & 0x07;
        let size = le64(&d[56..]);
        let (l_ea, l_ad) = (le32(&d[ea_at..]) as usize, le32(&d[ea_at + 4..]) as usize);
        let ads_at = ea_at + 8 + l_ea;
        let ads = d
            .get(ads_at..ads_at + l_ad)
            .ok_or_else(|| damaged("a UDF file entry's extents run past it"))?
            .to_vec();
        let perms = le32(&d[44..]);
        // Owner, group and other read, write and execute, from UDF's
        // five bits a class (delete and attributes are dropped).
        let mode = (perms >> 10 & 7) << 6 | (perms >> 5 & 7) << 3 | (perms & 7);
        let mut entry = Entry {
            file_type,
            size,
            mode: Some(mode),
            mtime: timestamp(&d[mtime_at..mtime_at + 12]),
            extents: Vec::new(),
            embedded: None,
            embedded_at: at + ads_at as u64,
            at,
        };
        if ad_kind == 3 {
            let mut bytes = ads;
            bytes.truncate(size.min(bytes.len() as u64) as usize);
            entry.embedded = Some(bytes);
            return Ok(entry);
        }
        let mut left = size;
        let mut list = ads;
        let mut hops = 0;
        'lists: loop {
            let step = match ad_kind {
                0 => 8,
                1 => 16,
                2 => 20,
                _ => bail!(damaged("a UDF file entry's extents are of an unknown kind")),
            };
            let mut i = 0;
            while i + step <= list.len() {
                let ad = &list[i..i + step];
                i += step;
                let raw_len = le32(ad);
                let (kind, n) = (raw_len >> 30, (raw_len & 0x3FFF_FFFF) as u64);
                if n == 0 {
                    break 'lists;
                }
                let (block, p) = match ad_kind {
                    0 => (le32(&ad[4..]), part),
                    1 => (le32(&ad[4..]), le16(&ad[8..])),
                    _ => (le32(&ad[12..]), le16(&ad[16..])),
                };
                if kind == 3 {
                    hops += 1;
                    if hops > 4096 {
                        bail!(damaged("a UDF file's extent lists loop"));
                    }
                    let at = volume.place(p, block, SECTOR)?;
                    let aed = read_at(reader, at, SECTOR, len)?;
                    *metadata_end = (*metadata_end).max(at + SECTOR);
                    if tag_id(&aed) != 258 {
                        bail!(damaged("a UDF extent list is malformed"));
                    }
                    let l = (le32(&aed[20..]) as usize).min(SECTOR as usize - 24);
                    list = aed[24..24 + l].to_vec();
                    continue 'lists;
                }
                let take = n.min(left);
                if take > 0 {
                    let at = if kind == 0 {
                        volume.place(p, block, take)?
                    } else {
                        ZEROS
                    };
                    entry.extents.push((at, take));
                    if entry.extents.len() > MOST_EXTENTS {
                        bail!(damaged("a UDF file has too many extents"));
                    }
                }
                left -= take;
            }
            break;
        }
        if left > 0 {
            bail!(damaged("a UDF file's extents are shorter than the file"));
        }
        Ok(entry)
    }

    /// The whole data of a small entry (a folder or a link), and where each
    /// stretch of it lies: logical offset, image offset and length.
    fn data(
        &self,
        reader: &mut Reader,
        len: u64,
        budget: &mut u64,
    ) -> Result<(Vec<u8>, Stretches)> {
        if let Some(bytes) = &self.embedded {
            let map = vec![(0, self.embedded_at, bytes.len() as u64)];
            return Ok((bytes.clone(), map));
        }
        *budget = budget
            .checked_sub(self.size)
            .ok_or_else(|| damaged("its folders are larger than any disc's"))?;
        let mut out = Vec::with_capacity(self.size as usize);
        let mut map = Vec::new();
        for &(at, n) in &self.extents {
            map.push((out.len() as u64, at, n));
            if at == ZEROS {
                out.resize(out.len() + n as usize, 0);
            } else {
                out.extend(read_at(reader, at, n, len)?);
            }
        }
        Ok((out, map))
    }
}

/// A UDF timestamp: type and time zone, year, month, day, hour, minute,
/// second and fractions.
fn timestamp(t: &[u8]) -> Option<SystemTime> {
    let tz = le16(t);
    let year = le16(&t[2..]) as i64;
    let (month, day) = (t[4] as i64, t[5] as i64);
    if month == 0 || day == 0 {
        return None;
    }
    let mut secs = days_from_civil(year, month, day) * 86_400
        + t[6] as i64 * 3600
        + t[7] as i64 * 60
        + t[8] as i64;
    // A 12-bit signed offset in minutes, when the type says it is local.
    let offset = (((tz & 0x0FFF) << 4) as i16 >> 4) as i64;
    if tz >> 12 == 1 && offset != -2047 {
        secs -= offset * 60;
    }
    fsutil::from_epoch_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crc_is_ecma_167s() {
        assert_eq!(crc_itu(&[0x70, 0x6A, 0x77]), 0x3299);
    }

    #[test]
    fn names_decode_in_both_widths() {
        assert_eq!(dstring(b"\x08README.TXT"), "README.TXT");
        assert_eq!(dstring(b"\x10\x00a\x00\xe9"), "a\u{e9}");
    }

    #[test]
    fn links_join_their_components() {
        let mut raw = vec![2, 0, 0, 0, 3, 0, 0, 0];
        raw.extend([5, 4, 0, 0, 8, b'a', b'b', b'c']);
        assert_eq!(link_target(&raw), b"/../abc");
    }

    #[test]
    fn a_target_written_as_text_is_taken_as_it_is() {
        assert_eq!(link_target(b"../a.bin"), b"../a.bin");
        assert_eq!(link_target(&[0, 0, 0, 0]), b"");
        assert_eq!(link_target(&[]), b"");
    }
}
