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
const BYTES: u64 = 4096 * MIB;
const TIME: Duration = Duration::from_secs(30);
const BUFFER: u64 = 64 * MIB;
const TOO_LARGE: &str = "too large to look inside without extracting (64 MiB buffer limit)";
const RATIO: u64 = 200;
const EXPANSION: &str = "expansion ratio limit reached";

pub struct Entry {
    pub item: Item,
    pub encrypted: bool,
    pub unknown_kind: bool,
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
            return Err(io::Error::other(
                "nested listing time limit reached (30 seconds)",
            ));
        }
        if self.left == 0 {
            return Err(io::Error::other(EXPANSION));
        }
        let n = (buf.len() as u64)
            .min(self.left)
            .min(self.budget.bytes.get())
            .min(65536) as usize;
        if n == 0 {
            return Err(io::Error::other(
                "nested listing byte limit reached (4 GiB)",
            ));
        }
        let count = self.input.read(&mut buf[..n])?;
        self.left -= count as u64;
        let remaining = self
            .budget
            .bytes
            .get()
            .checked_sub(count as u64)
            .ok_or_else(|| io::Error::other("nested listing byte limit reached (4 GiB)"))?;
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
            "nested listing entry limit reached (100000)"
        );
        ensure!(
            Instant::now() < self.budget.deadline,
            "nested listing time limit reached (30 seconds)"
        );
        let name = item
            .path
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let path = format!("{prefix}!/{name}");
        self.names += path.len();
        ensure!(
            self.names <= 16 * MIB as usize,
            "nested listing path limit reached (16 MiB)"
        );
        item.path = path.into();
        let index = self.entries.len();
        self.entries.push(Entry {
            item,
            encrypted,
            depth,
            skipped: None,
            unknown_kind: false,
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
        let result = if format == Format::Seven && size > BUFFER - self.buffered {
            Err(anyhow::anyhow!(TOO_LARGE))
        } else if size > packed.saturating_mul(RATIO) {
            Err(anyhow::anyhow!(EXPANSION))
        } else if matches!(format, Format::Zip | Format::Seven) && size <= BUFFER - self.buffered {
            // External attributes (notably Unix symlinks) live in the ZIP
            // central directory. Share the seek buffer allowance with 7z.
            self.buffered += size;
            let result = self.buffered_archive(&prefix, depth, input, size, format);
            self.buffered -= size;
            result
        } else if format == Format::Zip {
            self.stream_zip(&prefix, depth, input)
        } else {
            self.tar(&prefix, depth, input, format, size)
        };
        if let Err(error) = result {
            self.entries[index].skipped = Some(format!("{error:#}"));
        }
    }

    fn buffered_archive(
        &mut self,
        prefix: &str,
        depth: u8,
        data: &mut dyn Read,
        size: u64,
        format: Format,
    ) -> Result<()> {
        let mut bytes = vec![0; size as usize];
        data.read_exact(&mut bytes)?;
        let source = Cursor::new(bytes);
        if format == Format::Seven {
            return self.seven(prefix, depth, source);
        }
        let mut zip = zip::ZipArchive::new(source)?;
        for i in 0..zip.len() {
            let file = zip.by_index_raw(i)?;
            let Some(index) = self.zip_entry(prefix, depth, &file, false)? else {
                continue;
            };
            let packed = file.compressed_size();
            drop(file);
            if depth < self.options.depth
                && self.options.format(&self.entries[index].item).is_some()
            {
                match zip.by_index(i) {
                    Ok(mut reader) => self.zip_member(index, &mut reader, packed),
                    Err(error) => self.entries[index].skipped = Some(error.to_string()),
                }
            }
        }
        Ok(())
    }

    fn zip_entry<R: Read>(
        &mut self,
        prefix: &str,
        depth: u8,
        file: &zip::read::ZipFile<'_, R>,
        streamed: bool,
    ) -> Result<Option<usize>> {
        let name = file.name()?;
        if file.is_dir() && name.split(['/', '\\']).all(|part| matches!(part, "" | ".")) {
            return Ok(None);
        }
        let item = Item {
            path: crate::archive::safe_path(&name).context("unsafe ZIP member path")?,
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
        let unknown = streamed && item.kind == Kind::File && item.mode.is_none();
        let index = self.push(prefix, item, file.encrypted(), depth)?;
        self.entries[index].unknown_kind = unknown;
        Ok(Some(index))
    }

    fn zip_member(&mut self, index: usize, input: &mut dyn Read, packed: u64) {
        let mut reader = Meter {
            budget: self.budget,
            input,
            left: packed.saturating_mul(RATIO).saturating_add(1),
        };
        self.inspect(index, &mut reader, packed);
    }

    fn stream_zip(&mut self, prefix: &str, depth: u8, mut data: &mut dyn Read) -> Result<()> {
        // Dropping a streaming ZipFile skips the remaining compressed bytes.
        while let Some(mut file) = zip::read::read_zipfile_from_stream(&mut data)? {
            if let Some(index) = self.zip_entry(prefix, depth, &file, true)? {
                let packed = file.compressed_size();
                self.zip_member(index, &mut file, packed);
            }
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
        if format == Format::Tar {
            return self.tar_entries(prefix, depth, data);
        }
        let mut decoded: Box<dyn Read + '_> = match format {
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
            left: size.saturating_mul(RATIO).saturating_add(1),
        };
        self.tar_entries(prefix, depth, &mut reader)
    }

    fn tar_entries(&mut self, prefix: &str, depth: u8, mut reader: &mut dyn Read) -> Result<()> {
        // Targets may follow the links. Keep names relative to this tar so
        // identical names in a child or sibling cannot supply a link size.
        let mut files = std::collections::HashMap::new();
        let mut links = Vec::new();
        crate::stream::visit_tar(&mut reader, |file| {
            if let Some((item, _)) = crate::archive::tar::describe(file)? {
                match &item.kind {
                    Kind::File => {
                        files.insert(item.path.clone(), item.size);
                    }
                    Kind::HardLink(target) => links.push((self.entries.len(), target.clone())),
                    _ => {}
                }
                let size = item.size;
                let index = self.push(prefix, item, false, depth)?;
                self.inspect(index, file, size);
            }
            Ok(())
        })?;
        for (index, target) in links {
            self.entries[index].item.size = files.get(&target).copied().unwrap_or(0);
        }
        Ok(())
    }

    fn seven(&mut self, prefix: &str, depth: u8, mut source: Cursor<Vec<u8>>) -> Result<()> {
        let password = Password::empty();
        let archive = Archive::read_with_memory_limit(&mut source, &password, 65536)?;
        let start = self.entries.len();
        let mut blocks: std::collections::BTreeMap<usize, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (i, file) in archive.files.iter().enumerate() {
            let item = crate::archive::sevenz::item(file)?;
            if depth < self.options.depth
                && self.options.format(&item).is_some()
                && let Some(block) = archive.stream_map.file_block_index[i]
            {
                blocks.entry(block).or_default().push(start + i);
            }
            self.push(prefix, item, archive.is_file_encrypted(i), depth)?;
        }
        for (block, candidates) in blocks {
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
            if let Err(error) = decoder.for_each_entries(&mut |file, input| {
                let mut reader = Meter {
                    budget: self.budget,
                    input,
                    left,
                };
                self.inspect(index, &mut reader, file.size());
                io::copy(&mut reader, &mut io::sink())?;
                left = reader.left;
                index += 1;
                Ok(true)
            }) {
                mark_unvisited(&mut self.entries, &candidates, index, error.to_string());
            }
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
            let candidates: Vec<_> = unit
                .items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| options.format(item).map(|format| (index, format)))
                .collect();
            let Some(&(candidate, format)) = candidates.first() else {
                continue;
            };
            if unit.items.len() == 1
                && format == Format::Seven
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
                // A solid stream has one expansion limit for all its members.
                for &(index, _) in &candidates {
                    walk.entries[start + index].skipped = Some(EXPANSION.into());
                }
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
                let next = sink.indices.start;
                let indices: Vec<usize> = candidates.iter().map(|&(idx, _)| start + idx).collect();
                mark_unvisited(&mut walk.entries, &indices, next, format!("{error:#}"));
            }
        }
        Ok(walk.entries)
    }
}

