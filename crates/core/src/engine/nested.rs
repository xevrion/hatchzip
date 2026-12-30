//! Read-only inspection. Only a decoder and its entry readers reach this
//! walker. Member names are display strings, never paths to open.
use std::cell::Cell;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use sevenz_rust2::{Archive, BlockDecoder, Password};

use super::Job;
use crate::archive::{Item, Kind, Sink};

const MIB: u64 = 1024 * 1024;
const ENTRIES: usize = 100_000;
const BYTES: u64 = 512 * MIB;
const TIME: Duration = Duration::from_secs(30);
const BUFFER: u64 = 64 * MIB;
const TOO_LARGE: &str = "too large to look inside without extracting";
const RATIO: u64 = 200;
const EXPANSION: &str = "expansion ratio limit reached";

pub struct Entry {
    pub item: Item,
    pub encrypted: bool,
    pub depth: u8,
    pub skipped: Option<String>,
}

#[derive(Clone, Copy)]
pub struct Options {
    pub depth: u8,
    pub all: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Zip,
    Seven,
    Tar,
    Gzip,
    Bzip,
    Xz,
    Zstd,
}

/// Limit the initial compressed tar scan too, before any members are visited.
pub fn scan_budget() -> crate::archive::storage::Budget {
    crate::archive::storage::Budget {
        entries: ENTRIES,
        decoded: BYTES,
        until: Some(Instant::now() + TIME),
    }
}

impl Options {
    fn format(self, item: &Item) -> Option<Format> {
        if item.kind != Kind::File {
            return None;
        }
        let name = item.path.file_name()?.to_str()?.to_ascii_lowercase();
        let ext = name.rsplit_once('.')?.1;
        Some(match ext {
            "zip" => Format::Zip,
            "docx" | "xlsx" | "jar" | "apk" | "epub" if self.all => Format::Zip,
            "7z" => Format::Seven,
            "tar" => Format::Tar,
            "tgz" => Format::Gzip,
            "tbz2" => Format::Bzip,
            "txz" => Format::Xz,
            "tzst" => Format::Zstd,
            _ if name.ends_with(".tar.gz") => Format::Gzip,
            _ if name.ends_with(".tar.bz2") => Format::Bzip,
            _ if name.ends_with(".tar.xz") => Format::Xz,
            _ if name.ends_with(".tar.zst") => Format::Zstd,
            _ => return None,
        })
    }
}

// Every live reader shares the same counters. Charge bytes at each layer,
// including bytes discarded to advance a solid stream to the next file.
struct Budget {
    bytes: Cell<u64>,
    deadline: Instant,
}

struct Meter<'a> {
    budget: &'a Budget,
    input: &'a mut dyn Read,
    left: u64,
}

impl Read for Meter<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if Instant::now() >= self.budget.deadline {
            return Err(io::Error::other("nested listing time limit reached"));
        }
        if self.left == 0 {
            return Err(io::Error::other(EXPANSION));
        }
        let n = (buf.len() as u64)
            .min(self.left)
            .min(self.budget.bytes.get())
            .min(65536) as usize;
        if n == 0 {
            return Err(io::Error::other("nested listing byte limit reached"));
        }
        let count = self.input.read(&mut buf[..n])?;
        self.left -= count as u64;
        let remaining = self
            .budget
            .bytes
            .get()
            .checked_sub(count as u64)
            .ok_or_else(|| io::Error::other("nested listing byte limit reached"))?;
        self.budget.bytes.set(remaining);
        Ok(count)
    }
}

struct Walk<'a> {
    options: Options,
    budget: &'a Budget,
    entries: Vec<Entry>,
    names: usize,
    buffered: u64,
}

