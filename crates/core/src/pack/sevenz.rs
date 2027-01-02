//! One independent LZMA2 block per non-empty file. In-place extraction can
//! then release each block as soon as that file is safe on disk.
//!
//! Files up to [`CHUNK`] are read by the calling thread, compressed on
//! several and written in their order (see `threads.rs`). A longer file is
//! compressed alone, in chunks of that size on several threads. Its block
//! can restart at each chunk, so extraction can free it as it goes.

use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use sevenz_rust2::{
    ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, PreparedBlock, SourceReader,
    encoder_options::Lzma2Options, prepare_block,
};

use super::threads::{self, Queue, Work};
use super::{Entry, Kind, Password, Plan, Stopped, check_source_meta, crash_before};
use crate::archive::{self, storage::Storage};
use crate::platform::{self, Identity};

pub(super) const SIGNATURE: &[u8] = b"7z\xbc\xaf\x27\x1c";

// Allow for the signature and fixed stream and file records. The writer
// keeps the raw header when compressing it would make it larger.
pub(super) const HEADER: u64 = 512;
// An encrypted header adds the AES coder's properties, its padding and the
// LZMA stream that wraps it.
pub(super) const ENCRYPTED_HEADER: u64 = 512;
// sevenz-rust2's AES coder hands its output over in 16-byte blocks. Buffer
// them so packing with a password is not slower than packing without one.
const WRITE_BUFFER: usize = 256 * 1024;

/// What a file is read with at a time.
const READ: usize = 32 * 1024;

/// The largest dictionary, which is level 6's.
const DICTIONARY: u64 = 8 << 20;

/// A file longer than this is compressed in chunks of this many bytes that
/// know nothing of each other. Part of what decides an archive's bytes: it
/// must not depend on the machine.
const CHUNK: u64 = 2 * DICTIONARY;

/// Leave room for other applications and never plan more than 640 MiB.
/// If the system cannot report available memory, allow one full encoder.
const MAX_MEMORY: u64 = 640 << 20;

fn budget(threads: usize, available: Option<u64>) -> u64 {
    let one = held(CHUNK) + 2 * CHUNK;
    (available.unwrap_or(0) / 4).clamp(one, MAX_MEMORY.min(one * threads as u64))
}

fn chunk_threads(threads: usize, room: u64) -> u32 {
    // The producer can be filling one chunk while another waits.
    let fit = room.saturating_sub(2 * CHUNK) / held(CHUNK);
    (threads as u64).min(fit).max(1) as u32
}

/// What compressing `size` bytes holds until the result is written: the
/// data, what becomes of it, and an encoder.
fn held(size: u64) -> u64 {
    2 * size + 12 * dictionary(size) + (1 << 20)
}

/// A file cannot refer back further than its own length, so a small one is
/// not given a full dictionary.
fn dictionary(size: u64) -> u64 {
    size.min(DICTIONARY).next_power_of_two()
}

pub(super) fn bound(name: &str, size: u64, encrypted: bool) -> u64 {
    // One coder, packed and unpacked sizes, CRCs, time, attributes and a
    // terminated UTF-16 name. LZMA2 falls back to stored chunks when the
    // data expands. Budget a chunk header per KiB and a final short chunk.
    let data = size + 6 * size.div_ceil(1024);
    // AES-CBC pads the packed stream to a block and adds its coder
    // properties and per-coder sizes to the header.
    let encryption = if encrypted { 15 + 128 } else { 0 };
    128 + 2 * name.encode_utf16().count() as u64 + data + encryption
}

/// One archive's AES-256 settings. The salt stays the same for every block
/// of the archive, so the key is derived once, and each block gets a fresh
/// IV. The header gets its own IV before it is written.
#[cfg(feature = "sevenz-aes256")]
struct Sealer {
    password: sevenz_rust2::Password,
    salt: [u8; 16],
}

#[cfg(feature = "sevenz-aes256")]
impl Sealer {
    // What 7-Zip uses for its AES coders.
    const CYCLES_POWER: u8 = 19;

