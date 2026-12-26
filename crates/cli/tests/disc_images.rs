//! ISO 9660, UDF and ar archives extracted in place: killed at the crash
//! points and resumed, killed and restored, and the images whose bytes are
//! not all files refused in place. The images are written here, small and
//! plain, so the tests need no mkisofs or UDF tools.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use tempfile::TempDir;

const SECTOR: usize = 2048;

fn le16(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}

fn le32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

fn both16(v: u16) -> Vec<u8> {
    [v.to_le_bytes(), v.to_be_bytes()].concat()
}

fn both32(v: u32) -> Vec<u8> {
    [v.to_le_bytes(), v.to_be_bytes()].concat()
}

fn put(image: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if image.len() < at + bytes.len() {
        image.resize(at + bytes.len(), 0);
    }
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// Every folder of `files`, `EMPTY_DIR` and their parents, the root as "".
fn folders_of(files: &Files) -> BTreeSet<String> {
    let mut dirs = BTreeSet::from([String::new()]);
    for path in files.keys().map(String::as_str).chain([EMPTY_DIR]) {
        let mut parts: Vec<&str> = path.split('/').collect();
        if path != EMPTY_DIR {
            parts.pop();
        }
        for n in 1..=parts.len() {
            dirs.insert(parts[..n].join("/"));
        }
    }
    dirs
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

fn name_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, n)| n)
}

/// What sets an ISO image apart from a plain one.
#[derive(Default, Clone, Copy)]
struct Iso {
    /// Rock Ridge `SP` and `PX` entries but no `NM`, as hdiutil writes.
    rock_ridge_without_names: bool,
    boot_record: bool,
    mbr: bool,
    appended: usize,
    associated: bool,
    /// Every file record gets a file unit size, as interleaved files have.
    interleaved: bool,
    /// An empty file's record points at the last sector, as mkisofs points
    /// it at data of another file.
    empty_placed: bool,
}

/// One directory record. `extent` is a sector number.
fn record(extent: usize, size: usize, flags: u8, name: &[u8], su: &[u8]) -> Vec<u8> {
    let pad = usize::from(name.len().is_multiple_of(2));
    let mut r = vec![0u8; 33];
    r.extend_from_slice(name);
    r.resize(r.len() + pad, 0);
    r.extend_from_slice(su);
    if r.len() % 2 == 1 {
        r.push(0);
    }
    r[0] = r.len() as u8;
    r[2..10].copy_from_slice(&both32(extent as u32));
    r[10..18].copy_from_slice(&both32(size as u32));
    r[18..25].copy_from_slice(&[124, 3, 1, 12, 0, 0, 0]);
    r[25] = flags;
    r[28..32].copy_from_slice(&both16(1));
    r[32] = name.len() as u8;
    r
}

/// Records packed into sectors; a record never crosses one.
fn pack(records: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut sectors = vec![Vec::new()];
    for r in records {
        if sectors.last().unwrap().len() + r.len() > SECTOR {
            sectors.push(Vec::new());
        }
        sectors.last_mut().unwrap().extend_from_slice(r);
    }
    sectors
}

/// An ISO 9660 image of `files` with a Joliet tree, data after the folders.
fn iso_of(files: &Files, opts: Iso) -> Vec<u8> {
    let dirs: Vec<String> = folders_of(files).into_iter().collect();
    // Folders have no version; files end in ";1".
    let plain = |name: &str, is_dir: bool| {
        let upper: String = name.to_uppercase().chars().take(30).collect();
        let version = if is_dir { "" } else { ";1" };
        format!("{upper}{version}").into_bytes()
    };
    let joliet = |name: &str, is_dir: bool| -> Vec<u8> {
        let version = if is_dir { "" } else { ";1" };
        format!("{name}{version}")
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect()
    };
    let px: Vec<u8> = [b"PX".to_vec(), vec![36, 1], both32(0o100644), both32(1)]
        .concat()
        .into_iter()
        .chain([0u8; 16])
        .collect();
    let sp = b"SP\x07\x01\xBE\xEF\x00".to_vec();
    let rr = opts.rock_ridge_without_names;
    let su = |dot_of_root: bool| -> Vec<u8> {
        match (rr, dot_of_root) {
            (true, true) => [sp.clone(), px.clone()].concat(),
            (true, false) => px.clone(),
            _ => Vec::new(),
        }
    };
    let children = |dir: &str| -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = dirs
            .iter()
            .filter(|d| !d.is_empty() && parent_of(d) == dir)
            .map(|d| (d.clone(), true))
            .collect();
        out.extend(
            files
                .keys()
                .filter(|f| parent_of(f) == dir)
                .map(|f| (f.clone(), false)),
        );
        out
    };
    // Sector counts depend on names only, so a pass with no extents
    // places every folder.
    let records_of = |dir: &str, joliet_tree: bool, at: &dyn Fn(&str, bool) -> (usize, usize)| {
        let (here, here_size) = at(dir, true);
        let (up, up_size) = at(parent_of(dir), true);
        let mut rs = vec![
            record(
                here,
                here_size,
                2,
                &[0],
                &su(dir.is_empty() && !joliet_tree),
            ),
            record(up, up_size, 2, &[1], &[]),
        ];
        if opts.associated && dir.is_empty() && !joliet_tree {
            rs.push(record(0, 0, 4, b"RES.;1", &[]));
        }
        for (path, is_dir) in children(dir) {
            let name = if joliet_tree {
                joliet(name_of(&path), is_dir)
            } else {
                plain(name_of(&path), is_dir)
            };
            let (extent, size) = at(&path, is_dir);
            let flags = if is_dir { 2 } else { 0 };
            let su = if joliet_tree { Vec::new() } else { su(false) };
            let mut r = record(extent, size, flags, &name, &su);
            if opts.interleaved && !is_dir {
                r[26] = 1;
            }
            rs.push(r);
        }
        rs
    };
    let descriptors = 2 + usize::from(opts.boot_record) + 1;
    let mut next = 16 + descriptors;
    let mut placed: BTreeMap<(bool, String), (usize, usize)> = BTreeMap::new();
    for joliet_tree in [false, true] {
        for dir in &dirs {
            let n = pack(&records_of(dir, joliet_tree, &|_, _| (0, 0))).len();
            placed.insert((joliet_tree, dir.clone()), (next, n * SECTOR));
            next += n;
        }
    }
    let mut data_at = BTreeMap::new();
    for (path, data) in files {
        if data.is_empty() {
            data_at.insert(path.clone(), 0);
        } else {
            data_at.insert(path.clone(), next);
            next += data.len().div_ceil(SECTOR);
        }
    }
    let volume = next;
    if opts.empty_placed {
        for at in data_at.values_mut().filter(|at| **at == 0) {
            *at = volume - 1;
        }
    }
    let mut image = vec![0u8; volume * SECTOR];
    for joliet_tree in [false, true] {
        for dir in &dirs {
            let at = |path: &str, is_dir: bool| {
                if is_dir {
                    placed[&(joliet_tree, path.to_string())]
                } else {
                    (data_at[path], files[path].len())
                }
            };
            let (start, _) = placed[&(joliet_tree, dir.clone())];
            for (i, sector) in pack(&records_of(dir, joliet_tree, &at)).iter().enumerate() {
                put(&mut image, (start + i) * SECTOR, sector);
            }
        }
    }
    for (path, data) in files {
        if !data.is_empty() {
            put(&mut image, data_at[path] * SECTOR, data);
        }
    }
    let descriptor = |kind: u8, root: Option<(usize, usize)>| {
        let mut d = vec![0u8; SECTOR];
        d[0] = kind;
        d[1..6].copy_from_slice(b"CD001");
        d[6] = 1;
        if let Some((extent, size)) = root {
            d[80..88].copy_from_slice(&both32(volume as u32));
            d[120..124].copy_from_slice(&both16(1));
            d[124..128].copy_from_slice(&both16(1));
            d[128..132].copy_from_slice(&both16(SECTOR as u16));
            d[156..190].copy_from_slice(&record(extent, size, 2, &[0], &[]));
            d[881] = 1;
        }
        d
    };
    let mut at = 16;
    put(
        &mut image,
        at * SECTOR,
        &descriptor(1, Some(placed[&(false, String::new())])),
    );
    at += 1;
    if opts.boot_record {
        let mut boot = descriptor(0, None);
        boot[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
        put(&mut image, at * SECTOR, &boot);
        at += 1;
    }
    let mut svd = descriptor(2, Some(placed[&(true, String::new())]));
    svd[88..91].copy_from_slice(b"%/E");
    put(&mut image, at * SECTOR, &svd);
    put(&mut image, (at + 1) * SECTOR, &descriptor(255, None));
    if opts.mbr {
        put(&mut image, 510, &[0x55, 0xAA]);
    }
    image.extend(noise(opts.appended, 9));
    image
}

/// CRC-ITU-T from zero, as ECMA-167 7.2.6 asks.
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