impl Walk<'_> {
    fn push(&mut self, prefix: &str, mut item: Item, encrypted: bool, depth: u8) -> Result<usize> {
        ensure!(
            self.entries.len() < ENTRIES,
            "nested listing entry limit reached"
        );
        ensure!(
            Instant::now() < self.budget.deadline,
            "nested listing time limit reached"
        );
        let name = item
            .path
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let path = format!("{prefix}!/{name}");
        self.names += path.len();
        ensure!(
            self.names <= 16 * MIB as usize,
            "nested listing path limit reached"
        );
        item.path = path.into();
        let index = self.entries.len();
        self.entries.push(Entry {
            item,
            encrypted,
            depth,
            skipped: None,
        });
        Ok(index)
    }

    fn inspect(&mut self, index: usize, input: &mut dyn Read, packed: u64) {
        let row = &self.entries[index];
        if row.depth >= self.options.depth.min(8) {
            return;
        }
        let Some(format) = self.options.format(&row.item) else {
            return;
        };
        let size = row.item.size;
        let depth = row.depth + 1;
        let prefix = row.item.path.to_string_lossy().into_owned();
        let mut data = Meter {
            budget: self.budget,
            input,
            left: packed.saturating_mul(RATIO).saturating_add(1),
        };
        let result = if format == Format::Seven && size > BUFFER - self.buffered {
            Err(anyhow::anyhow!(TOO_LARGE))
        } else if size > packed.saturating_mul(RATIO) {
            Err(anyhow::anyhow!(EXPANSION))
        } else {
            match format {
                Format::Zip => self.zip(&prefix, depth, &mut data),
                Format::Seven => self.seven(&prefix, depth, &mut data, size),
                _ => self.tar(&prefix, depth, &mut data, format, size),
            }
        };
        if let Err(error) = result {
            self.entries[index].skipped = Some(format!("{error:#}"));
        }
    }

    fn zip(&mut self, prefix: &str, depth: u8, mut data: &mut dyn Read) -> Result<()> {
        // Dropping a streaming ZipFile skips the remaining compressed bytes
        // without inflating them. Only archive candidates need decoding.
        while let Some(mut file) = zip::read::read_zipfile_from_stream(&mut data)? {
            let item = Item {
                path: crate::archive::safe_path(&file.name()?).context("unsafe ZIP member path")?,
                size: file.size(),
                kind: if file.is_dir() {
                    Kind::Dir
                } else if file.is_symlink() {
                    Kind::Symlink
                } else {
                    Kind::File
                },
                mode: file.unix_mode(),
                mtime: None,
            };
            let index = self.push(prefix, item, file.encrypted(), depth)?;
            let packed = file.compressed_size();
            self.inspect(index, &mut file, packed);
        }
        Ok(())
    }

    fn tar(
        &mut self,
        prefix: &str,
        depth: u8,
        data: &mut dyn Read,
        format: Format,
        size: u64,
    ) -> Result<()> {
        let mut decoded: Box<dyn Read + '_> = match format {
            Format::Tar => Box::new(data),
            Format::Gzip => Box::new(flate2::read::MultiGzDecoder::new(data)),
            Format::Bzip => Box::new(bzip2::read::MultiBzDecoder::new(data)),
            Format::Xz => Box::new(lzma_rust2::XzReader::new_mem_limit(data, true, 65536)),
            Format::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new(data)?;
                decoder.window_log_max(26)?;
                Box::new(decoder)
            }
            _ => unreachable!(),
        };
        let mut reader = Meter {
            budget: self.budget,
            input: &mut decoded,
            left: size.saturating_mul(RATIO),
        };
        crate::stream::visit_tar(&mut reader, |file| {
            if let Some((item, _)) = crate::archive::tar::describe(file)? {
                let size = item.size;
                let index = self.push(prefix, item, false, depth)?;
                self.inspect(index, file, size);
            }
            Ok(())
        })
    }

    fn seven(&mut self, prefix: &str, depth: u8, data: &mut dyn Read, size: u64) -> Result<()> {
        let mut bytes = Vec::with_capacity(size as usize);
        data.take(size).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == size, "truncated 7z archive");
        let mut source = Cursor::new(bytes);
        let password = Password::empty();
        let archive = Archive::read_with_memory_limit(&mut source, &password, 65536)?;
        let start = self.entries.len();
        let mut blocks = std::collections::BTreeSet::new();
        for (i, file) in archive.files.iter().enumerate() {
            let item = crate::archive::sevenz::item(file)?;
            if depth < self.options.depth
                && self.options.format(&item).is_some()
                && let Some(block) = archive.stream_map.file_block_index[i]
            {
                blocks.insert(block);
            }
            self.push(prefix, item, archive.is_file_encrypted(i), depth)?;
        }
        for block in blocks {
            let mut index = start + archive.stream_map.block_first_file_index[block];
            let decoder = BlockDecoder::new(1, block, &archive, &password, &mut source);
            let first = archive.stream_map.block_first_pack_stream_index()[block];
            let packed = archive
                .pack_sizes()
                .iter()
                .skip(first)
                .take(archive.blocks[block].packed_streams().len())
                .fold(0u64, |sum, n| sum.saturating_add(*n));
            let mut left = packed.saturating_mul(RATIO).saturating_add(1);
            decoder.for_each_entries(&mut |file, input| {
                let mut reader = Meter {
                    budget: self.budget,
                    input,
                    left,
                };
                self.buffered += size;
                self.inspect(index, &mut reader, file.size());
                self.buffered -= size;
                io::copy(&mut reader, &mut io::sink())?;
                left = reader.left;
                index += 1;
                Ok(true)
            })?;
        }
        Ok(())
    }
}