    fn new(password: &Password) -> Result<Self> {
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt)
            .map_err(|e| anyhow::anyhow!("reading random bytes from the system: {e}"))?;
        Ok(Self {
            password: sevenz_rust2::Password::new(password.text()),
            salt,
        })
    }

    fn methods(&self, lzma: Lzma2Options) -> Result<Vec<EncoderConfiguration>> {
        let mut iv = [0u8; 16];
        getrandom::fill(&mut iv)
            .map_err(|e| anyhow::anyhow!("reading random bytes from the system: {e}"))?;
        let aes = sevenz_rust2::encoder_options::AesEncoderOptions {
            password: self.password.clone(),
            iv,
            salt: self.salt,
            num_cycles_power: Self::CYCLES_POWER,
        };
        Ok(vec![aes.into(), lzma.into()])
    }
}

#[cfg(not(feature = "sevenz-aes256"))]
struct Sealer;

#[cfg(not(feature = "sevenz-aes256"))]
impl Sealer {
    fn new(_: &Password) -> Result<Self> {
        bail!("7z packing encryption is not available in this build. Nothing was written")
    }

    fn methods(&self, _: Lzma2Options) -> Result<Vec<EncoderConfiguration>> {
        bail!("7z packing encryption is not available in this build. Nothing was written")
    }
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

/// A file already read, for the thread that compresses it. It ends early
/// when the run is asked to stop, since one file can take seconds.
struct Loaded<'a> {
    data: io::Cursor<Vec<u8>>,
    stop: &'a AtomicBool,
}

impl Read for Loaded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(Stopped));
        }
        self.data.read(buf)
    }
}