/// Fills in a descriptor tag: its id, CRC over `crc_len` bytes of body,
/// location and checksum.
fn tag(d: &mut [u8], id: u16, location: u32, crc_len: usize) {
    d[0..2].copy_from_slice(&le16(id));
    d[2..4].copy_from_slice(&le16(2));
    let crc = crc_itu(&d[16..16 + crc_len]);
    d[8..10].copy_from_slice(&le16(crc));
    d[10..12].copy_from_slice(&le16(crc_len as u16));
    d[12..16].copy_from_slice(&le32(location));
    let sum = d[..16]
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 4)
        .fold(0u8, |s, (_, &b)| s.wrapping_add(b));
    d[4] = sum;
}

/// A UDF name: one byte a character when it fits, else UTF-16.
fn dstring(name: &str) -> Vec<u8> {
    if name.chars().all(|c| (c as u32) < 256) {
        std::iter::once(8)
            .chain(name.chars().map(|c| c as u8))
            .collect()
    } else {
        std::iter::once(16)
            .chain(name.encode_utf16().flat_map(|u| u.to_be_bytes()))
            .collect()
    }
}

/// A file identifier record lying in block `location`, pointing at the
/// entry in `block` of partition `part`.
fn fid(chars: u8, name: &[u8], block: u32, part: u16, location: u32) -> Vec<u8> {
    let total = (38 + name.len()).next_multiple_of(4);
    let mut f = vec![0u8; total];
    f[16..18].copy_from_slice(&le16(1));
    f[18] = chars;
    f[19] = name.len() as u8;
    f[20..24].copy_from_slice(&le32(SECTOR as u32));
    f[24..28].copy_from_slice(&le32(block));
    f[28..30].copy_from_slice(&le16(part));
    f[38..38 + name.len()].copy_from_slice(name);
    tag(&mut f, 257, location, total - 16);
    f
}

/// How a UDF image's entries are written.
#[derive(Default, Clone, Copy)]
struct Udf {
    /// Each folder's records lie in its file entry.
    embed: bool,
    /// The files' data lies in the reverse order of their names, so the
    /// records a restore takes out come first in their folder and the
    /// rest move up.
    reversed: bool,
    /// Extended file entries with long allocation descriptors, as UDF 2.50
    /// writes them.
    extended: bool,
    /// A folder of more than two blocks lists the rest of its extents in a
    /// continuation (`AED`) of its own, counted among the blocks it records
    /// when `extended`.
    continued: bool,
    /// A record in the root already marked deleted, named `old readme.txt`
    /// and pointing at the entry of `readme.txt`, as an editor leaves one.
    deleted: bool,
    /// The file set, entries and folders lie in a UDF 2.50 metadata
    /// partition with a mirror right behind, the data in the physical one.
    /// Needs `extended`.
    metadata: bool,
}

/// A file entry: a folder (4) or file (5) whose data is one extent, or a
/// folder's one a block, so a restore has several to cut. `embedded` data
/// is kept in the entry itself instead. With `aed`, the block for a
/// continuation, returned with the entry.
fn file_entry(
    kind: u8,
    size: usize,
    data_block: u32,
    block: u32,
    embedded: Option<&[u8]>,
    opts: Udf,
    aed: Option<u32>,
) -> (Vec<u8>, Option<Vec<u8>>) {
    // A folder's extents lie in the metadata partition with it, a file's in
    // the physical one.
    let part = u16::from(kind == 4 && opts.metadata);
    let (id, ea, mtime, recorded) = match opts.extended {
        true => (266, 208, 92, 72),
        false => (261, 168, 84, 64),
    };
    let ads_at = ea + 8;
    let mut e = vec![0u8; SECTOR];
    e[20..22].copy_from_slice(&le16(4));
    e[24..26].copy_from_slice(&le16(1));
    e[27] = kind;
    e[36..44].fill(0xFF);
    let perms: u32 = if kind == 4 { 0x1CA5 } else { 0x1884 };
    e[44..48].copy_from_slice(&le32(perms));
    e[48..50].copy_from_slice(&le16(1));
    e[56..64].copy_from_slice(&(size as u64).to_le_bytes());
    if opts.extended {
        e[64..72].copy_from_slice(&(size as u64).to_le_bytes());
    }
    let blocks = if embedded.is_some() {
        0
    } else {
        size.div_ceil(SECTOR) + usize::from(aed.is_some() && opts.extended)
    };
    e[recorded..recorded + 8].copy_from_slice(&(blocks as u64).to_le_bytes());
    let time = [0x00, 0x10, 0xE8, 0x07, 3, 1, 12, 0, 0, 0, 0, 0];
    e[mtime..mtime + 12].copy_from_slice(&time);
    let step = if opts.extended { 16 } else { 8 };
    let ad = |n: u32, block: u32| {
        let mut a = vec![0u8; step];
        a[0..4].copy_from_slice(&le32(n));
        a[4..8].copy_from_slice(&le32(block));
        if step == 16 {
            a[8..10].copy_from_slice(&le16(part));
        }
        a
    };
    let mut continuation = None;
    let list = match embedded {
        Some(bytes) => {
            e[34] = 3;
            bytes.to_vec()
        }
        None if size > 0 => {
            e[34] = u8::from(opts.extended);
            let piece = if kind == 4 { SECTOR } else { size };
            let all: Vec<Vec<u8>> = (0..size)
                .step_by(piece)
                .map(|start| {
                    let n = piece.min(size - start) as u32;
                    ad(n, data_block + (start / SECTOR) as u32)
                })
                .collect();
            match aed {
                Some(at) => {
                    let mut c = vec![0u8; SECTOR];
                    let rest = all[2..].concat();
                    c[20..24].copy_from_slice(&le32(rest.len() as u32));
                    c[24..24 + rest.len()].copy_from_slice(&rest);
                    tag(&mut c, 258, at, 8 + rest.len());
                    continuation = Some(c);
                    let mut list = all[..2].concat();
                    list.extend(ad((3 << 30) | SECTOR as u32, at));
                    list
                }
                None => all.concat(),
            }
        }
        None => Vec::new(),
    };
    assert!(
        ads_at + list.len() <= SECTOR,
        "a folder too large for its entry"
    );
    e[ads_at..ads_at + list.len()].copy_from_slice(&list);
    e[ea + 4..ea + 8].copy_from_slice(&le32(list.len() as u32));
    tag(&mut e, id, block, ads_at + list.len() - 16);
    (e, continuation)
}

/// A UDF image of `files`: the recognition sequence, an anchor at 256 and
/// one physical partition holding the file set, the entries, the folders
/// and then the data.
fn udf_of(files: &Files) -> Vec<u8> {
    udf_at(files, 260, &[], Udf::default())
}

/// [`udf_of`] with symbolic links, each a path and the bytes of its
/// target. Their data lies after the files', as hdiutil writes it.
fn udf_with_links(files: &Files, links: &[(&str, Vec<u8>)]) -> Vec<u8> {
    udf_at(files, 260, links, Udf::default())
}

