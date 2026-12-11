//! Extraction from a pipe: `curl URL | hatchzip extract -`.
//!
//! The archive is never on disk, so nothing is truncated and nothing is
//! journaled: a tar, compressed or not, is read front to back and each entry
//! is written as it arrives. Formats whose index is at the end (ZIP, 7z) are
//! refused, as is RAR, which only the in-place path reads.
//!
//! A pipe cannot be resumed. A rerun reads the whole stream again, so it has
//! to finish without harming what the first run, or anyone, left in the
//! output folder. Two rules make that safe:
//!
//! - A file is written under its name plus [`PIPE_PART_SUFFIX`], flushed, and
//!   only then renamed to its name without replacing anything. A file under
//!   its own name is therefore always whole.
//! - Anything already at an entry's path is kept as it is, and the entry is
//!   read past. The only thing a run removes is a leftover part file of an
//!   earlier stream run, which holds nothing the stream can't give again.
//!
//! There is no total size to plan the space with. Each file is checked
//! against the free space before it is written, with the size its tar header
//! gives, and the run stops with [`NoSpace`] when one does not fit.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::archive::targz::{Group, HeaderTooLarge, MAX_HEADER, group};
use crate::archive::{Damaged, Item, Kind, tar::describe};
use crate::engine::{self, CaseClashes, PIPE_PART_SUFFIX, human, link_on_the_way};
use crate::journal::Link;
use crate::{chosen, folders, fsutil, platform, session};

/// How the tar in the stream is compressed, from its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packing {
    Tar,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl Packing {
    pub fn name(self) -> &'static str {
        match self {
            Packing::Tar => "tar",
            Packing::Gzip => "tar.gz",
            Packing::Bzip2 => "tar.bz2",
            Packing::Xz => "tar.xz",
            Packing::Zstd => "tar.zst",
        }
    }
}

/// The stream stopped because the output's disk has too little room for the
/// next file. Everything before it is extracted and whole.
#[derive(Debug)]
pub struct NoSpace(String);

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoSpace {}

/// What [`extract`] did.
#[derive(Debug, Default)]
pub struct Streamed {
    pub output: PathBuf,
    pub packing: Option<Packing>,
    pub files: u64,
    pub bytes: u64,
    pub folders: u64,
    pub links: u64,
    /// Entries whose path was already taken in the output folder, which were
    /// read past and not written.
    pub kept: Vec<PathBuf>,
}

/// Reads one tar, compressed or not, from `input` and writes its entries
/// into `out`, leaving everything already there as it is. `keep_free` is the
/// space left free on the output's disk. An error after the first file names
/// how many were extracted, since those stay.
pub fn extract(input: impl Read, out: &Path, keep_free: u64) -> Result<Streamed> {
    let mut input = input;
    let mut head = Vec::with_capacity(MAGIC_LEN);
    (&mut input)
        .take(MAGIC_LEN as u64)
        .read_to_end(&mut head)
        .context("reading standard input")?;
    let packing = sniff(&head)?;
    session::check_destination(out, false)?;
    fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let _lock = lock_output(out)?;

    let joined = io::Cursor::new(head).chain(input);
    let decoded: Box<dyn Read> = match packing {
        Packing::Tar => Box::new(joined),
        Packing::Gzip => Box::new(flate2::read::MultiGzDecoder::new(joined)),
        Packing::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(joined)),
        Packing::Xz => Box::new(lzma_rust2::XzReader::new(joined, true)),
        Packing::Zstd => {
            Box::new(zstd::stream::read::Decoder::new(joined).context("starting the zstd decoder")?)
        }
    };
    let mut ended = Ended {
        inner: decoded,
        eof: false,
    };
    let mut done = Streamed {
        output: out.to_path_buf(),
        packing: Some(packing),
        ..Streamed::default()
    };
    let read = read_entries(&mut ended, out, keep_free, &mut done);
    let read = read.and_then(|links_and_folders| {
        // A download cut off between two entries looks like a tar that just
        // ends; only the end marker tells them apart.
        if ended.eof {
            return Err(Damaged(anyhow!(
                "the stream ended before the tar's end marker, so it was cut off, such as by a \
                 download that stopped"
            ))
            .into());
        }
        // The decoder checks its stream's checksum when it reaches the end,
        // which the tar's end marker usually comes before.
        io::copy(&mut ended, &mut io::sink()).map_err(|e| {
            Damaged(anyhow!(
                "the {} stream does not decode to its end ({e}), so the files written may be \
                 damaged",
                packing.name()
            ))
        })?;
        Ok(links_and_folders)
    });
    let (links, made) = match read {
        Ok(v) => v,
        Err(e) => return Err(stopped(e, &done)),
    };
    engine::make_links_unflushed(&links, out).map_err(|e| stopped(e, &done))?;
    done.links = links.len() as u64;
    folders::apply(&made, out).map_err(|e| stopped(e, &done))?;
    Ok(done)
}

