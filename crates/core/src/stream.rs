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
//!
//! On Linux, where the file system allows it, a file instead has no name at
//! all until it is whole: it is created with `O_TMPFILE`, flushed, and linked
//! into a folder reached without following any link ([`platform::PipeTree`]).
//! The name never replaces anything, a killed run leaves nothing behind, and
//! no run removes anything, so two runs into one folder can't harm each
//! other. Whether a run does this is decided once, before anything is
//! written; `docs/design/stream-batch-flush.md` has the reasoning.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::archive::tar::{data_size, describe, settle_label};
use crate::archive::targz::{Group, HeaderTooLarge, MAX_HEADER, group};
use crate::archive::{Damaged, Item, Kind};
use crate::engine::{self, CaseClashes, PIPE_PART_SUFFIX, human, link_on_the_way};
use crate::journal::{Link, LinkKind};
use crate::one_line;
use crate::{folders, fsutil, platform, session};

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
    /// Entries under a name HatchZip keeps for its own working files
    /// (`.hatchzip-pipe-` and 16 hex digits), read past.
    pub skipped: Vec<PathBuf>,
    /// Hard links not made, because their target is not a file this run
    /// wrote, or it changed after it was written.
    pub not_linked: Vec<PathBuf>,
    /// Hard links made as a copy of their target, where the volume could not
    /// link them.
    pub copied: Vec<PathBuf>,
    /// Folders this run created whose mode and time were not set, because
    /// another folder could have been put in their place.
    pub folders_unset: Vec<PathBuf>,
}

/// What a run writing files with no name keeps about each file it wrote,
/// for the hard links that point to it.
struct Written {
    sha256: [u8; 32],
    mode: Option<u32>,
    mtime: Option<SystemTime>,
}

/// A run on [`platform::PipeTree`].
struct Unnamed {
    tree: platform::PipeTree,
    written: HashMap<PathBuf, Written>,
}