/// [`udf_with_links`] with its partition at sector `partition`. One starting
/// below 256 must end there too, past what the anchor needs.
fn udf_at(files: &Files, partition: usize, links: &[(&str, Vec<u8>)], opts: Udf) -> Vec<u8> {
    let Udf {
        embed,
        reversed,
        metadata,
        ..
    } = opts;
    assert!(
        !metadata || opts.extended,
        "metadata partitions take long extents"
    );
    // In a metadata partition, entries and folders are numbered from the
    // metadata file's start, which lies behind its entry and its mirror's.
    let (base, meta_part) = if metadata { (2, 1) } else { (0, 0) };
    let dirs: Vec<String> = folders_of(files).into_iter().collect();
    let entries: Vec<(String, bool)> = dirs
        .iter()
        .map(|d| (d.clone(), true))
        .chain(files.keys().map(|f| (f.clone(), false)))
        .chain(links.iter().map(|(p, _)| (p.to_string(), false)))
        .collect();
    let entry_block: BTreeMap<&str, u32> = entries
        .iter()
        .enumerate()
        .map(|(i, (p, _))| (p.as_str(), 1 + i as u32))
        .collect();
    // A folder's records starting at block `start`; its size doesn't
    // depend on `start`, so a pass with 0 places every folder.
    let dir_bytes = |dir: &str, start: u32| -> Vec<u8> {
        let mut out = fid(0x08, &[], entry_block[parent_of(dir)], meta_part, start);
        let mut add = |chars: u8, name: &str, path: &str| {
            let location = start + (out.len() / SECTOR) as u32;
            let block = entry_block[path];
            out.extend(fid(chars, &dstring(name), block, meta_part, location));
        };
        for (path, is_dir) in &entries {
            if !path.is_empty() && parent_of(path) == dir {
                add(if *is_dir { 0x02 } else { 0 }, name_of(path), path);
            }
        }
        if opts.deleted && dir.is_empty() {
            add(0x04, "old readme.txt", "readme.txt");
        }
        out
    };
    let mut next = 1 + entries.len() as u32;
    let mut data_block = BTreeMap::new();
    let mut contents: Vec<(String, Vec<u8>)> =
        dirs.iter().map(|d| (d.clone(), dir_bytes(d, 0))).collect();
    let mut file_contents: Vec<(String, Vec<u8>)> =
        files.iter().map(|(p, d)| (p.clone(), d.clone())).collect();
    if reversed {
        file_contents.reverse();
    }
    contents.extend(file_contents);
    contents.extend(links.iter().map(|(p, d)| (p.to_string(), d.clone())));
    // Continuations lie with the entries, in front of all data.
    let mut aed_block = BTreeMap::new();
    for (path, data) in contents.iter().take(dirs.len()) {
        if opts.continued && !embed && data.len().div_ceil(SECTOR) > 2 {
            aed_block.insert(path.clone(), next);
            next += 1;
        }
    }
    let mut meta_len = 0;
    for (n, (path, data)) in contents.iter().enumerate() {
        if n == dirs.len() {
            // Past the folders: the data's blocks are the physical
            // partition's, behind the metadata file and its mirror.
            meta_len = next;
            if metadata {
                next = base + 2 * meta_len;
            }
        }
        if embed && n < dirs.len() {
            data_block.insert(path.clone(), entry_block[path.as_str()]);
            continue;
        }
        data_block.insert(path.clone(), next);
        next += data.len().div_ceil(SECTOR) as u32;
    }
    for (path, data) in contents.iter_mut().take(dirs.len()) {
        *data = dir_bytes(path, data_block[path.as_str()]);
        assert!(
            !embed || data.len() <= SECTOR - 216,
            "{path} doesn't fit its entry"
        );
    }

    let blocks = next as usize;
    assert!(
        partition > 256 || partition + blocks <= 256,
        "data over the anchor"
    );
    let last = (partition + blocks).max(257);
    let mut image = vec![0u8; (last + 1) * SECTOR];
    let nsr = if metadata { b"NSR03" } else { b"NSR02" };
    for (n, id) in [b"BEA01", nsr, b"TEA01"].into_iter().enumerate() {
        put(&mut image, (16 + n) * SECTOR + 1, id);
        put(&mut image, (16 + n) * SECTOR + 6, &[1]);
    }
    let mut pd = vec![0u8; 512];
    pd[22..24].copy_from_slice(&le16(0));
    pd[188..192].copy_from_slice(&le32(partition as u32));
    pd[192..196].copy_from_slice(&le32(blocks as u32));
    tag(&mut pd, 5, 32, 512 - 16);
    put(&mut image, 32 * SECTOR, &pd);
    let mut maps = vec![1, 6, 1, 0, 0, 0];
    if metadata {
        let mut m = vec![0u8; 64];
        m[0..2].copy_from_slice(&[2, 64]);
        m[5..28].copy_from_slice(b"*UDF Metadata Partition");
        m[36..38].copy_from_slice(&le16(1));
        m[40..44].copy_from_slice(&le32(0));
        m[44..48].copy_from_slice(&le32(1));
        m[48..52].copy_from_slice(&le32(u32::MAX));
        m[52..56].copy_from_slice(&le32(32));
        m[56..58].copy_from_slice(&le16(1));
        maps.extend(m);
    }
    let mut lvd = vec![0u8; 440 + maps.len()];
    lvd[212..216].copy_from_slice(&le32(SECTOR as u32));
    lvd[248..252].copy_from_slice(&le32(SECTOR as u32));
    lvd[256..258].copy_from_slice(&le16(meta_part));
    lvd[264..268].copy_from_slice(&le32(maps.len() as u32));
    lvd[268..272].copy_from_slice(&le32(1 + u32::from(metadata)));
    lvd[440..].copy_from_slice(&maps);
    let n = lvd.len();
    tag(&mut lvd, 6, 33, n - 16);
    put(&mut image, 33 * SECTOR, &lvd);
    let mut td = vec![0u8; 512];
    tag(&mut td, 8, 34, 512 - 16);
    put(&mut image, 34 * SECTOR, &td);
    // Anchors at 256 and in the last sector, which 7-Zip expects as well.
    for location in [256, last] {
        let mut anchor = vec![0u8; 512];
        for at in [16, 24] {
            anchor[at..at + 4].copy_from_slice(&le32(3 * SECTOR as u32));
            anchor[at + 4..at + 8].copy_from_slice(&le32(32));
        }
        tag(&mut anchor, 2, location as u32, 512 - 16);
        put(&mut image, location * SECTOR, &anchor);
    }
    let mut fsd = vec![0u8; 512];
    fsd[400..404].copy_from_slice(&le32(SECTOR as u32));
    fsd[404..408].copy_from_slice(&le32(entry_block[""]));
    fsd[408..410].copy_from_slice(&le16(meta_part));
    tag(&mut fsd, 256, 0, 512 - 16);
    let meta_at = |b: u32| (partition + (base + b) as usize) * SECTOR;
    put(&mut image, meta_at(0), &fsd);
    for (path, data) in &contents {
        let is_dir = dirs.contains(path) && !files.contains_key(path);
        let block = entry_block[path.as_str()];
        let is_link = links.iter().any(|(p, _)| p == path);
        let kind = match (is_dir, is_link) {
            (true, _) => 4,
            (_, true) => 12,
            _ => 5,
        };
        let embedded = (embed && is_dir).then_some(data.as_slice());
        let aed = aed_block.get(path).copied();
        let (entry, continuation) = file_entry(
            kind,
            data.len(),
            data_block[path],
            block,
            embedded,
            opts,
            aed,
        );
        put(&mut image, meta_at(block), &entry);
        if let (Some(at), Some(c)) = (aed, continuation) {
            put(&mut image, meta_at(at), &c);
        }
        if embedded.is_some() {
            continue;
        }
        let at = match is_dir {
            true => meta_at(data_block[path]),
            false => (partition + data_block[path] as usize) * SECTOR,
        };
        put(&mut image, at, data);
    }
    if metadata {
        // The metadata file (250) and its mirror (251), each one extent of
        // the physical partition, the mirror a copy.
        let size = meta_len as usize * SECTOR;
        for (kind, block, start) in [(250, 0, base), (251, 1, base + meta_len)] {
            let (entry, _) = file_entry(kind, size, start, block, None, opts, None);
            put(&mut image, (partition + block as usize) * SECTOR, &entry);
        }
        let main = meta_at(0);
        let copy = image[main..main + size].to_vec();
        put(&mut image, meta_at(meta_len), &copy);
    }
    image
}

/// Checks a descriptor tag: its id, checksum, CRC and the block it says
/// it lies in.
fn check_tag(d: &[u8], id: u16, location: u32) {
    assert_eq!(u16::from_le_bytes([d[0], d[1]]), id, "tag id");
    let sum = d[..16]
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 4)
        .fold(0u8, |s, (_, &b)| s.wrapping_add(b));
    assert_eq!(d[4], sum, "tag {id} checksum");
    let crc_len = u16::from_le_bytes([d[10], d[11]]) as usize;
    let crc = u16::from_le_bytes([d[8], d[9]]);
    assert_eq!(crc_itu(&d[16..16 + crc_len]), crc, "tag {id} CRC");
    let at = u32::from_le_bytes(d[12..16].try_into().unwrap());
    assert_eq!(at, location, "tag {id} location");
}

fn u32_at(d: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(d[at..at + 4].try_into().unwrap())
}