/// Holds the output folder for one `extract -` run. A second run into the
/// same folder would remove this one's part files as leftovers, or this
/// run's batch would give the second one's half-written file its name, so
/// it is refused. The lock is on `locks/pipe-<volume>-<file>` in the state
/// folder, named after the output folder itself, so two paths to one folder
/// share it and nothing is created in the output. The file is never
/// removed: one left behind is harmless, and removing it would let a run
/// lock a file another run can no longer find.
fn lock_output(out: &Path) -> Result<File> {
    let shown = platform::shown_path(out);
    let real = fs::canonicalize(out).with_context(|| format!("resolving {shown}"))?;
    let id = platform::path_identity(&real).with_context(|| format!("reading {shown}"))?;
    let dir = chosen::locks_dir().ok_or_else(|| {
        anyhow!(
            "there is no state folder to lock {shown} in, which keeps a second `extract -` out \
             of it; extraction refused"
        )
    })?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(format!("pipe-{:x}-{:x}", id.volume, id.file));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match platform::try_lock_file(&file) {
        Ok(()) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => bail!(
            "another `hatchzip extract -` is extracting into {shown}. Wait for it to finish or \
             stop it, then run this again. Nothing was extracted"
        ),
        Err(e) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

/// The bytes [`sniff`] looks at.
const MAGIC_LEN: usize = 6;

fn sniff(head: &[u8]) -> Result<Packing> {
    let save_first = |what: &str| {
        anyhow!(
            "standard input is {what}, which cannot be extracted from a pipe. Save it to a file \
             first, then run `hatchzip extract FILE`, which extracts it in place"
        )
    };
    Ok(match head {
        [] => {
            bail!("standard input is empty: pipe a tar, .tar.gz, .tar.bz2, .tar.xz or .tar.zst in")
        }
        [b'P', b'K', 3 | 5 | 7, 4 | 6 | 8, ..] => {
            return Err(save_first(
                "a ZIP archive, whose index is at its end where a pipe arrives last",
            ));
        }
        [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C] => {
            return Err(save_first(
                "a 7z archive, whose index is at its end where a pipe arrives last",
            ));
        }
        [b'R', b'a', b'r', b'!', 0x1A, 0x07] => return Err(save_first("a RAR archive")),
        [0x1F, 0x8B, ..] => Packing::Gzip,
        [b'B', b'Z', b'h', ..] => Packing::Bzip2,
        [0xFD, b'7', b'z', b'X', b'Z', 0x00] => Packing::Xz,
        [0x28, 0xB5, 0x2F, 0xFD, ..] => Packing::Zstd,
        _ => Packing::Tar,
    })
}

/// Notes on an error how much of the stream was extracted before it.
fn stopped(e: anyhow::Error, done: &Streamed) -> anyhow::Error {
    if done.files == 0 && done.kept.is_empty() {
        return e;
    }
    let files = match done.files {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
    };
    let note = format!(
        "{files} ({}) {} extracted into {} before this and {} kept. Running the same \
         command again reads the stream from the start and keeps every file already there",
        human(done.bytes),
        if done.files == 1 { "was" } else { "were" },
        done.output.display(),
        if done.files == 1 { "is" } else { "are" },
    );
    // The markers front ends look for stay outermost.
    if let Some(n) = e.downcast_ref::<NoSpace>() {
        return NoSpace(format!("{n}. {note}")).into();
    }
    if e.is::<Damaged>() {
        return Damaged(anyhow!("{e:#}. {note}")).into();
    }
    // What stopped the run reads first, then what it left.
    anyhow!("{e:#}. {note}")
}

/// A reader that remembers whether it reached its end.
struct Ended<R> {
    inner: R,
    eof: bool,
}

impl<R: Read> Read for Ended<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 && !buf.is_empty() {
            self.eof = true;
        }
        Ok(n)
    }
}