/// Each folder this run made and its last header, if one arrived.
type Made = HashMap<PathBuf, Option<folders::Folder>>;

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
    // Decided once, before the first entry, whatever the stream holds.
    let mut unnamed = platform::PipeTree::open(out)
        .with_context(|| format!("opening or creating {}", out.display()))?
        .map(|tree| Unnamed {
            tree,
            written: HashMap::new(),
        });
    if unnamed.is_none() {
        fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    }

    let joined = io::Cursor::new(head).chain(input);
    let decoded: Box<dyn Read> = match packing {
        Packing::Tar => Box::new(joined),
        Packing::Gzip => Box::new(Members::new(
            BufReader::new(joined),
            flate2::bufread::GzDecoder::new,
            flate2::bufread::GzDecoder::into_inner,
        )),
        Packing::Bzip2 => Box::new(Members::new(
            BufReader::new(joined),
            bzip2::bufread::BzDecoder::new,
            bzip2::bufread::BzDecoder::into_inner,
        )),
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
    let read = read_entries(&mut ended, out, keep_free, &mut done, &mut unnamed);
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
    let (links, made, written) = match read {
        Ok(v) => v,
        Err(e) => return Err(stopped(e, &done)),
    };
    let links = engine::as_made(&links);
    if let Some(unnamed) = &mut unnamed {
        finish_unnamed(unnamed, &links, made, out, &mut done).map_err(|e| stopped(e, &done))?;
        return Ok(done);
    }
    let mut allowed = Vec::with_capacity(links.len());
    for link in links {
        if link.kind != LinkKind::Symbolic && !written.contains(&link.target) {
            done.not_linked.push(link.path);
        } else {
            allowed.push(link);
        }
    }
    engine::make_links(&allowed, out).map_err(|e| stopped(e, &done))?;
    done.links = allowed.len() as u64;
    let archived: Vec<_> = made.into_values().flatten().collect();
    folders::apply(&archived, out).map_err(|e| stopped(e, &done))?;
    Ok(done)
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
        [0x28, 0xB5, 0x2F, 0xFD, ..] | [0x50..=0x5F, 0x2A, 0x4D, 0x18, ..] => Packing::Zstd,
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
    if let Some(large) = e.downcast_ref::<HeaderTooLarge>() {
        return HeaderTooLarge {
            after: format!("{}. {note}", large.after),
        }
        .into();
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

/// The members of a gzip or bzip2 stream, decoded one after another. Zero
/// bytes from the end of a member to the end of the input are padding, as
/// `gzip -d` and `bzip2 -d` take them: a tape, or a tool that writes whole
/// blocks, leaves them.
struct Members<D, R> {
    member: Option<D>,
    start: fn(R) -> D,
    finish: fn(D) -> R,
}

impl<D: Read, R: BufRead> Members<D, R> {
    fn new(input: R, start: fn(R) -> D, finish: fn(D) -> R) -> Self {
        Members {
            member: Some(start(input)),
            start,
            finish,
        }
    }
}

impl<D: Read, R: BufRead> Read for Members<D, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while let Some(member) = self.member.as_mut() {
            let n = member.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let mut input = (self.finish)(self.member.take().expect("just read"));
            let first = loop {
                match input.fill_buf() {
                    Ok(b) => break b.first().copied(),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            };
            match first {
                None => {}
                Some(0) => skip_padding(input)?,
                Some(_) => self.member = Some((self.start)(input)),
            }
        }
        Ok(0)
    }
}

/// Reads `input` to its end, which must hold nothing but zeros.
fn skip_padding(mut input: impl BufRead) -> io::Result<()> {
    loop {
        let n = match input.fill_buf() {
            Ok([]) => return Ok(()),
            Ok(b) if b.iter().all(|&c| c == 0) => b.len(),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "data after the zero padding",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => 0,
            Err(e) => return Err(e),
        };
        input.consume(n);
    }
}

/// Writes every entry, and returns the links to make and the folders to
/// set at the end, once nothing more is written inside them.
fn read_entries(
    input: &mut impl Read,
    out: &Path,
    keep_free: u64,
    done: &mut Streamed,
    unnamed: &mut Option<Unnamed>,
) -> Result<(Vec<Link>, Made, HashSet<PathBuf>)> {
    let mut links = Vec::new();
    let mut made = HashMap::new();
    let mut written = HashSet::new();
    let mut seen = Seen::default();
    visit_tar(input, |e| {
        let mut at = Run {
            out,
            keep_free,
            done: &mut *done,
            links: &mut links,
            made: &mut made,
            written: &mut written,
            seen: &mut seen,
            unnamed: unnamed.as_mut(),
        };
        entry(e, &mut at)
    })?;
    Ok((links, made, written))
}

// Share the bounded long-name and pax handling with read-only nested listing.
pub(crate) fn visit_tar(
    input: &mut impl Read,
    mut visit: impl FnMut(&mut ::tar::Entry<'_, &mut dyn Read>) -> Result<()>,
) -> Result<()> {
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
            let mut joined = io::Cursor::new(&headers).chain(&mut counted);
            let mut archive = ::tar::Archive::new(&mut joined as &mut dyn Read);
            let mut records = archive.entries().context("reading the tar")?;
            let mut e = records
                .next()
                .ok_or_else(|| Damaged(anyhow!("reading the tar headers: an entry is incomplete")))?
                .map_err(|err| {
                    if first && !valid_header(&headers) {
                        not_a_tar(err)
                    } else {
                        Damaged(anyhow!("reading the tar headers: {err}")).into()
                    }
                })?;
            // A pax record whose lengths don't add up is a broken tar; left to
            // `describe`, it would read as some other failure.
            if let Some(records) = e.pax_extensions().map_err(broken_header)? {
                for r in records {
                    r.map_err(broken_header)?;
                }
            }
            first = false;
            visit(&mut e)?;
            data_size(&mut e)?
        };
        let read = counted.read;
        skip_rest(input, size, read)?;
    }
    Ok(())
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
/// memory. A global pax record, whose data the tar crate reads from the
/// stream, counts toward the same limit. `false` at the tar's end marker,
/// or where the stream ends.
fn next_header(input: &mut impl Read, headers: &mut Vec<u8>, first: bool) -> Result<bool> {
    headers.clear();
    loop {
        match group(headers).map_err(|e| header_error(e, headers, first))? {
            Group::Complete => {
                let last = &headers[headers.len() - 512..];
                if last[156] == b'g' {
                    let size = ::tar::Header::from_byte_slice(last)
                        .entry_size()
                        .map_err(|e| header_error(e.into(), headers, first))?;
                    let end =
                        (headers.len() as u64).saturating_add(size.saturating_add(511) & !511);
                    if end > MAX_HEADER {
                        return Err(header_error(
                            HeaderTooLarge::default().into(),
                            headers,
                            first,
                        ));
                    }
                }
                settle_label(headers);
                return Ok(true);
            }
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

/// What a record group that can't be taken is. Input whose first block is
/// no tar header is not a tar at all. Past that, too many records is
/// refused as such, but only when the block claiming them is a header, since
/// a size read from a broken block means nothing; anything else that does
/// not add up is a stream that is damaged or cut off.
fn header_error(e: anyhow::Error, headers: &[u8], first: bool) -> anyhow::Error {
    if first && !valid_header(headers) {
        return not_a_tar(format!("{e:#}"));
    }
    if !e.is::<HeaderTooLarge>() {
        return Damaged(e).into();
    }
    if !valid_header(&headers[headers.len().saturating_sub(512)..]) {
        return broken_header("a header's checksum does not add up");
    }
    e
}

/// A header record that does not add up, with what to do about it.
fn broken_header(err: impl std::fmt::Display) -> anyhow::Error {
    Damaged(anyhow!(
        "reading the tar headers: {err}. The tar is damaged; download or create it again"
    ))
    .into()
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

/// One run's state while it reads entries.
struct Run<'a> {
    out: &'a Path,
    keep_free: u64,
    done: &'a mut Streamed,
    links: &'a mut Vec<Link>,
    made: &'a mut Made,
    written: &'a mut HashSet<PathBuf>,
    seen: &'a mut Seen,
    unnamed: Option<&'a mut Unnamed>,
}

/// Writes one entry, or notes what is to be made of it at the end. Data it
/// leaves unread is skipped by the caller, which knows how much there is.
fn entry<R: Read>(e: &mut ::tar::Entry<'_, R>, run: &mut Run<'_>) -> Result<()> {
    let Some((item, target)) = describe(e)? else {
        return Ok(());
    };
    let (out, keep_free) = (run.out, run.keep_free);
    let path = &item.path;
    check_name(path, out)?;
    // A folder of HatchZip's own working files that went into an archive:
    // nothing in it is the archive's content.
    if run.unnamed.is_some() {
        let link_into = match &item.kind {
            Kind::HardLink(to) | Kind::FileCopy(to) => Some(to.as_path()),
            _ => None,
        };
        if working_name(path) || link_into.is_some_and(working_name) {
            pass_over(e, &item)?;
            run.done.skipped.push(path.clone());
            return Ok(());
        }
    }
    run.seen.add(path, &item.kind, out)?;
    let dest = out.join(path);
    let taken = match run.unnamed.as_deref_mut() {
        Some(u) => u.tree.lookup(path).map_err(|e| tree_error(e, out, path))?,
        None => match fs::symlink_metadata(&dest) {
            Ok(m) if m.is_dir() => platform::Lookup::Folder,
            Ok(_) => platform::Lookup::Other,
            Err(_) => platform::Lookup::Missing,
        },
    };
    let (done, links, made) = (&mut *run.done, &mut *run.links, &mut *run.made);
    match &item.kind {
        Kind::Dir => {
            match taken {
                platform::Lookup::Folder => {}
                platform::Lookup::Other => bail!(
                    "{} is not a folder, where the archive has one; extraction stopped",
                    dest.display()
                ),
                platform::Lookup::Missing => {
                    match run.unnamed.as_deref_mut() {
                        Some(u) => make_folders(u, out, path, made)?,
                        None => create_folders(out, path, made)?,
                    }
                    if made.contains_key(path) {
                        done.folders += 1;
                    }
                }
            }
            if let Some(u) = run.unnamed.as_deref_mut() {
                u.tree.folder_header(path);
            }
            if let Some(pending) = made.get_mut(path)
                && let Some(folder) = folders::Folder::from_item(&item)
            {
                *pending = Some(folder);
            }
        }
        _ if taken != platform::Lookup::Missing => {
            pass_over(e, &item)?;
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
                kind: LinkKind::Symbolic,
                target_hash: None,
                copy_mode: None,
                copy_mtime: None,
            });
        }
        Kind::HardLink(to) | Kind::FileCopy(to) => links.push(Link::reference(&item, to)),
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
            match run.unnamed.as_deref_mut() {
                Some(u) => write_unnamed(e, &item, out, u, made, done)?,
                None => {
                    write_file(e, &item, out, made)?;
                    run.written.insert(path.clone());
                    done.files += 1;
                    done.bytes += item.size;
                }
            }
        }
    }
    Ok(())
}

/// Reads past a file's data. The size of any other entry may be of data
/// that is not there, so nothing is read for one.
fn pass_over<R: Read>(e: &mut ::tar::Entry<'_, R>, item: &Item) -> Result<()> {
    if item.kind == Kind::File {
        io::copy(e, &mut io::sink()).map_err(|err| unreadable(err, &item.path))?;
    }
    Ok(())
}

/// Every path the stream has written or will make a link at, and every
/// folder on the way to one, with its case folded. In-place extraction
/// checks the whole layout before it starts ([`engine::check_layout`]); a
/// stream meets its entries one at a time, so each is checked against those
/// before it, before anything of it is written. A path the run made itself
/// is then never mistaken for one that was already in the folder.
#[derive(Default)]
struct Seen {
    /// Folded path: each distinct path as the archive has it, and what it is
    /// when it is not a folder.
    paths: HashMap<String, Vec<(PathBuf, Option<&'static str>)>>,
}

impl Seen {
    fn add(&mut self, path: &Path, kind: &Kind, out: &Path) -> Result<()> {
        let what = match kind {
            Kind::Dir => None,
            Kind::File => Some("a file"),
            Kind::Symlink => Some("a symbolic link"),
            Kind::HardLink(_) | Kind::FileCopy(_) => Some("a hard link"),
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
            let entries = self.paths.entry(key).or_default();
            let mut exact = false;
            for (before, was) in entries.iter() {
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
                            one_line(at)
                        ),
                        (Some(was), None) if at != path => bail!(
                            "'{}' is {was}, but '{}' requires a folder at that location; \
                             extraction refused",
                            one_line(at),
                            one_line(path)
                        ),
                        (Some(was), None) => bail!(
                            "'{}' is both {was} and a folder in the archive; extraction refused",
                            one_line(at)
                        ),
                        (None, Some(is)) => bail!(
                            "'{}' is {is}, but the archive has a folder at that location \
                             before it; extraction refused",
                            one_line(at)
                        ),
                    }
                    exact = true;
                }
            }
            if !exact {
                entries.push((at.to_path_buf(), is));
            }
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
            one_line(path)
        );
    }
    if platform::path_len(&out.join(path)) > platform::MAX_PATH_LEN {
        bail!(
            "'{}' would have a full path longer than this system allows; extraction stopped",
            one_line(path)
        );
    }
    if let Some(suffix) = engine::writing_suffix(path) {
        bail!(
            "'{}' uses a name ending in {suffix}, which HatchZip gives a file while it writes \
             it; extraction stopped",
            one_line(path)
        );
    }
    if let Some(via) = link_on_the_way(out, path) {
        bail!(
            "'{}' is a link, and '{}' would be written through it; extraction stopped",
            one_line(&via),
            one_line(path)
        );
    }
    Ok(())
}