/// Every file a UDF reader that ignores the deleted mark lists, as 7-Zip
/// before 23.01 and p7zip do, checking each descriptor on the way: tags,
/// CRCs, locations, extents adding up to each folder's size and lying in
/// the partition, the blocks each folder records, and a metadata file's
/// mirror matching it.
fn udf_files_for_old_readers(image: &[u8]) -> BTreeSet<String> {
    let (pd, lvd) = udf_descriptors(image).expect("a UDF image");
    let (start, blocks) = (u32_at(pd, 188) as usize, u32_at(pd, 192));
    let physical = |b: u32| {
        assert!(b < blocks, "block {b} is past the partition's {blocks}");
        let at = (start + b as usize) * SECTOR;
        &image[at..at + SECTOR]
    };
    // With a metadata partition, entries and folders are numbered from the
    // start of the metadata file, one extent here, whose mirror must match.
    let mut meta = 0;
    if u32_at(lvd, 268) == 2 {
        let extent = |b: u32| {
            let e = physical(b);
            check_tag(e, 266, b);
            (u32_at(e, 216) as usize, u32_at(e, 220))
        };
        let ((n, main), (_, mirror)) =
            (extent(u32_at(lvd, 446 + 40)), extent(u32_at(lvd, 446 + 44)));
        meta = main;
        let (m, c) = (
            (start + main as usize) * SECTOR,
            (start + mirror as usize) * SECTOR,
        );
        if c + n <= image.len() {
            assert!(
                image[m..m + n] == image[c..c + n],
                "the metadata mirror differs"
            );
        }
    }
    let block = |b: u32| physical(meta + b);
    let fsd = block(0);
    check_tag(fsd, 256, 0);
    let mut files = BTreeSet::new();
    let mut stack = vec![(u32_at(fsd, 404), String::new())];
    while let Some((at, prefix)) = stack.pop() {
        let e = block(at);
        let id = u16::from_le_bytes([e[0], e[1]]);
        let (ea, recorded) = if id == 266 { (208, 72) } else { (168, 64) };
        check_tag(e, id, at);
        assert!(id == 261 || id == 266, "a folder's entry is tag {id}");
        let size = u64::from_le_bytes(e[56..64].try_into().unwrap()) as usize;
        if id == 266 {
            let object = u64::from_le_bytes(e[64..72].try_into().unwrap()) as usize;
            assert_eq!(object, size, "the object size");
        }
        let blocks_recorded = u64::from_le_bytes(e[recorded..recorded + 8].try_into().unwrap());
        let (l_ea, l_ad) = (u32_at(e, ea) as usize, u32_at(e, ea + 4) as usize);
        let ads_at = ea + 8 + l_ea;
        let crc_len = u16::from_le_bytes([e[10], e[11]]) as usize;
        assert_eq!(crc_len, ads_at + l_ad - 16, "the entry's CRC length");
        // The data, and the block each of its sectors lies in.
        let (data, sectors): (Vec<u8>, Vec<u32>) = if e[34] & 7 == 3 {
            assert_eq!(l_ad, size, "embedded records and the folder's size");
            assert_eq!(blocks_recorded, 0, "blocks recorded");
            (e[ads_at..ads_at + l_ad].to_vec(), vec![at])
        } else {
            let step = if e[34] & 7 == 1 { 16 } else { 8 };
            let mut list = e[ads_at..ads_at + l_ad].to_vec();
            let mut data = Vec::new();
            let mut sectors = Vec::new();
            let mut continuations = 0;
            let mut i = 0;
            while i + step <= list.len() {
                let (raw, b) = (u32_at(&list, i), u32_at(&list, i + 4));
                i += step;
                let n = (raw & 0x3FFF_FFFF) as usize;
                if raw >> 30 == 3 {
                    // A continuation: its own tag, and the list goes on there.
                    let c = block(b);
                    check_tag(c, 258, b);
                    let l = u32_at(c, 20) as usize;
                    assert_eq!(u16::from_le_bytes([c[10], c[11]]) as usize, 8 + l);
                    list = c[24..24 + l].to_vec();
                    continuations += 1;
                    i = 0;
                    continue;
                }
                for s in 0..n.div_ceil(SECTOR) as u32 {
                    data.extend_from_slice(block(b + s));
                    sectors.push(b + s);
                }
                data.truncate(data.len() - (n.next_multiple_of(SECTOR) - n));
            }
            assert_eq!(data.len(), size, "the extents add up to the folder");
            // Writers count a continuation's block among those recorded or
            // not; either way, none that is gone.
            let data_blocks = sectors.len() as u64;
            assert!(
                blocks_recorded == data_blocks || blocks_recorded == data_blocks + continuations,
                "{blocks_recorded} blocks recorded, {data_blocks} with data, {continuations} continued"
            );
            (data, sectors)
        };
        let mut off = 0;
        while off < data.len() {
            let r = &data[off..];
            let (iu, fi) = (u16::from_le_bytes([r[36], r[37]]) as usize, r[19] as usize);
            let total = (38 + iu + fi).next_multiple_of(4);
            let location = sectors[(off / SECTOR).min(sectors.len() - 1)];
            check_tag(&r[..total], 257, location);
            let (chars, name) = (r[18], &r[38 + iu..38 + iu + fi]);
            off += total;
            if chars & 0x08 != 0 {
                continue;
            }
            let name = match name[0] {
                8 => name[1..].iter().map(|&b| b as char).collect(),
                _ => String::from_utf16(
                    &name[1..]
                        .chunks(2)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect::<Vec<_>>(),
                )
                .unwrap(),
            };
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if chars & 0x02 != 0 {
                stack.push((u32_at(r, 24), path));
            } else {
                files.insert(path);
            }
        }
    }
    files
}

/// A UDF image's partition and logical volume descriptors, found through
/// the anchor at sector 256, or `None` for an image without UDF.
fn udf_descriptors(image: &[u8]) -> Option<(&[u8], &[u8])> {
    let nsr = (16..32).any(|n| {
        let at = n * SECTOR + 1;
        image.get(at..at + 4) == Some(b"NSR0")
    });
    if !nsr {
        return None;
    }
    let anchor = &image[256 * SECTOR..257 * SECTOR];
    let vds = u32_at(anchor, 20) as usize;
    let sector = |n: usize| &image[(vds + n) * SECTOR..(vds + n + 1) * SECTOR];
    let find = |id: u8| (0..16).map(sector).find(|d| d[0] == id && d[1] == 0);
    Some((find(5)?, find(6)?))
}

/// The names of the ISO 9660 records, in every tree, that point past the
/// end the image's descriptor gives.
fn records_past_the_end(image: &[u8]) -> Vec<String> {
    let volume = u32_at(image, 16 * SECTOR + 80) as usize;
    let mut past = Vec::new();
    let mut stack: Vec<(usize, usize)> = (16..)
        .map(|n| &image[n * SECTOR..(n + 1) * SECTOR])
        .take_while(|d| d[0] != 255)
        .filter(|d| matches!(d[0], 1 | 2))
        .map(|d| (u32_at(d, 158) as usize, u32_at(d, 166) as usize))
        .collect();
    while let Some((extent, size)) = stack.pop() {
        for sector in image[extent * SECTOR..extent * SECTOR + size].chunks(SECTOR) {
            let mut at = 0;
            while at < SECTOR && sector[at] != 0 {
                let r = &sector[at..at + sector[at] as usize];
                at += r.len();
                let name = &r[33..33 + r[32] as usize];
                let (extent, size) = (u32_at(r, 2) as usize, u32_at(r, 10) as usize);
                if extent + size.div_ceil(SECTOR) > volume || (size == 0 && extent == volume) {
                    past.push(String::from_utf8_lossy(name).into_owned());
                }
                if r[25] & 2 != 0 && name != [0] && name != [1] {
                    stack.push((extent, size));
                }
            }
        }
    }
    past
}

/// The files `z` lists in the ISO 9660 side of an image, reading it as
/// ISO 9660 only.
fn iso_files_by(z: &str, image: &Path) -> BTreeSet<String> {
    let out = Command::new(z)
        .args(["l", "-tiso", "-slt"])
        .arg(image)
        .output()
        .unwrap();
    assert!(out.status.success(), "{z} l -tiso failed");
    // Windows 7-Zip ends lines with CRLF and separates folders with a
    // backslash.
    let text = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let (_, items) = text.split_once("----------").expect("a listing");
    items
        .split("\n\n")
        .filter_map(|item| {
            let field = |k: &str| {
                item.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .map(str::to_string)
            };
            let path = field("Path = ")?.replace('\\', "/");
            let folder = field("Folder = ").as_deref() == Some("+")
                || field("Attributes = ").is_some_and(|a| a.starts_with('D'));
            (!folder).then_some(path)
        })
        .collect()
}

/// The `7z` on the path and, when `HATCHZIP_P7ZIP` names one, an older
/// p7zip, which ignores what a UDF reader is told to skip.
fn sevenzips() -> Vec<String> {
    let mut all = vec!["7z".to_string()];
    all.extend(
        std::env::var("HATCHZIP_P7ZIP")
            .ok()
            .filter(|p| !p.is_empty()),
    );
    all.into_iter()
        .filter(|z| Command::new(z).output().is_ok())
        .collect()
}