/// What reaches the archive, in its order.
enum Step<'a> {
    /// A folder or an empty file.
    Empty(&'a Entry, ArchiveEntry),
    Block(&'a Entry, Result<PreparedBlock, sevenz_rust2::Error>),
    /// A file compressed as it is read, once nothing else is under way.
    Large(&'a Entry, ArchiveEntry, File, Option<Identity>),
}

struct Adding<'a, 'r> {
    writer: ArchiveWriter<io::BufWriter<File>>,
    entries: std::slice::Iter<'a, Entry>,
    sealer: Option<Sealer>,
    threads: usize,
    room: u64,
    stop: &'a AtomicBool,
    read: &'r mut dyn FnMut(u64),
    begun: usize,
}

fn describe(e: &Entry) -> ArchiveEntry {
    let mut entry = match e.kind {
        Kind::Dir => ArchiveEntry::new_directory(&e.name),
        _ => ArchiveEntry::new_file(&e.name),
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
    entry
}

/// Says so if a file changed since it was opened, when it was `id`.
fn unchanged(e: &Entry, id: Option<Identity>, file: &File) -> Result<()> {
    check_source_meta(e, id, file, e.size(), "while it was read").map_err(anyhow::Error::msg)
}

impl<'a> Adding<'a, '_> {
    fn methods(&self, lzma: Lzma2Options) -> Result<Vec<EncoderConfiguration>> {
        match &self.sealer {
            Some(sealer) => sealer.methods(lzma),
            None => Ok(vec![lzma.into()]),
        }
    }

    fn give_entry(&mut self, e: &'a Entry, queue: &mut Queue<'a, Step<'a>>) -> Result<()> {
        let size = match e.kind {
            Kind::Dir => {
                queue.ready(Step::Empty(e, describe(e)));
                return Ok(());
            }
            Kind::Link(_) => bail!("cannot pack a symbolic link in 7z"),
            Kind::File(size) => size,
        };
        let file = platform::open_read_no_follow(&e.path)?;
        check_source_meta(e, e.id, &file, size, "since the folder was listed")
            .map_err(anyhow::Error::msg)?;
        let id = e.id.map(|id| platform::settled_identity(&file, id));
        let entry = describe(e);
        if size == 0 {
            queue.ready(Step::Empty(e, entry));
            return Ok(());
        }
        if size > CHUNK {
            // It takes all the room there is, so nothing is read ahead.
            queue.ready_holding(self.room, Step::Large(e, entry, file, id));
            return Ok(());
        }
        let mut data = Vec::with_capacity(size as usize);
        let mut source = Source {
            file: io::BufReader::with_capacity(READ, (&file).take(size.saturating_add(1))),
            remaining: size,
            stop: self.stop,
            read: &mut *self.read,
        };
        let mut buf = vec![0; READ];
        loop {
            match source.read(&mut buf)? {
                0 => break,
                n => data.extend_from_slice(&buf[..n]),
            }
        }
        unchanged(e, id, &file)?;
        let mut options = Lzma2Options::from_level(6);
        options.set_dictionary_size(dictionary(size) as u32);
        let methods = Arc::new(self.methods(options)?);
        let stop = self.stop;
        queue.run(held(size), move || {
            let source = SourceReader::new(Loaded {
                data: io::Cursor::new(data),
                stop,
            });
            Step::Block(e, prepare_block(methods, vec![entry], vec![source]))
        });
        Ok(())
    }

    /// Compresses a file larger than [`CHUNK`] on as many threads as there
    /// is memory for.
    fn add_large(
        &mut self,
        e: &Entry,
        entry: ArchiveEntry,
        file: File,
        id: Option<Identity>,
    ) -> Result<()> {
        let threads = chunk_threads(self.threads, self.room);
        // Only the workspace's patched encoder cuts the single-thread
        // stream at exactly the same offsets as the parallel encoder.
        // With crates.io's copy use one stream on every machine.
        let mut options = if cfg!(lzma_snapshot) {
            Lzma2Options::from_level_mt(6, threads, CHUNK)
        } else {
            Lzma2Options::from_level(6)
        };
        let cancel = Arc::new(AtomicBool::new(false));
        options.set_cancellation(cancel.clone());
        let methods = self.methods(options)?;
        self.writer.set_content_methods(methods);
        let size = e.size();
        let source = Source {
            file: io::BufReader::with_capacity(128 * 1024, (&file).take(size.saturating_add(1))),
            remaining: size,
            stop: self.stop,
            read: &mut *self.read,
        };
        let (writer, stop) = (&mut self.writer, self.stop);
        let pushed = std::thread::scope(|scope| {
            // The end of a file is seconds of compression after its last
            // read, and only the flag the encoder has reaches it there.
            let (done, running) = mpsc::channel::<()>();
            scope.spawn(move || {
                let poll = Duration::from_millis(100);
                while running.recv_timeout(poll) == Err(RecvTimeoutError::Timeout) {
                    cancel.store(stop.load(Ordering::Relaxed), Ordering::Relaxed);
                }
            });
            let pushed = writer.push_archive_entry(entry, Some(source)).map(|_| ());
            drop(done);
            pushed
        });
        if let Err(err) = pushed {
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            return Err(error(err));
        }
        // The block's CRC covers whatever the writer read, even across an
        // edit.
        unchanged(e, id, &file)
    }
}

impl<'a> Work<'a, Step<'a>> for Adding<'a, '_> {
    fn give(&mut self, queue: &mut Queue<'a, Step<'a>>) -> Result<bool> {
        let Some(e) = self.entries.next() else {
            return Ok(false);
        };
        if self.stop.load(Ordering::Relaxed) {
            return Err(Stopped.into());
        }
        self.give_entry(e, queue).with_context(|| adding(e))?;
        Ok(true)
    }

    fn take(&mut self, step: Step<'a>) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Stopped.into());
        }
        crash_before(self.begun);
        self.begun += 1;
        match step {
            Step::Empty(e, entry) => self
                .writer
                .push_archive_entry(entry, None::<Source>)
                .map(|_| ())
                .map_err(error)
                .with_context(|| adding(e)),
            Step::Block(e, block) => block
                .and_then(|block| self.writer.push_prepared_block(block).map(|_| ()))
                .map_err(error)
                .with_context(|| adding(e)),
            Step::Large(e, entry, file, id) => self
                .add_large(e, entry, file, id)
                .with_context(|| adding(e)),
        }
    }
}

fn adding(e: &Entry) -> String {
    format!("adding {}", platform::shown_path(&e.path))
}

