//! One independent LZMA2 block per non-empty file. In-place extraction can
//! then release each block as soon as that file is safe on disk.

use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail, ensure};
use sevenz_rust2::{ArchiveEntry, ArchiveReader, ArchiveWriter, encoder_options::Lzma2Options};

use super::{Entry, Kind, Plan, Stopped, check_source_meta};
use crate::archive::{self, storage::Storage};
use crate::platform;

pub(super) const SIGNATURE: &[u8] = b"7z\xbc\xaf\x27\x1c";

// Allow for the signature and fixed stream and file records. The writer
// keeps the raw header when compressing it would make it larger.
pub(super) const HEADER: u64 = 512;

pub(super) fn bound(name: &str, size: u64) -> u64 {
    // One coder, packed and unpacked sizes, CRCs, time, attributes and a
    // terminated UTF-16 name. LZMA2 falls back to stored chunks when the
    // data expands. Budget a chunk header per KiB and a final short chunk.
    128 + 2 * name.encode_utf16().count() as u64 + size + 6 * size.div_ceil(1024)
}

// sevenz-rust2 wraps I/O errors without exposing their source. Keep a
// stop and a full disk recognizable to the pack caller.
fn error(e: sevenz_rust2::Error) -> anyhow::Error {
    match e {
        sevenz_rust2::Error::Io(e, _) => e.into(),
        e => e.into(),
    }
}

struct Source<'a> {
    file: io::BufReader<io::Take<&'a File>>,
    remaining: u64,
    stop: &'a AtomicBool,
    read: &'a mut dyn FnMut(u64),
}