/// A GNU ar archive of flat names.
fn ar_of(files: &Files) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    for (name, data) in files {
        out.extend(
            format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                format!("{name}/"),
                1_709_294_400,
                0,
                0,
                100644,
                data.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    out
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

/// Every file under `dir`, by its path with forward slashes.
fn files_in(dir: &Path) -> Files {
    let mut found = Files::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                found.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    found
}

/// Kills a run at `after-journal` once `after` one-unit batches got past it,
/// restores the archive, then extracts what the restored archive holds into
/// a second folder: together the two hold every file, each once.
fn crash_restore_extract(archive: &Path, files: &Files, after: u32) {
    crash_restore_extract_by(archive, files, after, Readers::All);
}

/// Which 7-Zips can read an image even before any restore.
#[derive(Clone, Copy, PartialEq)]
enum Readers {
    All,
    /// p7zip 17.05 reads no extended file entries.
    NotP7zip,
    /// No 7-Zip reads a UDF folder whose extents go on in a continuation.
    None,
}

/// [`crash_restore_extract`], with the 7-Zip checks `readers` allows.
fn crash_restore_extract_by(archive: &Path, files: &Files, after: u32, readers: Readers) {
    let out = archive.parent().unwrap().join("out");
    let after = after.to_string();
    let crashed = extract(
        archive,
        &out,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", &after),
        ],
    );
    assert!(
        aborted(&crashed),
        "after-journal#{after} should have crashed: {}",
        String::from_utf8_lossy(&crashed.stderr)
    );
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    assert_ok(&hatchzip(&["restore", a, "-o", o], &[]));
    for p in side_files(archive) {
        assert!(!p.exists(), "{} should be removed", p.display());
    }
    // A UDF partition ends inside the restored image, or older 7-Zip
    // finds the image cut short.
    let image = fs::read(archive).unwrap();
    if let Some((pd, _)) = udf_descriptors(&image) {
        let start = u32::from_le_bytes(pd[188..192].try_into().unwrap()) as usize;
        let blocks = u32::from_le_bytes(pd[192..196].try_into().unwrap()) as usize;
        assert!(
            (start + blocks) * SECTOR < image.len(),
            "after {after}: the partition runs past the restored image"
        );
    }
    let archive_copy = archive.with_extension("restored");
    fs::write(&archive_copy, &image).unwrap();
    // 7-Zip, where installed, reads the restored archive as a whole one,
    // and extracting it next to the files already out leaves them alone.
    let done = files_in(&out);
    let zs = match readers {
        Readers::All => sevenzips(),
        Readers::NotP7zip => vec!["7z".to_string()],
        Readers::None => Vec::new(),
    };
    for z in zs.into_iter().filter(|z| Command::new(z).output().is_ok()) {
        let t = Command::new(&z).args(["t", a]).output().unwrap();
        assert!(
            t.status.success(),
            "{z} t: {}",
            String::from_utf8_lossy(&t.stdout)
        );
        let next = archive.parent().unwrap().join("next");
        let _ = fs::remove_dir_all(&next);
        for (name, bytes) in &done {
            let path = next.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let x = Command::new(&z)
            .args(["x", "-y", a])
            .arg(format!("-o{}", next.display()))
            .output()
            .unwrap();
        assert!(
            x.status.success(),
            "{z} x: {}",
            String::from_utf8_lossy(&x.stdout)
        );
        let got = files_in(&next);
        for (name, bytes) in &done {
            assert!(
                got.get(name) == Some(bytes),
                "after {after}: {z} x changed {name}, which was already out"
            );
        }
        // p7zip on macOS writes names decomposed, so the rest is compared
        // by contents.
        let mut contents: Vec<&Vec<u8>> = got.values().collect();
        let mut expected: Vec<&Vec<u8>> = files.values().collect();
        contents.sort();
        expected.sort();
        assert!(
            contents == expected,
            "after {after}: {z} x next to the files already out is not the archive's files"
        );
    }
    let rest = archive.parent().unwrap().join("rest");
    assert_ok(&extract(archive, &rest, &[]));
    let left = files_in(&rest);
    // A reader that lists deleted records too finds only what is left, and
    // so does one reading only the ISO 9660 tree of an image with both.
    if udf_descriptors(&image).is_some() {
        let listed = udf_files_for_old_readers(&image);
        let left_names: BTreeSet<String> = left.keys().cloned().collect();
        assert!(
            listed == left_names,
            "after {after}: an old reader lists {listed:?}, but {left_names:?} are left"
        );
    }
    if image[16 * SECTOR + 1..16 * SECTOR + 6] == *b"CD001" {
        let left_names: BTreeSet<String> = left.keys().cloned().collect();
        for z in sevenzips() {
            let listed = iso_files_by(&z, archive_copy.as_path());
            assert!(
                listed == left_names,
                "after {after}: {z} -tiso lists {listed:?}, but {left_names:?} are left"
            );
        }
    }
    assert!(
        !done.is_empty() && !left.is_empty(),
        "after {after}: nothing was cut or kept"
    );
    for name in done.keys() {
        assert!(
            !left.contains_key(name),
            "{name} is both extracted and restored"
        );
    }
    let mut all = done;
    all.extend(left);
    assert!(all == *files, "the two halves are not the archive's files");
}

/// Few files so a kill lands between units, in folders so a restore has
/// folder records to keep, one empty.
fn disc_files() -> Files {
    let mut files = Files::new();
    files.insert("game/data/big.pak".into(), noise(300_000, 1));
    files.insert("game/data/small.pak".into(), noise(70_000, 2));
    files.insert(
        "game/config/settings.ini".into(),
        b"volume=7\n".repeat(2_000),
    );
    files.insert("game/empty.txt".into(), Vec::new());
    files.insert(
        "game/naïve résumé/日本語.txt".into(),
        "unicode names survive\n".into(),
    );
    files.insert("readme.txt".into(), b"read me\n".to_vec());
    files
}

#[test]
fn an_iso_resumes_after_a_kill() {
    let files = disc_files();
    crash_and_resume(
        |d| write(d, "game.iso", &iso_of(&files, Iso::default())),
        &files,
        &[1, 3],
    );
}

/// mkisofs records an empty file at a sector that holds another file's
/// data. With that data cut, bsdtar refuses to list past such a record.
#[test]
fn a_restored_iso_has_no_record_past_its_end() {
    let files = disc_files();
    let opts = Iso {
        empty_placed: true,
        ..Iso::default()
    };
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let image = iso_of(&files, opts);
        assert_eq!(records_past_the_end(&image), [""; 0]);
        let archive = write(tmp.path(), "game.iso", &image);
        crash_restore_extract(&archive, &files, after);
        let restored = fs::read(archive.with_extension("restored")).unwrap();
        assert!(restored.len() < image.len(), "nothing was cut");
        assert_eq!(records_past_the_end(&restored), [""; 0], "after {after}");
    }
}

#[test]
fn an_iso_with_folders_is_restored_at_every_kill_point() {
    let files = disc_files();
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &iso_of(&files, Iso::default()));
        crash_restore_extract(&archive, &files, after);
    }
}

#[test]
fn a_udf_image_resumes_after_a_kill() {
    let files = disc_files();
    crash_and_resume(|d| write(d, "game.iso", &udf_of(&files)), &files, &[1, 3]);
}

#[test]
fn a_udf_image_with_folders_is_restored_at_every_kill_point() {
    let files = disc_files();
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &udf_of(&files));
        crash_restore_extract(&archive, &files, after);
    }
}

#[test]
fn a_udf_image_with_folders_in_their_entries_is_restored() {
    let files = disc_files();
    // Reversed, the records kept move inside the entry, under its CRC.
    for reversed in [false, true] {
        for after in 1..4 {
            let tmp = TempDir::new().unwrap();
            let image = udf_at(
                &files,
                260,
                &[],
                Udf {
                    embed: true,
                    reversed,
                    ..Udf::default()
                },
            );
            let archive = write(tmp.path(), "game.iso", &image);
            crash_restore_extract(&archive, &files, after);
        }
    }
}

/// Enough files that a folder takes several blocks, with their data in the
/// reverse order of their names: a restore takes records from the front of
/// the folder, and the ones kept move into other blocks.
#[test]
fn a_udf_folder_restored_from_its_front_keeps_its_records_whole() {
    let files = many_files();
    for after in [1, 40, 100] {
        let tmp = TempDir::new().unwrap();
        let archive = write(
            tmp.path(),
            "game.iso",
            &udf_at(
                &files,
                260,
                &[],
                Udf {
                    reversed: true,
                    ..Udf::default()
                },
            ),
        );
        crash_restore_extract(&archive, &files, after);
    }
}

fn many_files() -> Files {
    let mut files = Files::new();
    for n in 0..120 {
        let name = format!("many/a file with a long name to fill blocks {n:03}.bin");
        files.insert(name, noise(3_000, n));
    }
    files.insert("readme.txt".into(), b"read me\n".to_vec());
    files
}

/// The same with extended file entries and long extents, as UDF 2.50
/// writes them, the records in their entries as well.
#[test]
fn a_udf_image_of_extended_entries_is_restored() {
    let extended = Udf {
        reversed: true,
        extended: true,
        ..Udf::default()
    };
    let files = many_files();
    for after in [1, 40, 100] {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &udf_at(&files, 260, &[], extended));
        crash_restore_extract_by(&archive, &files, after, Readers::NotP7zip);
    }
    let embedded = Udf {
        embed: true,
        ..extended
    };
    let files = disc_files();
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &udf_at(&files, 260, &[], embedded));
        crash_restore_extract_by(&archive, &files, after, Readers::NotP7zip);
    }
}

/// A folder whose later extents are in a continuation, which a restore
/// cuts in the entry (after 100) or inside the continuation (after 1 and
/// 40), in plain and extended entries.
#[test]
fn a_udf_folder_continued_in_a_second_list_is_restored() {
    let files = many_files();
    for extended in [false, true] {
        let opts = Udf {
            reversed: true,
            extended,
            continued: true,
            ..Udf::default()
        };
        for after in [1, 40, 100] {
            let tmp = TempDir::new().unwrap();
            let archive = write(tmp.path(), "game.iso", &udf_at(&files, 260, &[], opts));
            crash_restore_extract_by(&archive, &files, after, Readers::None);
        }
    }
}

/// A record already marked deleted, naming a file whose data a restore
/// cuts away, goes from its folder too: readers that ignore the mark
/// would list it.
#[test]
fn a_udf_record_already_deleted_goes_with_the_rest() {
    let files = disc_files();
    let opts = Udf {
        deleted: true,
        ..Udf::default()
    };
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &udf_at(&files, 260, &[], opts));
        crash_restore_extract(&archive, &files, after);
    }
}