/// Writes every entry, and returns the links to make and the folders to
/// set at the end, once nothing more is written inside them. Files still
/// waiting for their names when it stops, for whatever reason, are given
/// them: each is whole.
fn read_entries(
    input: &mut impl Read,
    out: &Path,
    keep_free: u64,
    done: &mut Streamed,
) -> Result<(Vec<Link>, Vec<folders::Folder>)> {
    let mut batch = Batch::default();
    let read = read_all(input, out, keep_free, done, &mut batch);
    let named = batch.commit(out, done);
    let read = read?;
    named?;
    Ok(read)
}

fn not_a_tar(err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!(
        "standard input is not a tar archive, or a compressed one ({err}). Pipe a tar, .tar.gz, \
         .tar.bz2, .tar.xz or .tar.zst in"
    )
}

/// Reads the records of the next entry's header into `headers`: any GNU
/// long-name, long-link and pax records with their data, then the entry's
/// own header. [`group`] refuses records over [`MAX_HEADER`] before their
/// data is read, so a stream can't make the run hold an unbounded name in
/// memory. `false` at the tar's end marker, or where the stream ends.
fn next_header(input: &mut impl Read, headers: &mut Vec<u8>, first: bool) -> Result<bool> {
    headers.clear();
    loop {
        // Too many records is refused as such; any other record that does
        // not add up is a stream that is damaged or cut off.
        let grouped = group(headers).map_err(|e| {
            if e.is::<HeaderTooLarge>() {
                e
            } else if first && !valid_header(headers) {
                not_a_tar(format!("{e:#}"))
            } else {
                Damaged(e).into()
            }
        })?;
        match grouped {
            Group::Complete => return Ok(true),
            Group::End => return Ok(false),
            Group::Need(needed) => {
                let got = input
                    .by_ref()
                    .take(needed as u64)
                    .read_to_end(headers)
                    .map_err(|e| Damaged(anyhow!("reading the tar headers: {e}")))?;
                if got != needed {
                    if headers.is_empty() {
                        return Ok(false);
                    }
                    if first && headers.len() < 512 {
                        return Err(not_a_tar("it ends inside its first header"));
                    }
                    return Err(Damaged(anyhow!(
                        "the stream ended inside a tar header, so it was cut off"
                    ))
                    .into());
                }
            }
        }
    }
}

/// Whether `held` starts with a tar header block whose checksum adds up,
/// which tells a tar with a broken record from input that is no tar.
fn valid_header(held: &[u8]) -> bool {
    let Some(block) = held.get(..512) else {
        return false;
    };
    let Ok(stored) = ::tar::Header::from_byte_slice(block).cksum() else {
        return false;
    };
    // The checksum counts its own 8 bytes as spaces.
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(i, b)| u32::from(if (148..156).contains(&i) { b' ' } else { *b }))
        .sum();
    sum == stored
}

/// Reads past what is left of the entry `size` bytes long whose header
/// `input` was last read to, and past the padding after it.
fn skip_rest(input: &mut impl Read, size: u64, read: u64) -> Result<()> {
    let left = size
        .checked_next_multiple_of(512)
        .and_then(|end| end.checked_sub(read))
        .ok_or_else(|| Damaged(anyhow!("reading the tar headers: an entry size is invalid")))?;
    let skipped = io::copy(&mut input.by_ref().take(left), &mut io::sink())
        .map_err(|e| Damaged(anyhow!("reading the tar: {e}")))?;
    if skipped != left {
        return Err(Damaged(anyhow!(
            "the stream ended inside an entry, so it was cut off"
        ))
        .into());
    }
    Ok(())
}