fn pipe_part(dest: &Path) -> PathBuf {
    engine::working_path(dest, PIPE_PART_SUFFIX)
}

/// Records each folder created here so a later header can supply its metadata.
fn create_folders(out: &Path, path: &Path, made: &mut Made) -> Result<()> {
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

/// Writes one file under its part name, flushes it, and gives it its name
/// without replacing anything. Whatever fails leaves no part file behind.
fn write_file(data: &mut impl Read, item: &Item, out: &Path, made: &mut Made) -> Result<()> {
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
    let file = platform::create_new_no_follow(&part)
        .with_context(|| format!("creating {}", part.display()))?;
    // Closed before the rename, as it always was.
    if let Err(e) = fill(data, item, file, &part, None) {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    match platform::rename_no_replace(&part, &dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e).with_context(|| {
                format!(
                    "giving {} its name; something may have appeared there meanwhile",
                    dest.display()
                )
            })
        }
    }
}

/// Writes one file with no name, flushes it, and links it into place,
/// counting it only once it has its name. A name that appeared meanwhile is
/// kept and the file is let go, which removes it.
fn write_unnamed(
    data: &mut impl Read,
    item: &Item,
    out: &Path,
    unnamed: &mut Unnamed,
    made: &mut Made,
    done: &mut Streamed,
) -> Result<()> {
    let parent = item.path.parent().unwrap_or(Path::new(""));
    make_folders(unnamed, out, parent, made)?;
    let dest = out.join(&item.path);
    let file = unnamed
        .tree
        .new_file(parent)
        .map_err(|e| tree_error(e, out, parent))
        .with_context(|| format!("creating a file for {}", dest.display()))?;
    let mut sha256 = Sha256::new();
    let flushed = fill(data, item, file, &dest, Some(&mut sha256))?;
    match publish(unnamed, &flushed, &item.path) {
        Ok(()) => {
            unnamed.written.insert(
                item.path.clone(),
                Written {
                    sha256: sha256.finalize().into(),
                    mode: item.mode,
                    mtime: item.mtime,
                },
            );
            done.files += 1;
            done.bytes += item.size;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            done.kept.push(item.path.clone());
            Ok(())
        }
        Err(e) => Err(no_space(e, &item.path))
            .with_context(|| format!("giving {} its name", dest.display())),
    }
}