pub(super) fn write(
    plan: &Plan,
    file: File,
    password: Option<&Password>,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<File> {
    let threads = threads::threads();
    let room = budget(threads, platform::available_memory());
    write_on(threads, room, plan, file, password, stop, read)
}

fn write_on(
    threads: usize,
    room: u64,
    plan: &Plan,
    file: File,
    password: Option<&Password>,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<File> {
    // The writer normally leaves the first 32 bytes blank until finish.
    // Mark the temporary file now so a retry recognizes an interrupted pack.
    let mut file = io::BufWriter::with_capacity(WRITE_BUFFER, file);
    file.write_all(SIGNATURE)
        .context("starting the 7z archive")?;
    let mut adding = Adding {
        writer: ArchiveWriter::new(file).map_err(error)?,
        entries: plan.entries.iter(),
        sealer: password.map(Sealer::new).transpose()?,
        threads,
        room,
        stop,
        read,
        begun: 0,
    };
    // The queue checks its threshold before reading the next file. Reserve
    // space for that file even when it needs the largest dictionary.
    let ahead = if threads == 1 { 0 } else { room - held(CHUNK) };
    threads::in_order(threads, ahead, &mut adding)?;
    let Adding {
        mut writer, sealer, ..
    } = adding;
    if let Some(sealer) = &sealer {
        // Give the header a fresh IV even when the archive holds no data
        // blocks, or the last entry's options would be reused for it.
        writer.set_content_methods(sealer.methods(Lzma2Options::from_level(6))?);
    }
    let file = writer.finish().context("writing the archive's index")?;
    file.into_inner()
        .map_err(|e| e.into_error())
        .context("flushing the archive to disk")
}

pub(super) fn verify(
    file: &File,
    plan: &Plan,
    password: Option<&Password>,
    stop: &AtomicBool,
) -> Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(Stopped.into());
    }
    // A valid 7z can still have a layout that cannot be freed in place.
    // Use the locked file itself, then drop the extraction index before
    // reading the blocks back with sevenz-rust2.
    let storage = Arc::new(Storage::open_held(file, &plan.temp, false)?);
    archive::open(&storage, None, password.map(|p| p.text()), None)?;
    let sevenz_password = password
        .map(|p| sevenz_rust2::Password::new(p.text()))
        .unwrap_or_default();
    let mut reader = ArchiveReader::new(file, sevenz_password).map_err(error)?;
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
    use std::time::SystemTime;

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

    #[cfg(feature = "sevenz-aes256")]
    fn encrypted_plan(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Plan) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        for (name, data) in files {
            let path = src.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, data).unwrap();
        }
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, true).unwrap();
        (tmp, plan)
    }

    #[cfg(feature = "sevenz-aes256")]
    fn wide(name: &str) -> Vec<u8> {
        name.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[cfg(feature = "sevenz-aes256")]
    #[test]
    fn an_encrypted_pack_round_trips_with_its_password_only() {
        let password = super::super::Password::new("caf\u{e9} hunter2").unwrap();
        let file_data = b"original data".repeat(100);
        let files: &[(&str, &[u8])] = &[
            ("file", &file_data),
            ("dir/the-hidden-name-7f3a.txt", b"secret contents"),
            ("empty.txt", b""),
        ];
        let (_tmp, plan) = encrypted_plan(files);
        let stop = AtomicBool::new(false);
        let report =
            pack::pack(&plan, Format::SevenZ, Some(&password), &stop, &mut |_| {}).unwrap();
        assert!(report.left.is_empty() && !plan.temp.exists());
        assert!(
            report.size <= plan.needed,
            "{} > {}",
            report.size,
            plan.needed
        );

        let path = &plan.archive;
        let mut reader = ArchiveReader::new(
            File::open(path).unwrap(),
            sevenz_rust2::Password::new("caf\u{e9} hunter2"),
        )
        .unwrap();
        assert_eq!(reader.read_file("file").unwrap(), files[0].1);
        assert_eq!(
            reader.read_file("dir/the-hidden-name-7f3a.txt").unwrap(),
            files[1].1
        );
        assert_eq!(reader.archive().files.len(), 4);

        assert!(
            ArchiveReader::new(File::open(path).unwrap(), sevenz_rust2::Password::empty()).is_err(),
            "opened without a password"
        );
        assert!(
            ArchiveReader::new(
                File::open(path).unwrap(),
                sevenz_rust2::Password::new("not the password")
            )
            .is_err(),
            "opened with another password"
        );

        // The index is encrypted too: neither the plain nor the UTF-16LE name
        // can be read from the archive without the password.
        let bytes = fs::read(path).unwrap();
        for name in ["the-hidden-name-7f3a.txt", "empty.txt"] {
            let plain = name.as_bytes();
            let wide = wide(name);
            assert!(
                !bytes.windows(plain.len()).any(|w| w == plain)
                    && !bytes.windows(wide.len()).any(|w| w == wide),
                "{name} is readable in the archive"
            );
        }
    }

    #[cfg(feature = "sevenz-aes256")]
    #[test]
    fn an_encrypted_pack_encrypts_each_block_and_its_header() {
        let password = super::super::Password::new("test password").unwrap();
        let (_tmp, plan) = encrypted_plan(&[
            ("a", b"first block of data"),
            ("b", b"second block of data"),
        ]);
        let stop = AtomicBool::new(false);
        pack::pack(&plan, Format::SevenZ, Some(&password), &stop, &mut |_| {}).unwrap();
        let reader = ArchiveReader::new(
            File::open(&plan.archive).unwrap(),
            sevenz_rust2::Password::new("test password"),
        )
        .unwrap();
        assert_eq!(reader.archive().blocks.len(), 2);
        for block in &reader.archive().blocks {
            let ids: Vec<_> = block.coders.iter().map(|c| c.encoder_method_id()).collect();
            assert!(ids.contains(&sevenz_rust2::EncoderMethod::ID_AES256_SHA256));
            assert!(ids.contains(&sevenz_rust2::EncoderMethod::ID_LZMA2));
        }
    }

    #[cfg(feature = "sevenz-aes256")]
    #[test]
    fn identical_files_are_encrypted_differently() {
        let password = super::super::Password::new("test password").unwrap();
        let data = b"the same plaintext in both files".repeat(1000);
        let (_tmp, plan) =
            encrypted_plan(&[("one.bin", data.as_slice()), ("two.bin", data.as_slice())]);
        let stop = AtomicBool::new(false);
        pack::pack(&plan, Format::SevenZ, Some(&password), &stop, &mut |_| {}).unwrap();
        let bytes = fs::read(&plan.archive).unwrap();
        let reader = ArchiveReader::new(
            File::open(&plan.archive).unwrap(),
            sevenz_rust2::Password::new("test password"),
        )
        .unwrap();
        let archive = reader.archive();
        assert_eq!(archive.blocks.len(), 2);
        let base = sevenz_rust2::SIGNATURE_HEADER_SIZE as usize + archive.pack_pos() as usize;
        let first = archive.stream_map.block_first_pack_stream_index();
        let offsets = archive.stream_map.pack_stream_offsets();
        let sizes = archive.pack_sizes();
        let ciphertext = |block: usize| {
            let stream = first[block];
            let start = base + offsets[stream] as usize;
            let end = start + sizes[stream] as usize;
            &bytes[start..end]
        };
        let one = ciphertext(0);
        let two = ciphertext(1);
        assert_eq!(one.len(), two.len());
        assert_ne!(one, two, "both files reused the same IV");
    }

    #[cfg(feature = "sevenz-aes256")]
    #[test]
    fn an_encrypted_pack_with_no_data_blocks_hides_its_names() {
        let password = super::super::Password::new("test password").unwrap();
        let (_tmp, plan) = encrypted_plan(&[("top-secret-empty-name.txt", b"")]);
        let hidden_dir = plan.source.join("hidden-empty-dir");
        fs::create_dir(&hidden_dir).unwrap();
        let plan = pack::plan(&plan.source, &plan.archive, Format::SevenZ, true).unwrap();
        let stop = AtomicBool::new(false);
        pack::pack(&plan, Format::SevenZ, Some(&password), &stop, &mut |_| {}).unwrap();

        let bytes = fs::read(&plan.archive).unwrap();
        for name in ["top-secret-empty-name.txt", "hidden-empty-dir"] {
            let plain = name.as_bytes();
            let wide = wide(name);
            assert!(
                !bytes.windows(plain.len()).any(|w| w == plain)
                    && !bytes.windows(wide.len()).any(|w| w == wide),
                "{name} is readable in the archive"
            );
        }
        assert!(
            ArchiveReader::new(File::open(&plan.archive).unwrap(), Default::default()).is_err()
        );
        let mut reader = ArchiveReader::new(
            File::open(&plan.archive).unwrap(),
            sevenz_rust2::Password::new("test password"),
        )
        .unwrap();
        let mut names: Vec<_> = reader
            .archive()
            .files
            .iter()
            .map(|e| (e.name().to_string(), e.is_directory()))
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            names,
            [
                ("hidden-empty-dir".into(), true),
                ("top-secret-empty-name.txt".into(), false)
            ]
        );
        assert_eq!(reader.read_file("top-secret-empty-name.txt").unwrap(), b"");
    }

    #[cfg(feature = "sevenz-aes256")]
    #[test]
    fn an_encrypted_pack_stays_within_the_planned_space() {
        let password = super::super::Password::new("test password").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        let mut next = 1u32;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|i| {
                    next = next.wrapping_mul(1664525).wrapping_add(1013904223);
                    (next >> 16) as u8 ^ i as u8
                })
                .collect()
        };
        let sizes = [
            0usize, 1, 15, 16, 17, 63, 64, 65, 1023, 1024, 1025, 65_536, 70_000,
        ];
        for (i, size) in sizes.into_iter().enumerate() {
            let name = format!("{}-{}.bin", "long-\u{65e5}\u{672c}\u{8a9e}-".repeat(4), i);
            fs::write(src.join(name), noise(size)).unwrap();
        }
        for i in 0..24 {
            fs::write(src.join(format!("small-{i}.txt")), noise(i * 31)).unwrap();
        }
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, true).unwrap();
        let stop = AtomicBool::new(false);
        let report =
            pack::pack(&plan, Format::SevenZ, Some(&password), &stop, &mut |_| {}).unwrap();
        assert!(
            report.size <= plan.needed,
            "{} > {}",
            report.size,
            plan.needed
        );
        let reader = ArchiveReader::new(
            File::open(&plan.archive).unwrap(),
            sevenz_rust2::Password::new("test password"),
        )
        .unwrap();
        assert_eq!(reader.archive().files.len(), 37);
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
        let mut file = write(
            &plan,
            tempfile::tempfile().unwrap(),
            None,
            &stop,
            &mut |_| {},
        )
        .unwrap();

        // sevenz-rust2 can recover the index by searching the end of the
        // file. In-place extraction needs to know where that index starts.
        file.seek(SeekFrom::Start(8)).unwrap();
        file.write_all(&[0; 24]).unwrap();
        let reader = ArchiveReader::new(&file, Default::default()).unwrap();
        assert_eq!(reader.archive().files[0].name(), "file");
        let err = verify(&file, &plan, None, &stop).unwrap_err();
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
        assert!(verify(&file, &plan, None, &stop).is_err());
    }

    #[test]
    fn large_files_respect_both_limits() {
        for (cores, available, expected) in [
            (1, Some(16 << 30), 1),
            (2, Some(16 << 30), 2),
            (16, Some(16 << 30), 4),
            (16, Some(1 << 30), 1),
            (16, None, 1),
        ] {
            let room = budget(cores, available);
            assert!(room <= MAX_MEMORY);
            assert_eq!(chunk_threads(cores, room), expected);
        }
    }

    /// Words picked by a small generator, one phrase of them over and over
    /// so that LZMA is quick with it.
    fn text(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        let mut phrase = Vec::new();
        while phrase.len() < 1_000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            phrase.extend_from_slice(format!("{} {:x} ", x % 1000, x >> 20).as_bytes());
        }
        phrase.into_iter().cycle().take(len).collect()
    }

    /// Where the dictionary is reset in an LZMA2 stream, in bytes of its
    /// output, and how long the output is.
    fn resets(mut stream: &[u8]) -> (Vec<u64>, u64) {
        let (mut at, mut resets) = (0, Vec::new());
        loop {
            let control = stream[0];
            let be16 = |i: usize| u64::from(u16::from_be_bytes([stream[i], stream[i + 1]]));
            if control == 1 || control >= 0xE0 {
                resets.push(at);
            }
            let (unpacked, chunk) = match control {
                0 => return (resets, at),
                1 | 2 => (be16(1) + 1, 3 + be16(1) + 1),
                0x80.. => (
                    (u64::from(control & 0x1F) << 16) + be16(1) + 1,
                    5 + u64::from(control >= 0xC0) + be16(3) + 1,
                ),
                _ => panic!("no chunk starts with {control:#x}"),
            };
            at += unpacked;
            stream = &stream[chunk as usize..];
        }
    }

    /// The number of threads never shows in the archive. The file longer
    /// than a chunk restarts at each one, and no other file does.
    #[test]
    fn every_number_of_threads_writes_the_same_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("folder/empty")).unwrap();
        // Start the next chunk with stored data, then compressible text.
        // The first compressed packet must keep the preceding dictionary.
        let mut long = text(CHUNK as usize, 1);
        let mut x = 42u32;
        long.extend((0..160_000).map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        }));
        long.extend(text(300_000, 3));
        let files = [
            ("a-long", long),
            ("b-empty", Vec::new()),
            ("c-dictionary", text(DICTIONARY as usize + 1, 2)),
            ("folder/one", b"1".to_vec()),
            ("folder/two", text(70_000, 3)),
            ("z-last", text(1_000_001, 4)),
        ];
        for (name, data) in &files {
            fs::write(src.join(name), data).unwrap();
        }
        let plan = pack::plan(&src, &tmp.path().join("out.7z"), Format::SevenZ, false).unwrap();
        let stop = AtomicBool::new(false);
        let written = |threads| {
            let path = tmp.path().join(format!("{threads}.7z"));
            let mut read = 0;
            let file = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            let file = write_on(threads, MAX_MEMORY, &plan, file, None, &stop, &mut |n| {
                read += n
            })
            .unwrap();
            assert_eq!(read, plan.bytes);
            verify(&file, &plan, None, &stop).unwrap();
            fs::read(path).unwrap()
        };
        let one = written(1);
        assert!(one.len() as u64 <= plan.needed);
        assert!(one == written(3), "it differs on 3 threads");

        let mut reader = ArchiveReader::new(io::Cursor::new(&one), Default::default()).unwrap();
        for (name, data) in &files {
            assert!(reader.read_file(name).unwrap() == *data, "{name} differs");
        }
        let archive = reader.archive();
        let base = sevenz_rust2::SIGNATURE_HEADER_SIZE as usize + archive.pack_pos() as usize;
        let offsets = archive.stream_map.pack_stream_offsets();
        for (i, (name, data)) in files.iter().filter(|(_, d)| !d.is_empty()).enumerate() {
            let (resets, len) = resets(&one[base + offsets[i] as usize..]);
            assert_eq!(len, data.len() as u64, "{name}");
            let want: Vec<u64> = if cfg!(lzma_snapshot) {
                (0..len).step_by(CHUNK as usize).collect()
            } else {
                vec![0]
            };
            assert_eq!(resets, want, "{name}");
        }
    }

    /// A stop is heard inside a file that is compressed alone, and once all
    /// of it is read, while its last chunks are still being compressed.
    #[test]
    fn a_stop_during_a_long_file_removes_the_partial_archive() {
        let long = CHUNK as usize + 1000;
        let (_tmp, plan) = planned(&text(long, 5));
        for after in [1, plan.bytes] {
            let stop = AtomicBool::new(false);
            let mut bytes = 0;
            let err = pack::pack(&plan, Format::SevenZ, None, &stop, &mut |n| {
                bytes += n;
                stop.store(bytes >= after, Ordering::Relaxed);
            })
            .unwrap_err();
            assert!(err.is::<Stopped>(), "{err:#}");
            assert!(!plan.temp.exists() && !plan.archive.exists());
        }
    }
}
