//! The first local ZIP header holds the generation and SHA-256 of the
//! journal. Prepare the next slot before writing the journal, then retire
//! the old slot before releasing any source. A kill between those flushes
//! leaves either journal recoverable. No later batch can use the old slot.
use crate::platform;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::{fs::File, path::Path};

const TAG: u16 = 0x485a;
const SLOT: usize = 52;
pub(super) const WIDTH: usize = SLOT * 2;
type Bytes = [u8; SLOT];

#[derive(Clone, Copy, Default)]
pub(super) struct Head {
    pub generation: u64,
    pub len: u64,
    pub hash: [u8; 32],
}

fn encode(head: Head) -> Bytes {
    let mut b = [0; SLOT];
    b[..8].copy_from_slice(&head.generation.to_le_bytes());
    b[8..16].copy_from_slice(&head.len.to_le_bytes());
    b[16..48].copy_from_slice(&head.hash);
    let crc = crc32fast::hash(&b[..48]);
    b[48..].copy_from_slice(&crc.to_le_bytes());
    b
}

pub(super) fn extra(buf: &mut Vec<u8>, head: Head) {
    buf.extend_from_slice(&TAG.to_le_bytes());
    buf.extend_from_slice(&(WIDTH as u16).to_le_bytes());
    buf.extend_from_slice(&encode(head));
    buf.extend_from_slice(&[0; SLOT]);
}

pub(super) fn position(file: &File) -> Result<u64> {
    let mut fixed = [0; 30];
    platform::read_exact_at(file, &mut fixed, 0)
        .context("The archive is shorter than its first header")?;
    let n = u16::from_le_bytes([fixed[26], fixed[27]]);
    let extra = u16::from_le_bytes([fixed[28], fixed[29]]);
    if &fixed[..4] != b"PK\x03\x04" || usize::from(extra) < WIDTH + 4 {
        bail!("The first ZIP header is damaged. Nothing was cut");
    }
    let offset = 30 + u64::from(n) + u64::from(extra) - WIDTH as u64;
    let mut tag = [0; 4];
    platform::read_exact_at(file, &mut tag, offset - 4)
        .context("The archive is shorter than its first header")?;
    if tag[..2] != TAG.to_le_bytes() || tag[2..] != (WIDTH as u16).to_le_bytes() {
        bail!("The archive does not hold its journal checkpoint. Nothing was cut");
    }
    Ok(offset)
}

fn slots(file: &File) -> Result<(u64, [Bytes; 2])> {
    let at = position(file)?;
    let mut pair = [[0; SLOT]; 2];
    platform::read_exact_at(file, &mut pair[0], at)
        .context("The archive is shorter than its checkpoint")?;
    platform::read_exact_at(file, &mut pair[1], at + SLOT as u64)
        .context("The archive is shorter than its checkpoint")?;
    Ok((at, pair))
}

fn mismatch() -> anyhow::Error {
    anyhow::anyhow!(
        "The journal may be older than the archive or its checksum changed. Keep both files: nothing was cut"
    )
}

pub(super) fn recover(file: &File, bytes: &mut Vec<u8>) -> Result<u64> {
    let (_, pair) = slots(file)?;
    let mut selected = None;
    for b in pair {
        if b == [0; SLOT] {
            continue;
        }
        if b[48..] != crc32fast::hash(&b[..48]).to_le_bytes() {
            return Err(mismatch());
        }
        let generation = u64::from_le_bytes(b[..8].try_into()?);
        let len = usize::try_from(u64::from_le_bytes(b[8..16].try_into()?))?;
        if let Some(prefix) = bytes.get(..len)
            && Sha256::digest(prefix)[..] == b[16..48]
            && (len == bytes.len() || pair.iter().all(|slot| *slot != [0; SLOT]))
        {
            selected = selected.max(Some((generation, len)));
        }
    }
    let (generation, len) = selected.ok_or_else(mismatch)?;
    bytes.truncate(len);
    Ok(generation)
}

pub(super) fn check(file: &File, head: Head) -> Result<()> {
    if !slots(file)?.1.contains(&encode(head)) {
        return Err(mismatch());
    }
    Ok(())
}

pub(super) struct Pending<'a> {
    file: &'a File,
    old: u64,
}
impl<'a> Pending<'a> {
    pub fn prepare(file: &'a File, old: Head, next: Head) -> Result<Self> {
        let (at, pair) = slots(file)?;
        let i = pair
            .iter()
            .position(|b| *b == encode(old))
            .ok_or_else(mismatch)?;
        platform::write_all_at(file, &encode(next), at + ((1 - i) * SLOT) as u64)?;
        file.sync_all().context("preparing the pack checkpoint")?;
        crate::engine::crash_point("pack-checkpoint-prepared");
        Ok(Self {
            file,
            old: at + (i * SLOT) as u64,
        })
    }
    pub fn commit(self) -> Result<()> {
        crate::engine::crash_point("pack-checkpoint-written");
        platform::write_all_at(self.file, &[0; SLOT], self.old)?;
        self.file
            .sync_all()
            .context("committing the pack checkpoint")
    }
}

pub(super) fn has_header(file: &File) -> Result<bool> {
    match file.metadata()?.len() {
        0 => Ok(false),
        22 => {
            let mut end = [0; 22];
            platform::read_exact_at(file, &mut end, 0)?;
            Ok(!end.starts_with(b"PK\x05\x06") || end[4..].iter().any(|&b| b != 0))
        }
        _ => Ok(true),
    }
}

pub(super) fn archive(path: &Path) -> Result<Option<File>> {
    let work = path.with_extension("hatchzip-packing");
    let archive = path.with_extension("");
    let file = if work.try_exists()? {
        work
    } else if archive.try_exists()? && !path.with_extension("hatchzip").try_exists()? {
        archive
    } else {
        return Ok(None);
    };
    let file = platform::open_read_no_follow(&file)?;
    Ok(has_header(&file)?.then_some(file))
}