/// Makes the folders of `rel` that are missing through the tree, noting
/// each one made, as [`create_folders`] does.
fn make_folders(unnamed: &mut Unnamed, out: &Path, rel: &Path, made: &mut Made) -> Result<()> {
    if rel.as_os_str().is_empty() {
        return Ok(());
    }
    let new = unnamed
        .tree
        .make_folders(rel)
        .map_err(|e| tree_error(e, out, rel))?;
    for folder in new {
        made.entry(folder).or_insert(None);
    }
    Ok(())
}

/// Words what [`platform::PipeTree`] reports about the folders on the way to
/// `rel`. Its messages for a separate volume and a replaced folder are the
/// folder's path inside the output.
fn tree_error(e: io::Error, out: &Path, rel: &Path) -> anyhow::Error {
    if let Some(no) = e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<platform::NoUnnamedFiles>())
    {
        return anyhow!(
            "{} is on a file system that cannot create a file without a name, which is how \
             `extract -` writes files on Linux once it has started that way; extraction \
             stopped. Extract into a folder on another file system",
            out.join(&no.0).display()
        );
    }
    let named = || out.join(e.to_string());
    match e.kind() {
        io::ErrorKind::Unsupported => anyhow!(
            "{} is a separate volume that HatchZip cannot extract a stream into safely together \
             with {}. Extract into it separately",
            named().display(),
            out.display()
        ),
        io::ErrorKind::InvalidData => anyhow!(
            "another folder took the place of {} while the stream was extracted; extraction \
             stopped",
            named().display()
        ),
        io::ErrorKind::NotADirectory => anyhow!(
            "something on the way to {} is in the way and is not a folder; extraction stopped",
            out.join(rel).display()
        ),
        _ => no_space(e, rel).context(format!("creating {}", out.join(rel).display())),
    }
}

/// A full disk or quota while writing is [`NoSpace`], so front ends see it.
fn no_space(e: io::Error, path: &Path) -> anyhow::Error {
    if matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) {
        return NoSpace(format!(
            "the disk filled while '{}' was written",
            path.display()
        ))
        .into();
    }
    e.into()
}