/// Entries and folders in a UDF 2.50 metadata partition: a restore
/// rewrites its metadata file and the mirror alike.
#[test]
fn a_udf_metadata_partition_and_its_mirror_are_restored_alike() {
    let opts = Udf {
        reversed: true,
        extended: true,
        metadata: true,
        ..Udf::default()
    };
    let files = many_files();
    for after in [1, 40, 100] {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &udf_at(&files, 260, &[], opts));
        crash_restore_extract_by(&archive, &files, after, Readers::NotP7zip);
    }
    let embedded = Udf {
        embed: true,
        ..opts
    };
    let files = disc_files();
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &udf_at(&files, 260, &[], embedded));
        crash_restore_extract_by(&archive, &files, after, Readers::NotP7zip);
    }
}

/// A metadata partition whose mirror entry points at the data of files
/// still in the image, as a damaged or crafted image can: a restore must
/// not write folder records into them.
#[test]
fn a_restore_never_writes_a_mirror_over_a_file_left() {
    let opts = Udf {
        reversed: true,
        extended: true,
        metadata: true,
        ..Udf::default()
    };
    let files = many_files();
    let mut image = udf_at(&files, 260, &[], opts);
    // The mirror's entry at block 1 of the partition, its one long extent
    // moved to the first file's data, behind the metadata file (block 0)
    // and the mirror it had.
    let at = |b: usize| (260 + b) * SECTOR;
    let meta_len = u32_at(&image[at(0)..], 216) as usize / SECTOR;
    let first_data = (2 + 2 * meta_len) as u32;
    let mut entry = image[at(1)..at(2)].to_vec();
    entry[220..224].copy_from_slice(&le32(first_data));
    let crc_len = u16::from_le_bytes([entry[10], entry[11]]) as usize;
    tag(&mut entry, 266, 1, crc_len);
    put(&mut image, at(1), &entry);
    for after in [1, 40] {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &image);
        let out = tmp.path().join("out");
        let after = after.to_string();
        let crashed = extract(
            &archive,
            &out,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", &after),
            ],
        );
        assert!(
            aborted(&crashed),
            "after-journal#{after} should have crashed"
        );
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        assert_ok(&hatchzip(&["restore", a, "-o", o], &[]));
        let rest = tmp.path().join("rest");
        assert_ok(&extract(&archive, &rest, &[]));
        let mut all = files_in(&out);
        all.extend(files_in(&rest));
        assert!(
            all == files,
            "after {after}: a file left changed in the restore"
        );
    }
}

/// An image with both a UDF and an ISO 9660 tree, as `hdiutil makehybrid`
/// writes it: a reader of either tree finds only what is left. Runs where
/// hdiutil is.
#[test]
fn both_trees_of_a_bridge_image_are_restored() {
    let mut files = disc_files();
    files.retain(|name, _| name.is_ascii());
    for after in [1, 2] {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        for (name, bytes) in &files {
            let path = src.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let archive = tmp.path().join("game.iso");
        let made = Command::new("hdiutil")
            .args(["makehybrid", "-iso", "-joliet", "-udf", "-quiet", "-o"])
            .arg(&archive)
            .arg(&src)
            .status();
        let Ok(made) = made else {
            return;
        };
        assert!(made.success(), "hdiutil makehybrid failed");
        fs::remove_dir_all(&src).unwrap();
        crash_restore_extract(&archive, &files, after);
    }
}

/// `hdiutil makehybrid` writes a link's Rock Ridge `PX` but no `SL`, and
/// its target as the file's data. Beside UDF it is made from the UDF tree,
/// in place; in an image of ISO 9660 alone, from that data. Runs where
/// hdiutil is.
#[cfg(unix)]
#[test]
fn hdiutil_links_are_made() {
    for (how, keep) in [
        (&["-iso", "-udf"][..], false),
        (&["-iso", "-joliet"][..], true),
        (&["-iso"][..], true),
    ] {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("game")).unwrap();
        fs::write(src.join("game/pak.bin"), b"pak").unwrap();
        std::os::unix::fs::symlink("pak.bin", src.join("game/latest")).unwrap();
        let archive = tmp.path().join("game.iso");
        let made = Command::new("hdiutil")
            .arg("makehybrid")
            .args(how)
            .args(["-quiet", "-o"])
            .arg(&archive)
            .arg(&src)
            .status();
        let Ok(made) = made else {
            return;
        };
        assert!(made.success(), "hdiutil makehybrid failed");
        let out = tmp.path().join("out");
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
        if keep {
            args.push("--keep-archive");
        }
        assert_ok(&hatchzip(&args, &[]));
        assert_eq!(archive.exists(), keep, "{how:?}");
        let game = fs::read_dir(&out)
            .unwrap()
            .next()
            .expect("a folder")
            .unwrap()
            .path();
        let link = fs::read_dir(&game)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.is_symlink())
            .unwrap_or_else(|| panic!("{how:?}: no link"));
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("pak.bin"),
            "{how:?}"
        );
    }
}

#[test]
fn rock_ridge_without_names_takes_the_joliet_names() {
    let tmp = TempDir::new().unwrap();
    let mut files = Files::new();
    files.insert(
        "My Holiday Photos 2024 (final).txt".into(),
        b"sun\n".to_vec(),
    );
    files.insert("Albums/Beach Day.jpg".into(), noise(5_000, 3));
    let opts = Iso {
        rock_ridge_without_names: true,
        ..Iso::default()
    };
    let archive = write(tmp.path(), "photos.iso", &iso_of(&files, opts));
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(files_in(&out), files);
}

#[test]
fn bytes_that_are_no_file_are_refused_in_place() {
    let files = disc_files();
    let cases = [
        (
            "a boot image",
            Iso {
                boot_record: true,
                ..Iso::default()
            },
        ),
        (
            "32 KiB system area",
            Iso {
                mbr: true,
                ..Iso::default()
            },
        ),
        (
            "past the end of its volume",
            Iso {
                appended: 70_000,
                ..Iso::default()
            },
        ),
        (
            "associated files",
            Iso {
                associated: true,
                ..Iso::default()
            },
        ),
    ];
    for (says, opts) in cases {
        let tmp = TempDir::new().unwrap();
        let bytes = iso_of(&files, opts);
        let archive = write(tmp.path(), "game.iso", &bytes);
        let out = tmp.path().join("out");
        let refused = extract(&archive, &out, &[]);
        assert!(!refused.status.success(), "{says}: extracted in place");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(says), "{says}: {stderr}");
        assert!(
            fs::read(&archive).unwrap() == bytes,
            "{says}: the image changed"
        );
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        assert_ok(&hatchzip(
            &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
            &[],
        ));
        assert_eq!(files_in(&out), files, "{says}");
    }
}

fn ar_files() -> Files {
    let mut files = Files::new();
    for (i, len) in [300_000, 70_000, 5_001, 0, 12].into_iter().enumerate() {
        files.insert(format!("member{i}.bin"), noise(len, i as u64 + 1));
    }
    files
}

#[test]
fn an_ar_archive_resumes_after_a_kill() {
    let files = ar_files();
    for point in ["after-extract", "after-journal"] {
        for after in [1, 3] {
            let tmp = TempDir::new().unwrap();
            let archive = write(tmp.path(), "pkg.a", &ar_of(&files));
            let out = tmp.path().join("out");
            let after = after.to_string();
            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", point),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ],
            );
            assert!(aborted(&crashed), "{point}#{after} should have crashed");
            assert_ok(&extract(&archive, &out, &[]));
            assert_eq!(files_in(&out), files, "{point}#{after}");
            assert_consumed(&archive);
        }
    }
}

#[test]
fn an_ar_archive_is_restored_at_every_kill_point() {
    let files = ar_files();
    for after in 1..4 {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "pkg.a", &ar_of(&files));
        crash_restore_extract(&archive, &files, after);
    }
}

/// ECMA-167 path components: a parent, then a name.
#[cfg(unix)]
fn components(parent: bool, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    if parent {
        out.extend([3, 0, 0, 0]);
    }
    let id = dstring(name);
    out.extend([5, id.len() as u8, 0, 0]);
    out.extend(id);
    out
}