fn read_all(
    input: &mut impl Read,
    out: &Path,
    keep_free: u64,
    done: &mut Streamed,
    batch: &mut Batch,
) -> Result<(Vec<Link>, Vec<folders::Folder>)> {
    let mut ahead = Ahead::default();
    let mut headers = Vec::new();
    let mut first = true;
    while next_header(input, &mut headers, first)? {
        let last = ::tar::Header::from_byte_slice(&headers[headers.len() - 512..]);
        if last.entry_type().is_gnu_sparse() {
            bail!(
                "'{}' is a sparse file, which is not supported",
                String::from_utf8_lossy(&last.path_bytes())
            );
        }
        // The tar crate resolves the long-name and pax records from the
        // bounded copy, then reads the entry's data from the stream itself.
        let mut counted = Counted {
            inner: &mut *input,
            read: 0,
        };
        let size = {
            let mut archive = ::tar::Archive::new(io::Cursor::new(&headers).chain(&mut counted));
            let mut records = archive.entries().context("reading the tar")?;
            let mut e = records
                .next()
                .ok_or_else(|| Damaged(anyhow!("reading the tar headers: an entry is incomplete")))?
                .map_err(|err| {
                    if first {
                        not_a_tar(err)
                    } else {
                        Damaged(anyhow!("reading the tar headers: {err}")).into()
                    }
                })?;
            if e.header().entry_type().is_pax_global_extensions() && e.size() > MAX_HEADER {
                bail!("reading the tar headers: a global pax record exceeds 1 MiB");
            }
            first = false;
            entry(&mut e, out, keep_free, done, batch, &mut ahead)?;
            e.size()
        };
        let read = counted.read;
        skip_rest(input, size, read)?;
    }
    Ok((ahead.links, ahead.made.into_values().flatten().collect()))
}

/// What the entries so far leave for the end of the run, and the paths they
/// took.
#[derive(Default)]
struct Ahead {
    /// Links to make once every file is written.
    links: Vec<Link>,
    /// Folders the run created, with the metadata to set on them last.
    made: HashMap<PathBuf, Option<folders::Folder>>,
    seen: Seen,
}

/// Counts the bytes an entry's data took from the stream.
struct Counted<R> {
    inner: R,
    read: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

/// Writes one entry, or notes what is to be made of it at the end.
fn entry<R: Read>(
    e: &mut ::tar::Entry<'_, R>,
    out: &Path,
    keep_free: u64,
    done: &mut Streamed,
    batch: &mut Batch,
    ahead: &mut Ahead,
) -> Result<()> {
    let Ahead { links, made, seen } = ahead;
    let Some((item, target)) = describe(e)? else {
        return Ok(());
    };
    let path = &item.path;
    check_name(path, out)?;
    seen.add(path, &item.kind, out)?;
    let dest = out.join(path);
    let taken = fs::symlink_metadata(&dest);
    match &item.kind {
        Kind::Dir => {
            match taken {
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!(
                    "{} is not a folder, where the archive has one; extraction stopped",
                    dest.display()
                ),
                Err(_) => {
                    create_folders(out, path, made)?;
                    if made.contains_key(path) {
                        done.folders += 1;
                    }
                }
            }
            if let Some(pending) = made.get_mut(path)
                && let Some(folder) = folders::Folder::from_item(&item)
            {
                *pending = Some(folder);
            }
        }
        _ if taken.is_ok() => {
            io::copy(e, &mut io::sink()).map_err(|err| unreadable(err, path))?;
            done.kept.push(path.clone());
        }
        Kind::Symlink => {
            if !platform::SYMLINKS || platform::android_rules_forced() {
                bail!(
                    "'{}' is a symbolic link, which Android's shared storage cannot hold; \
                         extraction stopped",
                    path.display()
                );
            }
            let target = String::from_utf8(target.unwrap_or_default()).map_err(|_| {
                anyhow!("the target of link '{}' is not valid UTF-8", path.display())
            })?;
            links.push(Link {
                path: path.clone(),
                target: PathBuf::from(target),
                hard: false,
            });
        }
        Kind::HardLink(to) => links.push(Link {
            path: path.clone(),
            target: to.clone(),
            hard: true,
        }),
        Kind::File => {
            let free = fsutil::available_space(out)?;
            if free < keep_free.saturating_add(item.size) {
                return Err(NoSpace(format!(
                    "{} has {} free, and writing '{}' ({}) would leave less than the {} to \
                         keep free",
                    out.display(),
                    human(free),
                    path.display(),
                    human(item.size),
                    human(keep_free)
                ))
                .into());
            }
            let (part, file, on_out) = write_file(e, &item, out, made)?;
            batch.add(part, out.join(path), item.size, file, on_out);
            if batch.full() {
                batch.commit(out, done)?;
            }
        }
    }
    Ok(())
}

/// Files written and handed to the drive under their part names, which get
/// their own names together once one flush has made all of them durable.
/// On macOS that flush is an `F_FULLFSYNC`, which empties the drive's cache
/// and costs the same for one file as for hundreds. A file under its own
/// name is still always whole: no name is given before the flush returns.
#[derive(Default)]
struct Batch {
    /// Part file, its name, its size.
    files: Vec<(PathBuf, PathBuf, u64)>,
    bytes: u64,
    started: Option<Instant>,
    /// The first file of the batch on the output's file system, kept open
    /// to flush the batch through. It was opened before any of the batch
    /// was written, so a write that failed since is reported by the flush
    /// (Linux reports to each descriptor the errors after it was opened),
    /// and the output folder itself is never opened, which a folder that
    /// can be written to but not listed would refuse.
    flush: Option<File>,
}

impl Batch {
    /// Bounds on what waits for a name, so files of a slow stream or large
    /// files get their names soon after they are written. The bounds are
    /// checked as each file is written: while the stream stalls, the files
    /// already written keep their part names, and a run killed then leaves
    /// them for the rerun to write again.
    const FILES: usize = 256;
    const BYTES: u64 = 64 << 20;
    const WAIT: Duration = Duration::from_secs(1);