/// Whether a component of `path` is one HatchZip names its own working
/// folders with in an output: `.hatchzip-pipe-` and 16 hex digits, in any
/// case.
fn working_name(path: &Path) -> bool {
    path.components().any(|c| {
        let Component::Normal(name) = c else {
            return false;
        };
        let name = name.to_string_lossy().to_ascii_lowercase();
        name.strip_prefix(".hatchzip-pipe-")
            .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

/// Makes the links and sets the folders of a run on [`platform::PipeTree`].
/// A hard link is made only to a file this run wrote and that is unchanged:
/// directly where it can be, else as a copy checked against the bytes that
/// were written. All links to one file are made from one check of it, since
/// each link changes the file's change time.
fn finish_unnamed(
    unnamed: &mut Unnamed,
    links: &[Link],
    mut made: Made,
    out: &Path,
    done: &mut Streamed,
) -> Result<()> {
    let mut by_source: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
    for link in links {
        if link.kind != LinkKind::Symbolic {
            by_source.entry(&link.target).or_default().push(&link.path);
            continue;
        }
        let parent = link.path.parent().unwrap_or(Path::new(""));
        make_folders(unnamed, out, parent, &mut made)?;
        match unnamed.tree.symlink(&link.target, &link.path) {
            Ok(()) => done.links += 1,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                done.kept.push(link.path.clone());
            }
            Err(e) => {
                return Err(tree_error(e, out, &link.path)).with_context(|| {
                    format!("making the link {}", out.join(&link.path).display())
                });
            }
        }
    }
    for (source, aliases) in by_source {
        let checked = match unnamed.written.contains_key(source) {
            true => unnamed
                .tree
                .source(source)
                .map_err(|e| tree_error(e, out, source))?,
            false => None,
        };
        let Some(checked) = checked else {
            done.not_linked
                .extend(aliases.iter().map(|a| a.to_path_buf()));
            continue;
        };
        for alias in aliases {
            let parent = alias.parent().unwrap_or(Path::new(""));
            make_folders(unnamed, out, parent, &mut made)?;
            match unnamed.tree.hard_link(&checked, alias) {
                Ok(true) => done.links += 1,
                Ok(false) => copy_source(unnamed, &checked, source, alias, out, done)?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    done.kept.push(alias.to_path_buf());
                }
                Err(e) => {
                    return Err(tree_error(e, out, alias))
                        .with_context(|| format!("making the link {}", out.join(alias).display()));
                }
            }
        }
    }
    // Set archived folders first, then implicit ones, deepest first in
    // each pass. A mode that takes away search permission must wait too:
    // an evicted child may still need to be opened through that parent.
    let default = unnamed.tree.default_mode();
    let mut order: Vec<_> = made
        .into_iter()
        .filter(|(_, header)| header.is_some() || default.is_some())
        .collect();
    order.sort_by_key(|(path, header)| {
        let mode = header.as_ref().and_then(|f| f.mode);
        let late = default.is_some() && mode.is_none_or(|m| m & 0o100 == 0);
        (late, std::cmp::Reverse(path.components().count()))
    });
    for (path, header) in order {
        let mode = header.as_ref().and_then(|f| f.mode);
        let mtime = header.as_ref().and_then(|f| f.mtime);
        let result = unnamed
            .tree
            .set_folder(&path, mode, mtime)
            .with_context(|| {
                format!("setting the mode and time of {}", out.join(&path).display())
            })?;
        if header.is_some() && result != platform::FolderMeta::Set {
            done.folders_unset.push(path);
        }
    }
    unnamed
        .tree
        .restore_root()
        .with_context(|| format!("restoring the permissions of {}", out.display()))
}

/// Copies the checked file `source` to `alias`, where the volume could not
/// link it. The copy is published only if its bytes hash to what was
/// written to `source`, and with the mode and time the archive gave it.
fn copy_source(
    unnamed: &mut Unnamed,
    checked: &platform::PipeSource,
    source: &Path,
    alias: &Path,
    out: &Path,
    done: &mut Streamed,
) -> Result<()> {
    let Some(want) = unnamed.written.get(source) else {
        done.not_linked.push(alias.to_path_buf());
        return Ok(());
    };
    let (want_sha, mode, mtime) = (want.sha256, want.mode, want.mtime);
    // A file whose mode keeps even its owner from reading it can't be
    // copied; the link is reported instead.
    let Ok(mut reader) = unnamed.tree.read(checked) else {
        done.not_linked.push(alias.to_path_buf());
        return Ok(());
    };
    let parent = alias.parent().unwrap_or(Path::new(""));
    let dest = out.join(alias);
    let file = unnamed
        .tree
        .new_file(parent)
        .map_err(|e| tree_error(e, out, parent))?;
    let mut sha256 = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    let mut writer = &file;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", out.join(source).display()));
            }
        };
        sha256.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|e| no_space(e, alias))?;
    }
    if <[u8; 32]>::from(sha256.finalize()) != want_sha {
        // It changed after it was written; the copy is let go unnamed.
        done.not_linked.push(alias.to_path_buf());
        return Ok(());
    }
    if let Some(t) = mtime {
        file.set_modified(t)?;
    }
    platform::apply_mode(&file, mode)?;
    let flushed = Flushed::new(file, &dest)?;
    match publish(unnamed, &flushed, alias) {
        Ok(()) => {
            done.links += 1;
            done.copied.push(alias.to_path_buf());
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            done.kept.push(alias.to_path_buf());
            Ok(())
        }
        Err(e) => {
            Err(no_space(e, alias)).with_context(|| format!("giving {} its name", dest.display()))
        }
    }
}

use flushed::Flushed;

/// Kept apart so that nothing else in this file can make a [`Flushed`] or
/// reach the file inside one.
mod flushed {
    use std::fs::File;
    use std::io;
    use std::path::Path;

    use anyhow::{Context, Result};

    use crate::platform;

    /// A file flushed after its last change, to its bytes or its mode and
    /// time. It is made only by [`Flushed::new`], once the flush returned,
    /// and gives the file out to nothing but the link that names it, so
    /// only a durable file can be named.
    pub(super) struct Flushed(File);

    impl Flushed {
        pub(super) fn new(file: File, shown: &Path) -> Result<Self> {
            let flushed = if test_knob("HATCHZIP_PIPE_FAIL_FSYNC") {
                Err(io::Error::other("simulated flush failure"))
            } else {
                file.sync_all()
            };
            flushed.with_context(|| format!("flushing {}", shown.display()))?;
            Ok(Self(file))
        }

        /// Gives the file the name `rel` in the tree.
        pub(super) fn publish(&self, tree: &mut platform::PipeTree, rel: &Path) -> io::Result<()> {
            tree.publish(&self.0, rel)
        }
    }

    /// A test knob, read only by debug builds.
    fn test_knob(name: &str) -> bool {
        cfg!(debug_assertions) && std::env::var_os(name).is_some()
    }
}