#[cfg(unix)]
fn link_in(out: &Path, path: &str) -> PathBuf {
    fs::read_link(out.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[cfg(unix)]
#[test]
fn udf_links_keep_their_targets_through_a_kill() {
    let files = disc_files();
    let links = [
        ("game/to_readme", components(true, "readme.txt")),
        ("game/plain", b"../readme.txt".to_vec()),
    ];
    let build = |d: &Path| write(d, "game.iso", &udf_with_links(&files, &links));
    for crash in [None, Some(1), Some(2), Some(3)] {
        let tmp = TempDir::new().unwrap();
        let archive = build(tmp.path());
        let out = tmp.path().join("out");
        if let Some(after) = crash {
            let after = after.to_string();
            let crashed = extract(
                &archive,
                &out,
                &[
                    ("HATCHZIP_BATCH_ENTRIES", "1"),
                    ("HATCHZIP_CRASH_AT", "after-extract"),
                    ("HATCHZIP_CRASH_AFTER", &after),
                ],
            );
            assert!(
                aborted(&crashed),
                "after-extract#{after} should have crashed"
            );
        }
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(link_in(&out, "game/to_readme"), Path::new("../readme.txt"));
        assert_eq!(link_in(&out, "game/plain"), Path::new("../readme.txt"));
        assert_consumed(&archive);
    }
}

/// Puts an ISO 9660 tree with Rock Ridge in front of a UDF image, as
/// `mkisofs -udf -R` writes them, with the folder `game` alone in it: each
/// name in `modes` with its permissions, and each of `links` with its
/// target, which UDF has as an empty file.
#[cfg(unix)]
fn with_rock_ridge(image: Vec<u8>, modes: &[(&str, u32)], links: &[(&str, &str)]) -> Vec<u8> {
    with_rock_ridge_behind(&[], image, modes, links)
}

/// [`with_rock_ridge`] with `before` in front of every record's fields, as
/// `mkisofs -XA` puts a CD-ROM XA disc's attributes there.
#[cfg(unix)]
fn with_rock_ridge_behind(
    before: &[u8],
    mut image: Vec<u8>,
    modes: &[(&str, u32)],
    links: &[(&str, &str)],
) -> Vec<u8> {
    let entry = |extent, size, flags, name: &[u8], su: &[u8]| {
        record(extent, size, flags, name, &[before, su].concat())
    };
    let px = |mode: u32| -> Vec<u8> {
        let mut e = [b"PX".to_vec(), vec![36, 1], both32(mode), both32(1)].concat();
        e.resize(36, 0);
        e
    };
    let nm = |name: &str| [b"NM", &[5 + name.len() as u8, 1, 0][..], name.as_bytes()].concat();
    let sl = |target: &str| {
        let n = target.len() as u8;
        [b"SL", &[7 + n, 1, 0, 0, n][..], target.as_bytes()].concat()
    };
    let (root, game) = (21, 22);
    let sp = [b"SP\x07\x01\xBE\xEF", &[before.len() as u8][..]].concat();
    let root_records = [
        entry(root, SECTOR, 2, &[0], &[sp, px(0o040755)].concat()),
        entry(root, SECTOR, 2, &[1], &px(0o040755)),
        entry(
            game,
            SECTOR,
            2,
            b"GAME",
            &[px(0o040750), nm("game")].concat(),
        ),
    ];
    let mut records = vec![
        entry(game, SECTOR, 2, &[0], &px(0o040750)),
        entry(root, SECTOR, 2, &[1], &px(0o040755)),
    ];
    for (n, (name, mode)) in modes.iter().enumerate() {
        let su = [px(0o100000 | mode), nm(name)].concat();
        records.push(entry(0, 0, 0, format!("F{n};1").as_bytes(), &su));
    }
    for (n, (name, target)) in links.iter().enumerate() {
        let su = [px(0o120777), nm(name), sl(target)].concat();
        records.push(entry(0, 0, 0, format!("L{n};1").as_bytes(), &su));
    }
    // The recognition sequence moves behind the ISO 9660 descriptors.
    let sequence = image[16 * SECTOR..19 * SECTOR].to_vec();
    let sectors = image.len() / SECTOR;
    for (at, kind) in [(16, 1), (17, 255)] {
        let mut d = vec![0u8; SECTOR];
        d[0] = kind;
        d[1..6].copy_from_slice(b"CD001");
        d[6] = 1;
        d[80..88].copy_from_slice(&both32(sectors as u32));
        d[128..132].copy_from_slice(&both16(SECTOR as u16));
        d[156..190].copy_from_slice(&record(root, SECTOR, 2, &[0], &[]));
        put(&mut image, at * SECTOR, &d);
    }
    put(&mut image, 18 * SECTOR, &sequence);
    put(&mut image, root * SECTOR, &root_records.concat());
    put(&mut image, game * SECTOR, &records.concat());
    image
}

/// mkisofs writes a link into its UDF tree as an empty file, and every file
/// read-only: only the Rock Ridge tree beside it has the link and the
/// permissions.
#[cfg(unix)]
#[test]
fn links_only_rock_ridge_has_are_made_from_a_udf_image() {
    let tool = noise(20_000, 5);
    let files = Files::from([
        ("game/run".to_string(), tool.clone()),
        ("game/pak.bin".into(), noise(50_000, 6)),
        ("game/empty".into(), Vec::new()),
        ("game/latest".into(), Vec::new()),
        ("game/a_b".into(), Vec::new()),
    ]);
    // UDF has `_` for the `:`.
    let links = [("latest", "run"), ("a:b", "pak.bin")];
    let image = with_rock_ridge(udf_of(&files), &[("run", 0o755), ("empty", 0o644)], &links);
    for crash in [None, Some("0"), Some("1")] {
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &image);
        let out = tmp.path().join("out");
        if let Some(after) = crash {
            let env = [
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", "after-journal"),
                ("HATCHZIP_CRASH_AFTER", after),
            ];
            assert!(aborted(&extract(&archive, &out, &env)), "crash {after}");
        }
        assert_ok(&extract(&archive, &out, &[]));
        assert_eq!(link_in(&out, "game/latest"), Path::new("run"));
        assert_eq!(link_in(&out, "game/a_b"), Path::new("pak.bin"));
        assert_eq!(fs::read(out.join("game/run")).unwrap(), tool);
        assert_eq!(fs::read(out.join("game/empty")).unwrap(), b"");
        let bits = |p: &str| mode(&fs::metadata(out.join(p)).unwrap()).map(|m| m & 0o777);
        assert_eq!(bits("game/run"), Some(0o755));
        assert_eq!(bits("game"), Some(0o750));
        assert_consumed(&archive);
    }
}

/// A link with no place in the UDF tree would go with the image.
#[cfg(unix)]
#[test]
fn a_link_the_udf_tree_does_not_list_is_refused_in_place() {
    let files = Files::from([("game/pak.bin".to_string(), noise(50_000, 6))]);
    let image = with_rock_ridge(udf_of(&files), &[], &[("latest", "pak.bin")]);
    let tmp = TempDir::new().unwrap();
    let archive = write(tmp.path(), "game.iso", &image);
    let refused = extract(&archive, &tmp.path().join("out"), &[]);
    assert!(!refused.status.success(), "extracted");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("Rock Ridge"), "{stderr}");
    assert!(fs::read(&archive).unwrap() == image, "the image changed");
}

/// The offset of `field`, which the image holds once.
#[cfg(unix)]
fn once(image: &[u8], field: &[u8]) -> usize {
    let mut at = image.windows(field.len()).enumerate();
    let found = at.find(|(_, w)| *w == field).expect("not in the image").0;
    assert!(!at.any(|(_, w)| w == field), "in the image twice");
    found
}

/// A Rock Ridge `CE`, 28 bytes, that points at a continuation longer than
/// any image may have.
#[cfg(unix)]
fn malformed_continuation() -> Vec<u8> {
    [b"CE\x1C\x01".to_vec(), both32(23), both32(0), both32(5000)].concat()
}

/// `mkisofs -udf -R` leaves the target of a link to the Rock Ridge fields
/// alone. Once they can't be read the link is not an empty file, which is
/// what UDF has: the run says which link it is, and touches nothing.
#[cfg(unix)]
#[test]
fn a_link_whose_rock_ridge_target_is_lost_is_refused() {
    // Its `SL` is as long as a `CE`, which one of the cases puts there.
    let target = "../bin/a-tool-of-mine";
    let files = Files::from([
        ("game/pak.bin".to_string(), noise(50_000, 6)),
        ("game/latest".into(), Vec::new()),
        ("game/fine".into(), Vec::new()),
    ]);
    let links = [("latest", target), ("fine", "pak.bin")];
    let good = with_rock_ridge(udf_of(&files), &[], &links);
    let field = [&b"SL\x1C\x01\0\0\x15"[..], target.as_bytes()].concat();
    let sl = once(&good, &field);
    let cases: [(&str, usize, &[u8]); 5] = [
        ("runs past its record", sl + 2, &[200]),
        ("is gone", sl, b"ZZ"),
        ("holds a name longer than itself", sl + 6, &[200]),
        ("goes on in a field that is not there", sl + 4, &[1]),
        (
            "lies in a malformed continuation",
            sl,
            &malformed_continuation(),
        ),
    ];
    for (what, at, bytes) in cases {
        let mut image = good.clone();
        put(&mut image, at, bytes);
        for keep in [false, true] {
            let tmp = TempDir::new().unwrap();
            let archive = write(tmp.path(), "game.iso", &image);
            let out = tmp.path().join("out");
            let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
            let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
            args.extend(keep.then_some("--keep-archive"));
            let refused = hatchzip(&args, &[]);
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert!(!refused.status.success(), "{what}, keep {keep}: extracted");
            assert!(
                stderr.contains("'game/latest' is a link"),
                "{what}: {stderr}"
            );
            assert!(!out.exists(), "{what}, keep {keep}: wrote something");
            assert!(fs::read(&archive).unwrap() == image, "{what}: it changed");
        }
    }
}

