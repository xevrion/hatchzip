//! File systems inside a UDIF image. Each blkx table describes one partition.
//! Probe its bytes, since the partition names in the plist are only labels.

use std::collections::HashSet;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use apfs::ApfsVolume;
use hfsplus::HfsVolume;

use super::dmg::Disk;
use super::storage::{Reader, Storage};
use super::{
    Damaged, Format, Item, Kind, Opened, Sink, Unit, Worker, read_at_offset, safe_unix_path,
};
use crate::fsutil;

pub const NAME: &str = "dmg";
const MAX_BYTES: u64 = 1 << 40;
const MAX_BUFFER: u64 = 128 << 20;
const MAX_ENTRIES: usize = 4_000_000;

// Encrypted images wrap the UDIF itself. Version 1 ends in cdsaencr,
// version 2 starts with encrcdsa instead.
fn encrypted(head: &[u8], tail: &[u8]) -> bool {
    head.starts_with(b"encrcdsa") || tail.ends_with(b"cdsaencr")
}

pub fn matches(storage: &Storage, head: &[u8]) -> Result<bool> {
    let mut trailer = [0; 512];
    let tail = if storage.original_len() <= 512 {
        head
    } else {
        read_at_offset(storage, storage.original_len() - 512, &mut trailer)?;
        &trailer
    };
    let udif = tail.len() == 512 && tail.starts_with(b"koly\0\0\0\x04\0\0\x02\0");
    // The same trailer fits in a ZIP comment.
    Ok((udif || encrypted(head, tail)) && !super::ends_as_a_zip(storage))
}

struct Partition<'a> {
    disk: &'a mut Disk<Reader>,
    start: u64,
    len: u64,
    pos: u64,
}

impl Read for Partition<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.len.saturating_sub(self.pos).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.disk.seek(SeekFrom::Start(self.start + self.pos))?;
        let n = self.disk.read(&mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Partition<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
        }
        .context("invalid partition offset")
        .map_err(io::Error::other)?;
        Ok(self.pos)
    }
}

#[derive(Clone, Copy)]
struct Source {
    start: u64,
    len: u64,
    // HFS+ occupies its partition. APFS can hold several volumes.
    slot: Option<usize>,
}

impl Source {
    fn partition(self, disk: &mut Disk<Reader>) -> Partition<'_> {
        Partition {
            disk,
            start: self.start,
            len: self.len,
            pos: 0,
        }
    }
    fn open(self, disk: &mut Disk<Reader>) -> Result<Volume<'_>> {
        let part = self.partition(disk);
        Ok(match self.slot {
            None => {
                let mut fs = HfsVolume::open(part)?;
                fs.set_max_in_memory(Some(MAX_BUFFER));
                Volume::Hfs(Box::new(fs))
            }
            Some(slot) => {
                let mut fs = ApfsVolume::open_volume(part, slot)?;
                fs.set_max_in_memory(Some(MAX_BUFFER));
                Volume::Apfs(Box::new(fs))
            }
        })
    }
}

fn sources(disk: &mut Disk<Reader>) -> Result<Vec<Source>> {
    ensure!(
        disk.len() <= MAX_BYTES,
        "the disk image expands to more than 1 TiB"
    );
    ensure!(
        disk.partitions.len() <= 256,
        "too many disk image partitions"
    );
    let mut sources = Vec::new();
    for (first, count) in disk.partitions.clone() {
        let src = Source {
            start: first * 512,
            len: count * 512,
            slot: None,
        };
        if src.len < 1536 {
            continue;
        }
        let mut part = src.partition(disk);
        let mut header = [0; 1536];
        part.read_exact(&mut header)?;
        if &header[32..36] == b"NXSB" {
            part.rewind()?;
            for entry in ApfsVolume::volumes(&mut part)? {
                ensure!(
                    !entry.details?.encrypted,
                    "encrypted APFS volumes are not supported. Decrypt the image first"
                );
                sources.push(Source {
                    slot: Some(entry.index),
                    ..src
                });
            }
        } else if matches!(&header[1024..1026], b"H+" | b"HX") {
            sources.push(src);
        }
        ensure!(sources.len() <= 256, "too many disk image volumes");
    }
    ensure!(
        !sources.is_empty(),
        "this disk image has no HFS+ or APFS volume"
    );
    Ok(sources)
}