impl Read for Source<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(Stopped));
        }
        let n = self.file.read(buf)?;
        (self.read)(n as u64);
        if n as u64 > self.remaining {
            return Err(io::Error::other("it changed while it was read"));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

fn add(
    writer: &mut ArchiveWriter<File>,
    e: &Entry,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<()> {
    let (mut entry, opened) = match e.kind {
        Kind::Dir => (ArchiveEntry::new_directory(&e.name), None),
        Kind::Link(_) => bail!("cannot pack a symbolic link in 7z"),
        Kind::File(size) => {
            let file = platform::open_read_no_follow(&e.path)?;
            check_source_meta(e, &file, size, "since the folder was listed")
                .map_err(anyhow::Error::msg)?;
            (ArchiveEntry::new_file(&e.name), Some((file, size)))
        }
    };
    let source = if let Some((ref file, size)) = opened
        && size > 0
    {
        // A file cannot refer back further than its own length.
        // Avoid allocating a full dictionary for every small file.
        let mut options = Lzma2Options::from_level(6);
        options.set_dictionary_size(size.min(8 << 20).next_power_of_two() as u32);
        writer.set_content_methods(vec![options.into()]);
        Some(Source {
            file: io::BufReader::with_capacity(128 * 1024, file.take(size.saturating_add(1))),
            remaining: size,
            stop,
            read,
        })
    } else {
        None
    };
    if let Some(time) = e.mtime.and_then(|t| t.try_into().ok()) {
        entry.last_modified_date = time;
        entry.has_last_modified_date = true;
    }
    // 7-Zip stores the Unix mode in the upper half alongside DOS attributes.
    entry.has_windows_attributes = true;
    entry.windows_attributes =
        (e.mode << 16) | 0x8000 | if entry.is_directory { 0x10 } else { 0x20 };
    if e.mode & 0o222 == 0 {
        entry.windows_attributes |= 0x01;
    }
    writer.push_archive_entry(entry, source).map_err(error)?;
    // The block's CRC covers whatever the writer read, even across an edit.
    if let Some((file, size)) = opened {
        check_source_meta(e, &file, size, "while it was read").map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

pub(super) fn write(
    plan: &Plan,
    mut file: File,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<File> {
    // The writer normally leaves the first 32 bytes blank until finish.
    // Mark the temporary file now so a retry recognizes an interrupted pack.
    file.write_all(SIGNATURE)
        .context("starting the 7z archive")?;
    let mut writer = ArchiveWriter::new(file).map_err(error)?;
    super::write_entries(plan, stop, |e| add(&mut writer, e, stop, read))?;
    writer.finish().context("writing the archive's index")
}

pub(super) fn verify(file: &File, plan: &Plan, stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(Stopped.into());
    }
    // A valid 7z can still have a layout that cannot be freed in place.
    // Use the locked file itself, then drop the extraction index before
    // reading the blocks back with sevenz-rust2.
    let storage = Arc::new(Storage::open_held(file, &plan.temp, false)?);
    archive::open(&storage, None, None, None)?;
    let mut reader = ArchiveReader::new(file, Default::default()).map_err(error)?;
    // The index keeps insertion order. The decoder visits entries without
    // streams last, so compare names and kinds before decoding any data.
    let files = &reader.archive().files;
    ensure!(files.len() == plan.entries.len(), "entry count changed");
    for (got, want) in files.iter().zip(&plan.entries) {
        let size = match want.kind {
            Kind::File(size) => size,
            _ => 0,
        };
        ensure!(
            got.name() == want.name
                && got.is_directory() == matches!(want.kind, Kind::Dir)
                && got.size() == size
                && got.has_stream() == (size != 0),
            "entry '{}' changed",
            want.name
        );
    }
    // Reading to the end of each independent block checks its CRC.
    let mut buf = vec![0; 128 * 1024];
    reader
        .for_each_entries(|_, data| {
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Err(io::Error::other(Stopped).into());
                }
                if data.read(&mut buf)? == 0 {
                    return Ok(true);
                }
            }
        })
        .map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{self, Format};
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    fn set_old_mtime(path: &Path) {
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    fn planned(data: &[u8]) -> (tempfile::TempDir, Plan) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("file"), data).unwrap();
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, false).unwrap();
        (tmp, plan)
    }

    fn refuses_change(data: &[u8], during_read: bool, change: impl FnOnce(&Path)) {
        let (_tmp, plan) = planned(data);
        let path = plan.source.join("file");
        let snapshot = || {
            (
                fs::read(&path).unwrap(),
                fs::metadata(&path).unwrap().modified().unwrap(),
            )
        };
        let mut change = Some(change);
        let mut changed = None;
        let mut apply = || {
            if let Some(change) = change.take() {
                change(&path);
                changed = Some(snapshot());
            }
        };
        let expected = if during_read {
            "changed while it was read"
        } else {
            apply();
            "changed since"
        };
        let stop = AtomicBool::new(false);
        let err = pack::pack(&plan, Format::SevenZ, None, &stop, &mut |n| {
            if n > 0 {
                apply();
            }
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains(expected), "{err:#}");
        assert_eq!(snapshot(), changed.unwrap());
        assert!(!plan.temp.exists() && !plan.archive.exists());
    }

    #[test]
    fn refuses_a_same_size_edit_after_planning() {
        refuses_change(b"original", false, |p| {
            fs::write(p, b"modified").unwrap();
            set_old_mtime(p);
        });
    }

    #[test]
    fn refuses_a_changed_empty_file() {
        refuses_change(b"", false, set_old_mtime);
    }

    #[test]
    fn refuses_a_replacement_with_a_different_mtime_after_planning() {
        refuses_change(b"original", false, |p| {
            fs::rename(p, p.with_extension("old")).unwrap();
            fs::write(p, b"original").unwrap();
            set_old_mtime(p);
        });
    }

    #[test]
    fn refuses_growth_and_shrinkage_after_planning() {
        for size in [4, 12] {
            refuses_change(b"original", false, |p| fs::write(p, vec![0; size]).unwrap());
        }
    }

    #[test]
    fn refuses_a_same_size_edit_during_reading() {
        // More than the input buffer, so the writer sees both versions.
        refuses_change(&vec![1; 256 * 1024], true, |p| {
            fs::write(p, vec![2; 256 * 1024]).unwrap();
            set_old_mtime(p);
        });
    }

    #[test]
    fn refuses_growth_during_reading() {
        refuses_change(b"original", true, |p| {
            File::options()
                .append(true)
                .open(p)
                .unwrap()
                .write_all(b" more")
                .unwrap();
        });
    }

    #[test]
    fn growth_stops_one_byte_past_the_planned_size() {
        let (_tmp, plan) = planned(b"original");
        let path = plan.source.join("file");
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let stop = AtomicBool::new(false);
        let mut bytes = 0;
        let err = pack::pack(&plan, Format::SevenZ, None, &stop, &mut |n| {
            bytes += n;
            if bytes == plan.bytes {
                File::options()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(&vec![0; 256 * 1024])
                    .unwrap();
            } else if bytes == plan.bytes + 1 {
                // Hide the growth from the final size and mtime check.
                let file = File::options().write(true).open(&path).unwrap();
                file.set_len(plan.bytes).unwrap();
                file.set_modified(mtime).unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(bytes, plan.bytes + 1);
        assert!(
            format!("{err:#}").contains("it changed while it was read"),
            "{err:#}"
        );
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        assert_eq!(fs::read(path).unwrap(), b"original");
        assert!(!plan.temp.exists() && !plan.archive.exists());
    }

    #[test]
    fn refuses_shrinkage_during_reading() {
        refuses_change(b"original", true, |p| fs::write(p, b"less").unwrap());
    }

    #[test]
    fn an_unchanged_file_round_trips() {
        let (_tmp, plan) = planned(b"original");
        let stop = AtomicBool::new(false);
        let report = pack::pack(&plan, Format::SevenZ, None, &stop, &mut |_| {}).unwrap();
        assert!(report.left.is_empty() && !plan.temp.exists());
        assert_eq!(fs::read(plan.source.join("file")).unwrap(), b"original");
        let mut reader = ArchiveReader::open(&plan.archive, Default::default()).unwrap();
        assert_eq!(reader.read_file("file").unwrap(), b"original");
    }

    #[test]
    fn a_stop_during_a_file_removes_the_partial_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let data = vec![42; 64 * 1024];
        std::fs::write(src.join("file"), &data).unwrap();
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, false).unwrap();
        let stop = AtomicBool::new(false);
        let mut bytes = 0;
        let err = pack::pack(&plan, Format::SevenZ, None, &stop, &mut |n| {
            bytes += n;
            stop.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
        assert!(err.is::<Stopped>(), "{err:#}");
        assert!(bytes > 0 && bytes < plan.bytes);
        assert!(!plan.temp.exists() && !plan.archive.exists());
        assert_eq!(std::fs::read(src.join("file")).unwrap(), data);
    }

    #[test]
    fn read_back_requires_a_layout_that_can_be_extracted_in_place() {
        use std::io::{Seek, SeekFrom};

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("file"), b"some data").unwrap();
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, false).unwrap();
        let stop = AtomicBool::new(false);
        let mut file = write(&plan, tempfile::tempfile().unwrap(), &stop, &mut |_| {}).unwrap();

        // sevenz-rust2 can recover the index by searching the end of the
        // file. In-place extraction needs to know where that index starts.
        file.seek(SeekFrom::Start(8)).unwrap();
        file.write_all(&[0; 24]).unwrap();
        let reader = ArchiveReader::new(&file, Default::default()).unwrap();
        assert_eq!(reader.archive().files[0].name(), "file");
        let err = verify(&file, &plan, &stop).unwrap_err();
        assert!(err.to_string().contains("start header"), "{err:#}");
    }

    #[test]
    fn read_back_checks_data_as_well_as_the_index() {
        use std::io::{Seek, SeekFrom};

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("file"), b"some data").unwrap();
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, false).unwrap();
        let stop = AtomicBool::new(false);
        let report = pack::pack(&plan, Format::SevenZ, None, &stop, &mut |_| {}).unwrap();
        assert!(report.size <= plan.needed);
        assert!(report.left.is_empty());
        let mut file = File::options()
            .read(true)
            .write(true)
            .open(&plan.archive)
            .unwrap();
        // End the LZMA2 stream immediately, leaving the index intact.
        file.seek(SeekFrom::Start(32)).unwrap();
        file.write_all(&[0]).unwrap();
        assert!(ArchiveReader::new(&file, Default::default()).is_ok());
        assert!(verify(&file, &plan, &stop).is_err());
    }
}