/// Where the fields lost don't say whether they were a link's, extracting in
/// place is refused, and a run that keeps the image still makes the links
/// that can be read.
#[cfg(unix)]
#[test]
fn rock_ridge_that_cannot_all_be_read_is_refused_in_place() {
    // Its `NM` is as long as a `CE`.
    let long = "a-file-with-a-long-name";
    let tool = noise(20_000, 5);
    let files = Files::from([
        (format!("game/{long}"), tool.clone()),
        ("game/pak.bin".into(), noise(50_000, 6)),
        ("game/empty".into(), Vec::new()),
        ("game/latest".into(), Vec::new()),
    ]);
    let modes = [(long, 0o755), ("empty", 0o644)];
    let good = with_rock_ridge(udf_of(&files), &modes, &[("latest", "pak.bin")]);
    let nm = once(&good, &[&b"NM\x1C\x01\0"[..], long.as_bytes()].concat());
    // In front of its name, the 36 bytes of the empty file's `PX`.
    let px = once(&good, b"NM\x0A\x01\0empty") - 36;
    let cases: [(&str, usize, &[u8]); 2] = [
        ("a continuation is malformed", nm, &malformed_continuation()),
        ("an empty file's fields run past it", px + 2, &[200]),
    ];
    for (what, at, bytes) in cases {
        let mut image = good.clone();
        put(&mut image, at, bytes);
        let tmp = TempDir::new().unwrap();
        let archive = write(tmp.path(), "game.iso", &image);
        let out = tmp.path().join("out");
        let refused = extract(&archive, &out, &[]);
        assert!(!refused.status.success(), "{what}: extracted");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("Rock Ridge"), "{what}: {stderr}");
        assert!(stderr.contains("--keep-archive"), "{what}: {stderr}");
        assert!(!out.exists(), "{what}: wrote something");
        let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
        assert_ok(&hatchzip(
            &["extract", a, "-o", o, "--keep-archive", "--yes"],
            &[],
        ));
        assert_eq!(link_in(&out, "game/latest"), Path::new("pak.bin"), "{what}");
        assert_eq!(fs::read(out.join("game").join(long)).unwrap(), tool);
        assert_eq!(fs::read(out.join("game/empty")).unwrap(), b"");
        assert!(fs::read(&archive).unwrap() == image, "{what}: it changed");
    }
}

/// On a CD-ROM XA disc 14 bytes of attributes come before the Rock Ridge
/// fields, and hid them: every link came out as an empty file.
#[cfg(unix)]
#[test]
fn links_of_an_xa_disc_are_made() {
    let files = Files::from([
        ("game/pak.bin".to_string(), noise(50_000, 6)),
        ("game/latest".into(), Vec::new()),
    ]);
    let xa = b"\0\0\0\0\x0D\x55XA\0\0\0\0\0\0";
    let modes = [("pak.bin", 0o640)];
    let image = with_rock_ridge_behind(xa, udf_of(&files), &modes, &[("latest", "pak.bin")]);
    let tmp = TempDir::new().unwrap();
    let archive = write(tmp.path(), "game.iso", &image);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(link_in(&out, "game/latest"), Path::new("pak.bin"));
    let pak = out.join("game/pak.bin");
    assert_eq!(fs::read(&pak).unwrap(), files["game/pak.bin"]);
    assert_eq!(
        mode(&fs::metadata(&pak).unwrap()).map(|m| m & 0o777),
        Some(0o640)
    );
    assert_consumed(&archive);
}

#[test]
fn a_udf_link_with_no_readable_target_is_refused() {
    let files = disc_files();
    let links = [("game/broken", vec![0, 0, 0, 0])];
    let tmp = TempDir::new().unwrap();
    let bytes = udf_with_links(&files, &links);
    let archive = write(tmp.path(), "game.iso", &bytes);
    let out = tmp.path().join("out");
    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success(), "extracted");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("broken"), "{stderr}");
    assert!(fs::read(&archive).unwrap() == bytes, "the image changed");
}

#[test]
fn an_interleaved_file_is_refused_even_kept() {
    let files = disc_files();
    let tmp = TempDir::new().unwrap();
    let opts = Iso {
        interleaved: true,
        ..Iso::default()
    };
    let bytes = iso_of(&files, opts);
    let archive = write(tmp.path(), "game.iso", &bytes);
    let out = tmp.path().join("out");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    for keep in [false, true] {
        let mut args = vec!["extract", a, "-o", o, "--keep-free", "0", "--yes"];
        if keep {
            args.push("--keep-archive");
        }
        let refused = hatchzip(&args, &[]);
        assert!(!refused.status.success(), "keep {keep}: extracted");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains("interleaved"), "{stderr}");
        assert!(fs::read(&archive).unwrap() == bytes, "the image changed");
    }
}

#[test]
fn a_udf_partition_around_the_anchor_is_refused_in_place() {
    let mut files = Files::new();
    files.insert("a.bin".into(), noise(60_000, 4));
    files.insert("b.bin".into(), noise(50_000, 5));
    let tmp = TempDir::new().unwrap();
    let bytes = udf_at(&files, 40, &[], Udf::default());
    let archive = write(tmp.path(), "game.iso", &bytes);
    let out = tmp.path().join("out");
    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success(), "extracted in place");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("anchor"), "{stderr}");
    assert!(fs::read(&archive).unwrap() == bytes, "the image changed");
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    assert_ok(&hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    ));
    assert_eq!(files_in(&out), files);
}

#[test]
fn a_file_only_in_joliet_is_refused_in_place() {
    check_unlisted_joliet_file(false);
}

#[test]
fn a_file_only_in_a_second_joliet_tree_is_refused_in_place() {
    check_unlisted_joliet_file(true);
}

fn check_unlisted_joliet_file(second: bool) {
    let sec = 2048usize;
    let mut bytes = vec![0u8; 26 * sec];
    let desc = |kind: u8, root: u32, joliet: bool| {
        let mut s = vec![0u8; sec];
        s[0] = kind;
        s[1..6].copy_from_slice(b"CD001");
        s[6] = 1;
        if kind != 255 {
            put(&mut s, 80, &both32(26));
            if joliet {
                s[88..91].copy_from_slice(b"%/E");
            }
            s[128..130].copy_from_slice(&le16(sec as u16));
            s[130..132].copy_from_slice(&(sec as u16).to_be_bytes());
            let r = record(root as usize, sec, 2, &[0], &[]);
            put(&mut s, 156, &r);
        }
        s
    };
    put(&mut bytes, 16 * sec, &desc(1, 20, false));
    put(&mut bytes, 17 * sec, &desc(2, 21, true));
    put(&mut bytes, 18 * sec, &desc(255, 0, false));
    if second {
        // Put a Joliet tree with no files before the one with the extra file.
        bytes.copy_within(17 * sec..19 * sec, 18 * sec);
        put(&mut bytes, 17 * sec, &desc(2, 22, true));
        let mut empty = record(22, sec, 2, &[0], &[]);
        empty.extend(record(22, sec, 2, &[1], &[]));
        put(&mut bytes, 22 * sec, &empty);
    }

    let dot_su = [b'S', b'P', 7, 1, 0xBE, 0xEF, 0];
    let mut nm = vec![b'N', b'M', 10, 1, 0];
    nm.extend_from_slice(b"a.txt");
    let mut pd = record(20, sec, 2, &[0], &dot_su);
    pd.extend(record(20, sec, 2, &[1], &[]));
    pd.extend(record(24, 6, 0, b"A.TXT;1", &nm));
    put(&mut bytes, 20 * sec, &pd);
    put(&mut bytes, 24 * sec, b"shared");

    let mut jd = record(21, sec, 2, &[0], &[]);
    jd.extend(record(21, sec, 2, &[1], &[]));
    for (name, sector, data) in [
        ("hidden.txt;1", 23usize, &b"note"[..]),
        ("a.txt;1", 24, b"shared"),
    ] {
        let enc: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
        jd.extend(record(sector, data.len(), 0, &enc, &[]));
        put(&mut bytes, sector * sec, data);
    }
    put(&mut bytes, 21 * sec, &jd);

    let tmp = TempDir::new().unwrap();
    let archive = write(tmp.path(), "two-tree.iso", &bytes);
    let out = tmp.path().join("out");
    let refused = extract(&archive, &out, &[]);
    assert!(!refused.status.success(), "extracted in place");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("names list"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), bytes);

    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    assert_ok(&hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    ));
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"shared");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

/// Between an image's files and in the last sector of each lie bytes no
/// file names, and `cleanup` never calls such an archive extracted.
#[test]
fn cleanup_does_not_vouch_for_bytes_between_files() {
    let tmp = TempDir::new().unwrap();
    let files = Files::from([("a.txt".to_string(), b"text".to_vec())]);
    let mut image = iso_of(&files, Iso::default());
    let at = image.windows(4).rposition(|w| w == b"text").unwrap();
    image[at + 100..at + 1_100].copy_from_slice(&noise(1_000, 9));
    let archive = write(tmp.path(), "game.iso", &image);
    set_mtime(&archive, 1_700_000_000);
    fs::write(tmp.path().join("a.txt"), b"text").unwrap();
    fs::create_dir_all(tmp.path().join(EMPTY_DIR)).unwrap();
    let out = hatchzip(&["cleanup", tmp.path().to_str().unwrap(), "--json"], &[]);
    assert_ok(&out);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["archives"][0]["removable"], false, "{v}");
    assert_eq!(v["archives"][0]["reason"], "unlisted", "{v}");
}