/// Gives a flushed file its name in the tree.
fn publish(unnamed: &mut Unnamed, flushed: &Flushed, rel: &Path) -> io::Result<()> {
    flushed.publish(&mut unnamed.tree, rel)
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

/// Writes the entry's bytes, mode and time to `file` and flushes it.
fn fill(
    data: &mut impl Read,
    item: &crate::archive::Item,
    file: File,
    part: &Path,
    mut sha256: Option<&mut Sha256>,
) -> Result<Flushed> {
    let mut writer = &file;
    let mut buf = vec![0; (item.size.min(1 << 20) as usize).max(8192)];
    let mut copied = 0u64;
    loop {
        let n = match data.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(unreadable(e, &item.path)),
        };
        writer.write_all(&buf[..n]).map_err(|e| {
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
        if let Some(h) = sha256.as_deref_mut() {
            h.update(&buf[..n]);
        }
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
    platform::apply_mode(&file, item.mode)?;
    // A file only gets its name once its bytes are on disk, so a crash or a
    // power cut never leaves a short file a rerun would take for whole.
    Flushed::new(file, part)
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
        assert_eq!(
            sniff(&[0x50, 0x2A, 0x4D, 0x18, 4, 0]).unwrap(),
            Packing::Zstd
        );
        assert_eq!(
            sniff(&[0x5F, 0x2A, 0x4D, 0x18, 0, 0]).unwrap(),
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

    /// One header block of type `kind` claiming `size` bytes of data.
    fn block(kind: u8, name: &str, size: u64) -> Vec<u8> {
        let mut h = ::tar::Header::new_gnu();
        h.set_entry_type(::tar::EntryType::new(kind));
        h.set_path(name).unwrap();
        h.set_mode(0o644);
        h.set_size(size);
        h.set_cksum();
        h.as_bytes().to_vec()
    }

    /// The same block with a checksum that no longer adds up.
    fn broken(mut b: Vec<u8>) -> Vec<u8> {
        b[0] ^= 1;
        b
    }

    fn padded(data: &[u8]) -> Vec<u8> {
        let mut v = data.to_vec();
        v.resize(data.len().next_multiple_of(512), 0);
        v
    }

    fn file(name: &str) -> Vec<u8> {
        [block(b'0', name, 5), padded(b"hello")].concat()
    }

    fn run(stream: Vec<u8>) -> (tempfile::TempDir, anyhow::Error) {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let e = extract(io::Cursor::new(stream), &out, 0).expect_err("the stream is refused");
        (dir, e)
    }

    fn is_not_a_tar(e: &anyhow::Error) -> bool {
        !e.is::<Damaged>() && !e.is::<HeaderTooLarge>() && format!("{e:#}").contains("not a tar")
    }

    #[test]
    fn a_broken_header_after_a_valid_first_record_is_damage() {
        let name = "a".repeat(200);
        let stream = [
            block(b'L', "././@LongLink", name.len() as u64 + 1),
            padded(format!("{name}\0").as_bytes()),
            broken(block(b'0', "f.txt", 5)),
            padded(b"hello"),
            vec![0; 1024],
        ]
        .concat();
        let (_dir, e) = run(stream);
        assert!(e.is::<Damaged>(), "{e:#}");
    }

    #[test]
    fn a_broken_first_record_is_not_a_tar_whatever_size_it_claims() {
        let (_dir, e) = run(broken(block(b'L', "././@LongLink", 1 << 30)));
        assert!(is_not_a_tar(&e), "{e:#}");
        // Later in the stream the same record is damage, not a size refusal.
        let stream = [file("f.txt"), broken(block(b'L', "././@LongLink", 1 << 30))].concat();
        let (_dir, e) = run(stream);
        assert!(e.is::<Damaged>(), "{e:#}");
    }

    #[test]
    fn a_pax_record_whose_length_does_not_add_up_is_damage() {
        for kind in [b'x', b'g'] {
            let record = b"99 comment=ok\n";
            let stream = [
                block(kind, "pax", record.len() as u64),
                padded(record),
                file("f.txt"),
                vec![0; 1024],
            ]
            .concat();
            let (_dir, e) = run(stream);
            assert!(e.is::<Damaged>(), "{}: {e:#}", kind as char);
        }
    }

    #[test]
    fn a_global_pax_record_counts_toward_the_one_cap() {
        // Each record alone is under the cap, together they are over it. The
        // stream ends after the global header, so reading its data would
        // be a cut-off stream instead of the refusal.
        let near = MAX_HEADER - 1024;
        let stream = [
            block(b'L', "././@LongLink", near),
            vec![b'a'; near as usize],
            block(b'g', "pax_global_header", near),
        ]
        .concat();
        let (_dir, e) = run(stream);
        assert!(e.is::<HeaderTooLarge>(), "{e:#}");

        let (_dir, e) = run(block(b'g', "pax_global_header", MAX_HEADER));
        assert!(e.is::<HeaderTooLarge>(), "{e:#}");
    }

    #[test]
    fn an_oversized_record_stays_a_refusal_after_a_written_file() {
        let stream = [file("f.txt"), block(b'L', "././@LongLink", 1 << 30)].concat();
        let (dir, e) = run(stream);
        assert!(e.is::<HeaderTooLarge>(), "{e:#}");
        let shown = format!("{e:#}");
        assert!(
            shown.contains("exceed 1 MiB") && shown.contains("1 file"),
            "{shown}"
        );
        assert_eq!(fs::read(dir.path().join("out/f.txt")).unwrap(), b"hello");
    }

    /// A file header with `name` as raw bytes, which `set_path` would refuse
    /// for `..` and absolute names.
    fn named(name: &[u8], size: u64) -> Vec<u8> {
        let mut h = ::tar::Header::new_gnu();
        h.set_entry_type(::tar::EntryType::Regular);
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_mode(0o644);
        h.set_size(size);
        h.set_cksum();
        h.as_bytes().to_vec()
    }

    #[test]
    fn names_that_leave_the_output_folder_are_refused_before_anything_is_written() {
        for name in [
            &b"../evil.txt"[..],
            b"a/../../evil.txt",
            b"a/b/../../../evil.txt",
            b"..",
            b"..\\evil.txt",
            b"C:/evil.txt",
            b"C:\\evil.txt",
        ] {
            let shown = String::from_utf8_lossy(name);
            let stream = [named(name, 5), padded(b"hello"), vec![0; 1024]].concat();
            let (dir, e) = run(stream);
            let msg = format!("{e:#}");
            assert!(
                msg.contains("outside the destination folder"),
                "{shown}: {msg}"
            );
            assert!(!dir.path().join("evil.txt").exists(), "{shown}");
            assert!(!dir.path().join("out/evil.txt").exists(), "{shown}");
        }
    }

    #[test]
    fn an_absolute_name_lands_inside_the_output_folder() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let stream = [
            named(b"/hatchzip-abs/f.txt", 5),
            padded(b"hello"),
            named(b"//./x/./y.txt", 2),
            padded(b"hi"),
            vec![0; 1024],
        ]
        .concat();
        extract(io::Cursor::new(stream), &out, 0).unwrap();
        assert_eq!(fs::read(out.join("hatchzip-abs/f.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("x/y.txt")).unwrap(), b"hi");
        assert!(!Path::new("/hatchzip-abs").exists());
    }

    #[test]
    fn check_name_takes_nested_and_dotted_names() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "f.txt",
            "a/b/c/d.txt",
            ".hidden",
            "a/.config/x",
            "a..b/c...d",
            "v1.2.3.tar.gz",
            "report.hatchzip-part.txt",
        ] {
            check_name(Path::new(name), dir.path()).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        }
    }

    #[test]
    fn check_name_refuses_working_names_and_overlong_names() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "f.txt.hatchzip-part",
            "a/F.HATCHZIP-PART/b.txt",
            "a/f.hatchzip-pipe",
        ] {
            let e = check_name(Path::new(name), dir.path()).expect_err(name);
            assert!(
                format!("{e:#}").contains("HatchZip gives a file"),
                "{name}: {e:#}"
            );
        }
        let long = "a".repeat(300);
        let e = check_name(Path::new(&long), dir.path()).expect_err("an overlong name");
        assert!(format!("{e:#}").contains("cannot be created"), "{e:#}");
    }

    #[test]
    fn check_name_refuses_a_path_that_resolves_outside_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        // Not `create_symlink`: on Windows that writes a text file in place
        // of the link.
        if platform::link_folder(&out.join("a"), &elsewhere).is_err() {
            eprintln!("skipped: this system won't make a folder link here");
            return;
        }
        for name in ["a/f.txt", "a/b/f.txt"] {
            let e = check_name(Path::new(name), &out).expect_err(name);
            assert!(format!("{e:#}").contains("is a link"), "{name}: {e:#}");
        }
        // The link itself is a name like any other; replacing it is not a
        // write through it.
        check_name(Path::new("a"), &out).unwrap();
        check_name(Path::new("b/f.txt"), &out).unwrap();
    }

    /// A 512-byte header with `stored` written as its checksum field.
    fn with_cksum(mut b: Vec<u8>, stored: u32) -> Vec<u8> {
        b[148..156].copy_from_slice(format!("{stored:06o}\0 ").as_bytes());
        b
    }

    fn unsigned_sum(b: &[u8]) -> u32 {
        b.iter()
            .enumerate()
            .map(|(i, x)| u32::from(if (148..156).contains(&i) { b' ' } else { *x }))
            .sum()
    }

    #[test]
    fn valid_header_needs_the_exact_unsigned_checksum() {
        let good = block(b'0', "f.txt", 5);
        assert!(valid_header(&good));
        // More bytes after the header don't matter, fewer than a block do.
        assert!(valid_header(&[good.clone(), vec![0xFF; 100]].concat()));
        assert!(!valid_header(&good[..511]));
        assert!(!valid_header(&[]));

        let sum = unsigned_sum(&good);
        assert!(valid_header(&with_cksum(good.clone(), sum)));
        assert!(!valid_header(&with_cksum(good.clone(), sum + 1)));
        assert!(!valid_header(&with_cksum(good.clone(), sum - 1)));
        // One flipped bit in the name.
        assert!(!valid_header(&broken(good)));
    }

    #[test]
    fn valid_header_takes_the_unsigned_sum_only() {
        // Bytes over 0x7F make the signed sum that some old tars wrote
        // differ from the unsigned one POSIX asks for.
        let mut b = block(b'0', "f.txt", 5);
        b[..5].copy_from_slice("\u{e9}t\u{e9}".as_bytes());
        let unsigned = unsigned_sum(&b);
        let signed: i64 = b
            .iter()
            .enumerate()
            .map(|(i, x)| {
                if (148..156).contains(&i) {
                    i64::from(b' ')
                } else {
                    i64::from(*x as i8)
                }
            })
            .sum();
        let signed = u32::try_from(signed).unwrap();
        assert_ne!(signed, unsigned);
        assert!(valid_header(&with_cksum(b.clone(), unsigned)));
        // The tar crate's reader refuses a signed sum as well, so taking it
        // here would only turn "not a tar" into "damaged".
        assert!(!valid_header(&with_cksum(b, signed)));
    }

    #[test]
    fn valid_header_refuses_all_zeros() {
        assert!(!valid_header(&[0; 512]));
        assert!(!valid_header(&[0; 1024]));
        // Zeros with a checksum field that sums the eight spaces alone.
        assert!(!valid_header(&with_cksum(vec![0; 512], 0)));
    }

    #[test]
    fn skip_rest_reads_to_the_next_block() {
        let mut input = io::Cursor::new(vec![7u8; 2048]);
        skip_rest(&mut input, 5, 5).unwrap();
        assert_eq!(input.position(), 507);
        let mut input = io::Cursor::new(vec![7u8; 2048]);
        skip_rest(&mut input, 1024, 0).unwrap();
        assert_eq!(input.position(), 1024);
        let mut input = io::Cursor::new(Vec::new());
        skip_rest(&mut input, 0, 0).unwrap();
    }

    #[test]
    fn skip_rest_on_a_short_stream_is_a_clear_error() {
        // A reader that hands out one byte at a time and then ends, as a
        // pipe that was cut off would.
        struct Trickle(usize);
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 || buf.is_empty() {
                    return Ok(0);
                }
                self.0 -= 1;
                buf[0] = 0;
                Ok(1)
            }
        }
        for available in [0, 1, 300, 511] {
            let e = skip_rest(&mut Trickle(available), 512, 0).expect_err("cut off");
            assert!(e.is::<Damaged>(), "{e:#}");
            assert!(format!("{e:#}").contains("cut off"), "{e:#}");
        }
        let e = skip_rest(&mut io::Cursor::new(vec![0; 100]), 5000, 10).expect_err("cut off");
        assert!(format!("{e:#}").contains("cut off"), "{e:#}");

        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("the pipe broke"))
            }
        }
        let e = skip_rest(&mut Failing, 512, 0).expect_err("a failed read");
        assert!(e.is::<Damaged>(), "{e:#}");
        assert!(format!("{e:#}").contains("the pipe broke"), "{e:#}");
    }

    #[test]
    fn skip_rest_refuses_sizes_that_do_not_add_up() {
        let mut input = io::Cursor::new(vec![0; 1024]);
        for (size, read) in [(u64::MAX, 0), (u64::MAX - 10, 0), (5, 513)] {
            let e = skip_rest(&mut input, size, read).expect_err("an invalid size");
            assert!(e.is::<Damaged>(), "{size} {read}: {e:#}");
            assert!(format!("{e:#}").contains("size is invalid"), "{e:#}");
        }
        assert_eq!(input.position(), 0);
    }

    #[test]
    fn only_hatchzips_exact_working_folder_names_are_skipped() {
        for skipped in [
            ".hatchzip-pipe-0123456789abcdef",
            "a/.HATCHZIP-PIPE-0123456789ABCDEF/b",
            ".hatchzip-pipe-ffffffffffffffff/x",
        ] {
            assert!(working_name(Path::new(skipped)), "{skipped}");
        }
        for kept in [
            "report.hatchzip-pipe-backup",
            ".hatchzip-pipe-0123456789abcde",
            ".hatchzip-pipe-0123456789abcdefa",
            ".hatchzip-pipe-0123456789abcdeg",
            "x.hatchzip-pipe",
            "a/.hatchzip-pipe-0123456789abcdef.txt",
        ] {
            assert!(!working_name(Path::new(kept)), "{kept}");
        }
    }

    #[test]
    fn seen_keeps_all_case_variants_of_a_folded_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();

        let mut seen = Seen::default();
        seen.add(Path::new("dir"), &Kind::Dir, out).unwrap();
        seen.add(Path::new("DIR"), &Kind::Dir, out).unwrap();
        let err = seen
            .add(Path::new("dir"), &Kind::File, out)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the archive has a folder at that location before it"),
            "{err}"
        );

        if CaseClashes::check_pair(out, Path::new("foo"), Path::new("FOO")).is_ok() {
            let mut seen = Seen::default();
            seen.add(Path::new("foo"), &Kind::Symlink, out).unwrap();
            seen.add(Path::new("FOO/bar"), &Kind::File, out).unwrap();
            let err = seen
                .add(Path::new("foo/evil.txt"), &Kind::File, out)
                .unwrap_err()
                .to_string();
            assert!(err.contains("requires a folder at that location"), "{err}");

            let mut seen = Seen::default();
            seen.add(Path::new("foo"), &Kind::File, out).unwrap();
            seen.add(Path::new("FOO"), &Kind::File, out).unwrap();
            let err = seen
                .add(Path::new("foo"), &Kind::File, out)
                .unwrap_err()
                .to_string();
            assert!(err.contains("appears more than once"), "{err}");
        }
    }

    #[test]
    fn extracts_a_zstd_stream_starting_with_a_skippable_frame() {
        let tar = [file("hello.txt"), vec![0; 1024]].concat();
        let mut framed = vec![0x50, 0x2A, 0x4D, 0x18, 4, 0, 0, 0, b'p', b'z', b's', b't'];
        framed.extend_from_slice(&zstd::stream::encode_all(io::Cursor::new(&tar), 0).unwrap());

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let done = extract(io::Cursor::new(framed), &out, 0).unwrap();
        assert_eq!(done.files, 1);
        assert_eq!(fs::read(out.join("hello.txt")).unwrap(), b"hello");
    }
}
