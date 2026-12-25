//! A single regular file as independent Zstandard frames.
use std::fs::{File, Metadata};
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use zstd::zstd_safe::compress_bound;

use super::{Entry, Kind, Plan, Stopped, check_source_meta, reserved};
use crate::platform;

// Each boundary is a place where the existing extractor can resume.
const FRAME: u64 = 32 << 20;

pub(super) fn entry(path: &Path, meta: &Metadata) -> Result<Entry> {
    if !meta.is_file() {
        bail!("Zstandard takes one regular file. Nothing was written");
    }
    let name = path
        .file_name()
        .context("missing source name")?
        .to_string_lossy();
    if let Some(why) = reserved(&name.to_lowercase())
        .or_else(|| platform::special_file(path, meta).map(str::to_owned))
    {
        bail!("{name}: {why}. Nothing was written");
    }
    Ok(Entry {
        path: path.to_owned(),
        name: name.into_owned(),
        kind: Kind::File(meta.len()),
        mtime: meta.modified().ok(),
        mode: platform::zip_mode(meta),
        id: Some(
            platform::meta_identity(path, meta)
                .with_context(|| format!("reading {}", platform::shown_path(path)))?,
        ),
        keep: None,
    })
}

pub(super) fn bound(size: u64) -> u64 {
    let tail = size % FRAME;
    let full = (size / FRAME).saturating_mul(compress_bound(FRAME as usize) as u64);
    if tail == 0 && size != 0 {
        full
    } else {
        full.saturating_add(compress_bound(tail as usize) as u64)
    }
}

pub(super) fn write(
    plan: &Plan,
    mut file: File,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<File> {
    let [entry] = plan.entries.as_slice() else {
        bail!("Zstandard takes one regular file");
    };
    let mut src = platform::open_read_no_follow(&entry.path)
        .with_context(|| format!("opening {}", platform::shown_path(&entry.path)))?;
    let check = |id, src: &File, when| {
        check_source_meta(entry, id, src, plan.bytes, when)
            .map_err(|why| anyhow::anyhow!("{}: {why}", entry.name))
    };
    check(entry.id, &src, "since planning")?;
    let id = entry.id.map(|id| platform::settled_identity(&src, id));
    let mut buf = vec![0; 128 << 10];
    let mut left = plan.bytes;
    // An empty input still needs one valid frame.
    loop {
        let len = left.min(FRAME);
        let mut encoder = zstd::stream::write::Encoder::new(&mut file, 3)?;
        encoder.include_checksum(true)?;
        encoder.set_pledged_src_size(Some(len))?;
        let mut frame = (&mut src).take(len);
        while frame.limit() != 0 {
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            let n = match frame.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result.context("reading the source file")?,
            };
            if n == 0 {
                bail!("{} changed while it was read", entry.name);
            }
            encoder
                .write_all(&buf[..n])
                .context("writing a zstd frame")?;
            read(n as u64);
        }
        encoder.finish().context("finishing a zstd frame")?;
        left -= len;
        if left == 0 {
            break;
        }
    }
    if stop.load(Ordering::Relaxed) {
        return Err(Stopped.into());
    }
    check(id, &src, "while it was read")?;
    file.sync_all().context("flushing the archive to disk")?;
    file.rewind().context("rewinding the zstd archive")?;
    src.rewind().context("rewinding the source file")?;
    let mut decoder = zstd::stream::read::Decoder::new(&file)?;
    let mut expected = vec![0; buf.len()];
    let mut total = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(Stopped.into());
        }
        let n = match decoder.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.context("reading back the zstd archive")?,
        };
        if n == 0 {
            break;
        }
        src.read_exact(&mut expected[..n])
            .context("reading back the source file")?;
        if buf[..n] != expected[..n] {
            bail!("the zstd archive does not match {}", entry.name);
        }
        total += n as u64;
    }
    if total != plan.bytes {
        bail!("the zstd archive has the wrong uncompressed size");
    }
    check(id, &src, "while it was read")?;
    Ok(file)
}