enum Volume<'a> {
    Hfs(Box<HfsVolume<Partition<'a>>>),
    Apfs(Box<ApfsVolume<Partition<'a>>>),
}

struct Node {
    id: u64,
    name: String,
    mode: u16,
    size: u64,
    modified: i64,
    kind: Kind,
    compressed: bool,
}

impl Volume<'_> {
    fn children(&mut self, id: u64, remaining: usize) -> Result<Vec<Node>> {
        match self {
            Self::Hfs(fs) => {
                let entries = fs.list_directory_by_id(id as u32)?;
                ensure!(entries.len() <= remaining, "too many files in disk image");
                entries
                    .into_iter()
                    .map(|e| {
                        let s = fs.stat_by_id(e.cnid)?;
                        Ok(Node {
                            id: e.cnid.into(),
                            name: hfsplus::catalog::name_to_path_component(&e.name_str()?),
                            mode: s.permissions.mode,
                            size: s.size,
                            modified: i64::from(s.modify_date) - 2_082_844_800,
                            kind: match s.kind {
                                hfsplus::EntryKind::Directory => Kind::Dir,
                                hfsplus::EntryKind::Symlink => Kind::Symlink,
                                hfsplus::EntryKind::File => Kind::File,
                            },
                            compressed: s.compression.is_some(),
                        })
                    })
                    .collect()
            }
            Self::Apfs(fs) => {
                let entries = fs.list_directory_by_oid(id)?;
                ensure!(entries.len() <= remaining, "too many files in disk image");
                entries
                    .into_iter()
                    .map(|e| {
                        let s = fs.stat_by_oid(e.oid)?;
                        Ok(Node {
                            id: e.oid,
                            name: e.name_str()?.into(),
                            mode: s.mode,
                            size: s.size,
                            modified: s.modify_time.div_euclid(1_000_000_000),
                            kind: match s.kind {
                                apfs::EntryKind::Directory => Kind::Dir,
                                apfs::EntryKind::Symlink => Kind::Symlink,
                                apfs::EntryKind::File => Kind::File,
                            },
                            compressed: s.compression.is_some(),
                        })
                    })
                    .collect()
            }
        }
    }

    fn extract(&mut self, id: u64, item: &Item, sink: &mut dyn Sink) -> Result<()> {
        if item.kind == Kind::Dir {
            return sink.item(item, &mut io::empty());
        }
        // Use catalog identities throughout. A link yields its target bytes,
        // and a renamed output path never selects a different source file.
        if item.size <= 1 << 20 || item.kind == Kind::Symlink {
            let data = match self {
                Self::Hfs(fs) => fs.read_file_by_id(id as u32)?,
                Self::Apfs(fs) => fs.read_file_by_oid(id)?,
            };
            ensure!(
                data.len() as u64 == item.size,
                "wrong file size in disk image"
            );
            return sink.item(item, &mut Cursor::new(data));
        }
        // The file-system writers handle overflow extents and decmpfs. Feed
        // the sink through a bounded pipe instead of buffering a large file.
        std::thread::scope(|scope| {
            let (mut reader, mut writer) = io::pipe().context("opening a disk image stream")?;
            let producer = std::thread::Builder::new()
                .spawn_scoped(scope, move || -> Result<u64> {
                    Ok(match self {
                        Self::Hfs(fs) => fs.read_file_to_by_id(id as u32, writer)?,
                        Self::Apfs(fs) => fs.read_file_to_by_oid(id, &mut writer)?,
                    })
                })
                .context("starting the disk image reader")?;
            let result = sink.item(item, &mut reader);
            // A cancelled extraction must wake a writer waiting for space.
            drop(reader);
            let written = producer
                .join()
                .map_err(|_| anyhow::anyhow!("disk image reader stopped"))?;
            result?;
            ensure!(written? == item.size, "wrong file size in disk image");
            Ok(())
        })
    }
}

struct Image {
    storage: Arc<Storage>,
    volumes: Vec<(Source, Vec<u64>)>,
}