fn mark_unvisited(entries: &mut [Entry], candidates: &[usize], next: usize, reason: String) {
    let mut marked = false;
    for &entry in candidates {
        if entry >= next {
            entries[entry].skipped = Some(reason.clone());
            marked = true;
        }
    }
    if !marked
        && let Some(&last) = candidates.last()
        && entries[last].skipped.is_none()
    {
        entries[last].skipped = Some(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_zip_without_attributes_reports_unknown_and_charges_each_byte_once() {
        use zip::write::SimpleFileOptions;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.add_directory("./", SimpleFileOptions::default())
            .unwrap();
        zip.add_symlink("link", "target", SimpleFileOptions::default())
            .unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let budget = Budget {
            bytes: Cell::new(bytes.len() as u64),
            deadline: Instant::now() + TIME,
        };
        let mut walk = Walk {
            options: Options {
                depth: 3,
                all: false,
            },
            budget: &budget,
            entries: Vec::new(),
            names: 0,
            buffered: BUFFER,
        };
        let mut reader = Meter {
            budget: &budget,
            input: &mut bytes.as_slice(),
            left: u64::MAX,
        };
        let item = Item {
            path: "inner.zip".into(),
            size: bytes.len() as u64,
            kind: Kind::File,
            mode: None,
            mtime: None,
        };
        let index = walk.push("outer.tar", item, false, 0).unwrap();
        walk.inspect(index, &mut reader, bytes.len() as u64);
        assert!(walk.entries[index].skipped.is_none());
        assert_eq!(walk.entries.len(), 2);
        assert!(walk.entries[1].unknown_kind);
        assert_eq!(
            budget.bytes.get(),
            reader.input.read_to_end(&mut Vec::new()).unwrap() as u64
        );
    }

    #[test]
    fn scan_limits_report_the_cap_that_stopped_the_scan() {
        let mut limits = scan_budget();
        assert!(limits.check(100, 3 * 1024 * MIB).is_ok());
        for (entries, bytes, reason) in [(ENTRIES + 1, 0, "entry"), (0, BYTES + 1, "byte")] {
            let error = limits.check(entries, bytes).unwrap_err();
            assert!(error.is::<crate::archive::OverBudget>());
            assert!(error.to_string().contains(reason));
        }
        limits.until = Some(Instant::now());
        assert!(limits.check(0, 0).unwrap_err().to_string().contains("time"));
    }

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
            let reason = meter.read(&mut buf).unwrap_err().to_string();
            assert!(reason.contains(if expected == 3 { "ratio" } else { "byte limit" }));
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

    #[test]
    fn compressed_tar_at_exact_expansion_limit_succeeds() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            // Total tar size: 512 header + 512*197 data + 1024 EOF = 102400 = 512 * RATIO.
            let payload = vec![b'x'; 512 * 197];
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "hello.txt", payload.as_slice())
                .unwrap();
            builder.finish().unwrap();
        }
        assert_eq!(tar_bytes.len() as u64, 512 * RATIO);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&tar_bytes).unwrap();
        let compressed = gz.finish().unwrap();

        let budget = Budget {
            bytes: Cell::new(BYTES),
            deadline: Instant::now() + TIME,
        };
        let mut walk = Walk {
            options: Options {
                depth: 3,
                all: false,
            },
            budget: &budget,
            entries: Vec::new(),
            names: 0,
            buffered: 0,
        };
        walk.tar(
            "outer.tar.gz",
            1,
            &mut Cursor::new(compressed),
            Format::Gzip,
            512,
        )
        .unwrap();
        assert_eq!(walk.entries.len(), 1);
        assert_eq!(
            walk.entries[0].item.path,
            Path::new("outer.tar.gz!/hello.txt")
        );
        assert!(walk.entries[0].skipped.is_none());
    }

    #[test]
    fn mark_unvisited_marks_only_remaining_candidates() {
        let budget = Budget {
            bytes: Cell::new(BYTES),
            deadline: Instant::now() + TIME,
        };
        let mut walk = Walk {
            options: Options {
                depth: 3,
                all: false,
            },
            budget: &budget,
            entries: Vec::new(),
            names: 0,
            buffered: 0,
        };
        for name in ["a.zip", "b.zip", "c.zip"] {
            walk.push(
                "outer.tar.gz",
                Item {
                    path: name.into(),
                    size: 10,
                    kind: Kind::File,
                    mode: None,
                    mtime: None,
                },
                false,
                0,
            )
            .unwrap();
        }
        // First candidate (0) already succeeded; stream failed before candidate 1.
        mark_unvisited(&mut walk.entries, &[0, 1, 2], 1, "truncated".into());
        assert!(walk.entries[0].skipped.is_none());
        assert_eq!(walk.entries[1].skipped.as_deref(), Some("truncated"));
        assert_eq!(walk.entries[2].skipped.as_deref(), Some("truncated"));
    }
}