    /// `on_out`: the file is on the output's file system, so the batch's
    /// flush is what makes it durable.
    fn add(&mut self, part: PathBuf, dest: PathBuf, size: u64, file: File, on_out: bool) {
        self.started.get_or_insert_with(Instant::now);
        if on_out && self.flush.is_none() {
            self.flush = Some(file);
        }
        self.files.push((part, dest, size));
        self.bytes = self.bytes.saturating_add(size);
    }

    fn full(&self) -> bool {
        self.files.len() >= Self::FILES
            || self.bytes >= Self::BYTES
            || self.started.is_some_and(|t| t.elapsed() >= Self::WAIT)
    }

    /// Flushes the batch and gives every file its name. Whatever fails
    /// leaves no part file of the batch behind.
    fn commit(&mut self, out: &Path, done: &mut Streamed) -> Result<()> {
        self.bytes = 0;
        self.started = None;
        let mut files = std::mem::take(&mut self.files).into_iter();
        if files.len() == 0 {
            return Ok(());
        }
        let remove_rest = |files: &mut dyn Iterator<Item = (PathBuf, PathBuf, u64)>| {
            for (part, _, _) in files {
                let _ = fs::remove_file(part);
            }
        };
        let flushed = self
            .flush
            .take()
            .map_or(Ok(()), |f| platform::sync_batch_file(&f));
        if let Err(e) = flushed {
            remove_rest(&mut files);
            return Err(e)
                .with_context(|| format!("flushing the files written to {}", out.display()));
        }
        while let Some((part, dest, size)) = files.next() {
            if let Err(e) = platform::rename_no_replace(&part, &dest) {
                let _ = fs::remove_file(&part);
                remove_rest(&mut files);
                return Err(e).with_context(|| {
                    format!(
                        "giving {} its name; something may have appeared there meanwhile",
                        dest.display()
                    )
                });
            }
            done.files += 1;
            done.bytes += size;
        }
        Ok(())
    }
}

/// Every path the stream has written or will make a link at, and every
/// folder on the way to one, with its case folded. In-place extraction
/// checks the whole layout before it starts ([`engine::check_layout`]); a
/// stream meets its entries one at a time, so each is checked against those
/// before it, before anything of it is written. A path the run made itself
/// is then never mistaken for one that was already in the folder.
#[derive(Default)]
struct Seen {
    /// Folded path: the path as the archive has it, and what it is when it
    /// is not a folder.
    paths: HashMap<String, (PathBuf, Option<&'static str>)>,
}

impl Seen {
    fn add(&mut self, path: &Path, kind: &Kind, out: &Path) -> Result<()> {
        let what = match kind {
            Kind::Dir => None,
            Kind::File => Some("a file"),
            Kind::Symlink => Some("a symbolic link"),
            Kind::HardLink(_) => Some("a hard link"),
        };
        let folders = path
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| (p, None));
        let mut chain: Vec<(&Path, Option<&'static str>)> = folders.collect();
        chain.reverse();
        chain.push((path, what));
        for (at, is) in chain {
            let key = fsutil::fold_name(&at.to_string_lossy());
            if let Some((before, was)) = self.paths.get(&key) {
                if before != at {
                    // Two folders alone just merge where case is ignored.
                    if was.is_some() || is.is_some() {
                        CaseClashes::check_pair(out, before, at)?;
                    }
                } else {
                    match (was, is) {
                        (None, None) => {}
                        (Some(_), Some(_)) => bail!(
                            "'{}' appears more than once in the archive; extraction refused",
                            at.display()
                        ),
                        (Some(was), None) if at != path => bail!(
                            "'{}' is {was}, but '{}' requires a folder at that location; \
                             extraction refused",
                            at.display(),
                            path.display()
                        ),
                        (Some(was), None) => bail!(
                            "'{}' is both {was} and a folder in the archive; extraction refused",
                            at.display()
                        ),
                        (None, Some(is)) => bail!(
                            "'{}' is {is}, but the archive has a folder at that location \
                             before it; extraction refused",
                            at.display()
                        ),
                    }
                    continue;
                }
            }
            self.paths.insert(key, (at.to_path_buf(), is));
        }
        Ok(())
    }
}

/// Refuses a name this system cannot create, one HatchZip writes files
/// under, and one that would be written through a link.
fn check_name(path: &Path, out: &Path) -> Result<()> {
    if let Some(why) = path
        .iter()
        .find_map(|c| platform::name_problem(&c.to_string_lossy()))
    {
        bail!(
            "'{}' cannot be created at this location: {why}; extraction stopped",
            path.display()
        );
    }
    if platform::path_len(&out.join(path)) > platform::MAX_PATH_LEN {
        bail!(
            "'{}' would have a full path longer than this system allows; extraction stopped",
            path.display()
        );
    }
    if let Some(suffix) = engine::writing_suffix(path) {
        bail!(
            "'{}' uses a name ending in {suffix}, which HatchZip gives a file while it writes \
             it; extraction stopped",
            path.display()
        );
    }
    if let Some(via) = link_on_the_way(out, path) {
        bail!(
            "'{}' is a link, and '{}' would be written through it; extraction stopped",
            via.display(),
            path.display()
        );
    }
    Ok(())
}

fn pipe_part(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_owned();
    part.push(PIPE_PART_SUFFIX);
    PathBuf::from(part)
}

/// Records each folder created here so a later header can supply its metadata.
fn create_folders(
    out: &Path,
    path: &Path,
    made: &mut HashMap<PathBuf, Option<folders::Folder>>,
) -> Result<()> {
    let mut missing = Vec::new();
    for rel in path.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
        let dest = out.join(rel);
        match fs::symlink_metadata(&dest) {
            Ok(m) if m.is_dir() => break,
            Ok(_) => bail!("{} is in the way and is not a folder", dest.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push(rel),
            Err(e) => return Err(e).with_context(|| format!("checking {}", dest.display())),
        }
    }
    for rel in missing.into_iter().rev() {
        let dest = out.join(rel);
        match fs::create_dir(&dest) {
            Ok(()) => {
                made.insert(rel.to_path_buf(), None);
            }
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", dest.display())),
        }
    }
    Ok(())
}

/// Writes one file under its part name and hands it to the drive, for a
/// [`Batch`] to flush and name. Whatever fails leaves no part file behind.
fn write_file(
    data: &mut impl Read,
    item: &Item,
    out: &Path,
    made: &mut HashMap<PathBuf, Option<folders::Folder>>,
) -> Result<(PathBuf, File, bool)> {
    if let Some(parent) = item.path.parent() {
        create_folders(out, parent, made)?;
    }
    let dest = out.join(&item.path);
    let part = pipe_part(&dest);
    // Only a stream run writes this name, and the stream gives its bytes
    // again. A link or folder there is someone else's.
    match fs::symlink_metadata(&part) {
        Ok(m) if m.is_file() => fs::remove_file(&part)
            .with_context(|| format!("removing the leftover {}", part.display()))?,
        Ok(_) => bail!(
            "{} is in the way and is not a file HatchZip left. Move it, then run again",
            part.display()
        ),
        Err(_) => {}
    }
    let mut file = platform::create_new_no_follow(&part)
        .with_context(|| format!("creating {}", part.display()))?;
    match fill(data, item, &mut file, &part, out) {
        Ok(on_out) => Ok((part, file, on_out)),
        Err(e) => {
            drop(file);
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

/// A failed read of the stream: the decoder found its data damaged, or the
/// pipe broke.
fn unreadable(e: io::Error, path: &Path) -> anyhow::Error {
    Damaged(anyhow!(
        "the stream does not decode inside '{}' ({e})",
        path.display()
    ))
    .into()
}

fn fill(
    data: &mut impl Read,
    item: &crate::archive::Item,
    file: &mut File,
    part: &Path,
    out: &Path,
) -> Result<bool> {
    let mut buf = vec![0; (item.size.min(1 << 20) as usize).max(8192)];
    let mut copied = 0u64;
    loop {
        let n = match data.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unreadable(e, &item.path)),
        };
        file.write_all(&buf[..n]).map_err(|e| {
            let full = matches!(
                e.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            );
            if full {
                anyhow::Error::new(NoSpace(format!(
                    "the disk filled while '{}' was written",
                    item.path.display()
                )))
            } else {
                anyhow::Error::new(e).context(format!("writing {}", part.display()))
            }
        })?;
        copied += n as u64;
    }
    if copied != item.size {
        return Err(Damaged(anyhow!(
            "the stream ended inside '{}', so it was cut off",
            item.path.display()
        ))
        .into());
    }
    if let Some(t) = item.mtime {
        file.set_modified(t)?;
    }
    platform::apply_mode(file, item.mode)?;
    // A file only gets its name once its bytes are on disk, so a crash or a
    // power cut never leaves a short file a rerun would take for whole. The
    // batch's flush ([`Batch::commit`]) finishes what this starts. That
    // flush covers the file system `out` is on, so a file below it on
    // another one, under a mount point, is flushed whole here.
    let on_out = platform::same_filesystem(part, out);
    let flushed = if platform::SYNC_EACH_FILE {
        platform::stage_file(file, out)
    } else if !on_out {
        file.sync_all()
    } else {
        Ok(())
    };
    flushed.with_context(|| format!("flushing {}", part.display()))?;
    Ok(on_out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_formats_and_refuses_the_ones_with_an_index_at_the_end() {
        assert_eq!(sniff(&[0x1F, 0x8B, 8, 0, 0, 0]).unwrap(), Packing::Gzip);
        assert_eq!(sniff(b"BZh91A").unwrap(), Packing::Bzip2);
        assert_eq!(
            sniff(&[0xFD, b'7', b'z', b'X', b'Z', 0]).unwrap(),
            Packing::Xz
        );
        assert_eq!(
            sniff(&[0x28, 0xB5, 0x2F, 0xFD, 0, 0]).unwrap(),
            Packing::Zstd
        );
        assert_eq!(sniff(b"hello.").unwrap(), Packing::Tar);
        for refused in [
            &b"PK\x03\x04\x14\x00"[..],
            b"PK\x05\x06\x00\x00",
            b"7z\xBC\xAF\x27\x1C",
            b"Rar!\x1A\x07",
            b"",
        ] {
            assert!(sniff(refused).is_err(), "{refused:?}");
        }
        let zip = sniff(b"PK\x03\x04\x14\x00").unwrap_err().to_string();
        assert!(zip.contains("Save it to a file first"), "{zip}");
    }
}