pub fn open(storage: &Arc<Storage>) -> Result<Opened> {
    let mut head = [0; 8];
    read_at_offset(storage, 0, &mut head)?;
    let mut end = [0; 8];
    read_at_offset(storage, storage.original_len().saturating_sub(8), &mut end)?;
    if encrypted(&head, &end) {
        bail!(
            "encrypted DMG images are not supported. Decrypt the image first. Nothing was modified"
        )
    }
    let mut disk = Disk::open(storage.reader(None)).map_err(|e| {
        Damaged(anyhow::anyhow!(
            "can't read this DMG: {e:#}. Nothing was modified"
        ))
    })?;
    let sources = sources(&mut disk)?;
    let mut volumes = Vec::new();
    let mut items = Vec::new();
    let mut bytes = 0u64;
    let mut names = 0usize;
    for (index, source) in sources.iter().enumerate() {
        let prefix = if sources.len() > 1 {
            format!("Volume {}/", index + 1)
        } else {
            String::new()
        };
        let mut volume = source.open(&mut disk)?;
        let mut entries = Vec::new();
        // Both file systems give their root directory ID 2.
        let mut dirs = vec![(2, String::new())];
        let mut seen = HashSet::new();
        while let Some((id, parent)) = dirs.pop() {
            ensure!(seen.insert(id), "directory cycle in disk image");
            for node in volume.children(id, MAX_ENTRIES - items.len())? {
                // HFS+ stores hard-link backing records in two reserved root
                // directories, one named with leading NULs. An empty store is
                // metadata. Never emit a hard link as an empty regular file.
                if id == 2
                    && node.kind == Kind::Dir
                    && matches!(
                        node.name.as_str(),
                        "\0\0\0\0HFS+ Private Data" | ".HFS+ Private Directory Data\r"
                    )
                    && let Volume::Hfs(fs) = &mut volume
                {
                    ensure!(
                        fs.list_directory_by_id(node.id as u32)?.is_empty(),
                        "HFS+ hard links in disk images are not supported"
                    );
                    continue;
                }
                ensure!(
                    !matches!(node.name.as_str(), "" | "." | "..") && !node.name.contains('/'),
                    "invalid name in disk image"
                );
                let path = format!("{parent}{}", node.name);
                names += path.len();
                ensure!(
                    path.len() <= 4096 && names <= 256 << 20,
                    "too much path data in disk image"
                );
                let dest = safe_unix_path(&format!("{prefix}{path}"))
                    .context("unsafe path in disk image; extraction refused")?;
                ensure!(
                    matches!(node.mode & 0o170000, 0 | 0o040000 | 0o100000 | 0o120000),
                    "device, pipe or socket in disk image"
                );
                let size = if node.kind == Kind::Dir {
                    dirs.push((node.id, format!("{path}/")));
                    0
                } else {
                    node.size
                };
                if node.compressed || node.kind == Kind::Symlink {
                    ensure!(
                        size <= MAX_BUFFER,
                        "compressed file or link too large in disk image"
                    );
                }
                bytes = bytes
                    .checked_add(size)
                    .filter(|n| *n <= MAX_BYTES)
                    .context("disk image files exceed 1 TiB")?;
                items.push(Item {
                    path: dest,
                    kind: node.kind,
                    size,
                    mode: Some(u32::from(node.mode & 0o7777)),
                    mtime: fsutil::from_epoch_secs(node.modified),
                });
                entries.push(node.id);
            }
        }
        volumes.push((*source, entries));
    }
    Ok(Opened {
        name: NAME,
        format: Box::new(Image {
            storage: storage.clone(),
            volumes,
        }),
        units: vec![Unit {
            start: 0,
            key: 0,
            items,
            encrypted: false,
        }],
        tail_start: storage.original_len(),
    })
}

impl Format for Image {
    fn worker(&self, _threads: u32) -> Result<Box<dyn Worker + '_>> {
        Ok(Box::new(self))
    }
    fn refuses_in_place(&self) -> Option<String> {
        Some(
            "a DMG needs its disk metadata until the last file is out, so the image must be kept"
                .into(),
        )
    }
}

impl Worker for &Image {
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()> {
        let mut disk = Disk::open(self.storage.reader(None))?;
        let mut items = unit.items.iter();
        for (source, entries) in &self.volumes {
            let mut volume = source.open(&mut disk)?;
            for &id in entries {
                let item = items.next().context("missing disk image item")?;
                volume
                    .extract(id, item, sink)
                    .with_context(|| format!("can't extract '{}'", item.path.display()))?;
            }
        }
        Ok(())
    }
}