struct Outer<'a, 'b> {
    walk: &'a mut Walk<'b>,
    indices: std::ops::Range<usize>,
    solid: bool,
    left: u64,
}

impl Sink for Outer<'_, '_> {
    fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()> {
        let mut reader = Meter {
            budget: self.walk.budget,
            input: data,
            left: self.left,
        };
        let index = self
            .indices
            .next()
            .context("unexpected extra archive entry")?;
        self.walk.inspect(index, &mut reader, item.size);
        if self.solid {
            io::copy(&mut reader, &mut io::sink())?;
        }
        self.left = reader.left;
        Ok(())
    }
}

impl Job {
    pub fn list_nested(&self, archive: &Path, options: Options) -> Result<Vec<Entry>> {
        let budget = Budget {
            bytes: Cell::new(BYTES),
            deadline: Instant::now() + TIME,
        };
        let mut walk = Walk {
            options,
            budget: &budget,
            entries: Vec::new(),
            names: 0,
            buffered: 0,
        };
        let prefix = archive.to_string_lossy();
        let mut worker = None;
        for (i, unit) in self.units.iter().enumerate().rev() {
            let start = walk.entries.len();
            for item in &unit.items {
                walk.push(&prefix, item.clone(), unit.encrypted, 0)?;
            }
            let Some(candidate) = unit
                .items
                .iter()
                .position(|item| options.format(item).is_some())
            else {
                continue;
            };
            if unit.items.len() == 1
                && options.format(&unit.items[candidate]) == Some(Format::Seven)
                && unit.items[candidate].size > BUFFER
            {
                walk.entries[start].skipped = Some(TOO_LARGE.into());
                continue;
            }
            let packed = self
                .stream_of(i)
                .map_or_else(|| self.unit_end(i).saturating_sub(unit.start), |s| s.packed);
            let limit = packed.saturating_mul(RATIO);
            let size = unit
                .items
                .iter()
                .fold(0u64, |n, item| n.saturating_add(item.size));
            if size > limit {
                walk.entries[start + candidate].skipped = Some(EXPANSION.into());
                continue;
            }
            let decoder = match &mut worker {
                Some(decoder) => decoder,
                None => worker.insert(self.format.worker(1)?),
            };
            let mut sink = Outer {
                walk: &mut walk,
                indices: start..start + unit.items.len(),
                solid: unit.items.len() > 1 || self.is_stream(),
                left: limit.saturating_add(1),
            };
            if let Err(error) = decoder.extract(unit, &mut sink) {
                walk.entries[start + candidate].skipped = Some(format!("{error:#}"));
            }
        }
        Ok(walk.entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_share_the_byte_budget_and_check_time_before_reading() {
        let mut budget = Budget {
            bytes: Cell::new(5),
            deadline: Instant::now() + TIME,
        };
        let mut input = Cursor::new(b"abcdefgh");
        let mut buf = [0; 8];
        for expected in [3, 2] {
            let mut meter = Meter {
                budget: &budget,
                input: &mut input,
                left: 3,
            };
            assert_eq!(meter.read(&mut buf).unwrap(), expected);
            assert!(meter.read(&mut buf).is_err());
        }
        budget.bytes.set(5);
        budget.deadline = Instant::now();
        let mut meter = Meter {
            budget: &budget,
            input: &mut input,
            left: 3,
        };
        assert!(
            meter
                .read(&mut buf)
                .unwrap_err()
                .to_string()
                .contains("time limit")
        );
        assert_eq!(input.position(), 5);
    }
}
