//! Finding archives whose contents are already on disk, extracted by any
//! tool, and proving it: every entry is decoded and compared byte for byte
//! with the file at its path. Nothing here changes anything on disk.
//!
//! A front end lists the archives with [`find`], takes each through [`look`],
//! which reads only the index and what the file system says about the files,
//! and [`Comparison::run`], which reads everything, and then calls
//! [`settle`] once over all of them.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use unicode_normalization::UnicodeNormalization;

use crate::archive::names::NameEncoding;
use crate::archive::storage::{self, Reads, Storage};
use crate::archive::{self, Item, Kind};
use crate::engine::{self, Job};
use crate::journal::Paths;
use crate::platform::{self, Identity};
use crate::{one_line, session};

/// An archive written to this recently may still be arriving.
const STILL_ARRIVING: Duration = Duration::from_secs(60);

/// What browsers and download managers add to a file's name for the part
/// not yet downloaded, or for their own record of it, while the file itself
/// may already have its final name and even its full length.
pub const DOWNLOAD_SUFFIXES: [&str; 6] = [
    ".part",
    ".crdownload",
    ".download",
    ".partial",
    ".aria2",
    ".st",
];

/// How an AppleDouble file starts.
const APPLE_DOUBLE: [u8; 4] = [0, 5, 0x16, 7];

/// The archives among `paths`: every one named, and in a folder named, the
/// archives directly inside it, told by name. Each split set counts once, by
/// its first volume. A path that can't be read is a [`Report`] saying so.
pub fn find(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<Report>) {
    let _quiet = platform::NoDownloads::begin();
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut failed = Vec::new();
    for path in paths {
        let listed = archives_at(path).and_then(|all| {
            // An unfinished pack is refused by name, which says enough.
            all.iter().map(|p| Ok(session::locate(p)?.0)).collect()
        });
        let listed: Vec<PathBuf> = match listed {
            Ok(listed) => listed,
            Err(e) => {
                let why = one_line(format!("{e:#}"));
                failed.push(Report::new(path).skipped(Why::Unreadable, why));
                continue;
            }
        };
        for primary in listed {
            // One file can have two paths no link leads between, as every
            // file of a Mac's data volume does.
            let file = platform::path_identity(&primary).map(|id| file_key(&id));
            let known = file.is_ok_and(|f| f.1 != 0 && !seen.insert(Err(f)));
            if seen.insert(Ok(platform::path_key(&primary))) && !known {
                found.push(primary);
            }
        }
    }
    (found, failed)
}

/// `path` itself, or the archives in the folder it is.
fn archives_at(path: &Path) -> Result<Vec<PathBuf>> {
    let shown = platform::shown_path(path);
    let meta = fs::metadata(path).with_context(|| format!("looking at {shown}"))?;
    if !meta.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut inside = Vec::new();
    for entry in fs::read_dir(path).with_context(|| format!("listing {shown}"))? {
        let entry = entry.with_context(|| format!("listing {shown}"))?;
        if entry.file_type().is_ok_and(|t| t.is_file()) && names_an_archive(&entry.path()) {
            inside.push(entry.path());
        }
    }
    inside.sort();
    Ok(inside)
}

/// Refuses a folder to look in ([`look`]'s `into`) that is not one: what is
/// in it would be reported as not extracted.
pub fn check_into(into: &[PathBuf]) -> Result<()> {
    for path in into {
        let shown = platform::shown_path(path);
        let meta = fs::metadata(path).with_context(|| format!("looking at {shown}"))?;
        if !meta.is_dir() {
            bail!("{shown} is a file, not a folder to look for the contents in");
        }
    }
    Ok(())
}

/// Whether a scan takes the file for an archive, by its name alone: opening
/// it could download it. `.jar`, `.docx` and a bare `.gz` are not offered;
/// see [`archive::nested_kind`]. Nor is `._game.zip`, where macOS keeps the
/// attributes of `game.zip` on a disk that has none.
fn names_an_archive(path: &Path) -> bool {
    let hidden = path
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("._"));
    !hidden && (archive::named_format(path).is_some() || storage::is_split_zip(path))
}

/// One volume of an archive as it was before anything was read.
#[derive(Clone, Debug)]
pub struct Volume {
    pub path: PathBuf,
    id: Identity,
}

/// What came of one archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every entry is on disk, compared byte for byte.
    Identical,
    /// Every entry is, except for the `._` files a Mac adds to an archive to
    /// carry extended attributes and resource forks. Apple's extractors turn
    /// them back into attributes, so they are never files on disk, and what
    /// they hold was not compared with anything.
    MacMetadata,
    /// Some entries are missing or differ.
    Different,
    /// Nothing the archive holds was found.
    NotExtracted,
    Skipped(Why),
}

/// Why an archive was not compared, or its comparison proves nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Its data, or the data of a file it would be compared with, is in the
    /// cloud and not on this disk.
    Placeholder,
    /// HatchZip is extracting or packing it.
    InProgress,
    /// It was modified within the last minute, or a download of it is
    /// unfinished.
    Recent,
    /// It is a link to a file.
    Link,
    /// It has another hard link.
    HardLinked,
    Encrypted,
    WrongPassword,
    Damaged,
    /// It holds bytes that are none of its files, or its format can't say.
    Unlisted,
    /// Its headers hold extended attributes or other records, which were not
    /// compared.
    Attributes,
    /// Two of its entries are one file on the disk they were extracted to,
    /// or have the same name.
    SameName,
    /// It holds no entries.
    Empty,
    /// The archive or a file changed while it was compared.
    Changed,
    /// This build can't open or extract it.
    Unreadable,
}

/// How the entries of an archive compare with one folder.
#[derive(Clone, Debug, Default)]
pub struct Tally {
    pub root: PathBuf,
    /// Entries that match: byte for byte once `compared`, by kind and size
    /// before that.
    pub matched: usize,
    pub different: usize,
    pub missing: usize,
    /// Entries holding only Mac metadata that are not on disk as files.
    pub mac: usize,
    /// One entry that differs or is missing.
    pub example: Option<PathBuf>,
    /// The contents were compared. Otherwise a name or a size ruled the
    /// folder out and nothing was read.
    pub compared: bool,
}

#[derive(Clone, Debug)]
pub struct Report {
    /// The archive, or its first volume.
    pub archive: PathBuf,
    pub volumes: Vec<Volume>,
    /// The size of every volume together.
    pub size: u64,
    pub format: Option<&'static str>,
    pub entries: Option<usize>,
    pub outcome: Outcome,
    /// What there is to say about the outcome, for a person.
    pub detail: Option<String>,
    pub tally: Option<Tally>,
    /// An identical archive that has to stay because one of its volumes is a
    /// file this archive was compared with, or the other way round: see
    /// [`settle`].
    pub kept_for: Option<PathBuf>,
    /// The files the entries were compared with, as they were then.
    proof: Vec<Proven>,
}

#[derive(Clone, Debug)]
struct Proven {
    rel: PathBuf,
    id: Identity,
}

impl Report {
    fn new(archive: &Path) -> Self {
        Self {
            archive: archive.to_path_buf(),
            volumes: Vec::new(),
            size: 0,
            format: None,
            entries: None,
            outcome: Outcome::NotExtracted,
            detail: None,
            tally: None,
            kept_for: None,
            proof: Vec::new(),
        }
    }

    fn skipped(mut self, why: Why, detail: impl Into<String>) -> Self {
        self.outcome = Outcome::Skipped(why);
        self.detail = Some(detail.into());
        self
    }

    /// Whether removing the archive loses nothing: everything in it was
    /// compared with files that stay.
    pub fn removable(&self) -> bool {
        self.outcome == Outcome::Identical && self.kept_for.is_none()
    }

    fn rests_on(&self, other: &Report) -> bool {
        let volumes: HashSet<_> = other.volumes.iter().map(|v| file_key(&v.id)).collect();
        self.proof
            .iter()
            .any(|p| volumes.contains(&file_key(&p.id)))
    }
}

fn file_key(id: &Identity) -> (u64, u64) {
    (id.volume, id.file)
}

/// Decides which of the identical archives can go together. One archive's
/// contents can be another archive: `backup.zip` holds `game.zip`, which is
/// also extracted next to it. Either can go, since the other then still
/// holds what it held, but not both. The larger one goes, and the other is
/// marked with [`Report::kept_for`].
pub fn settle(reports: &mut [Report]) {
    let mut order: Vec<usize> = (0..reports.len())
        .filter(|&i| reports[i].outcome == Outcome::Identical)
        .collect();
    order.sort_by_key(|&i| std::cmp::Reverse(reports[i].size));
    let mut going: Vec<usize> = Vec::new();
    for i in order {
        let tied = going
            .iter()
            .find(|&&j| reports[i].rests_on(&reports[j]) || reports[j].rests_on(&reports[i]));
        reports[i].kept_for = tied.map(|&j| reports[j].archive.clone());
        if reports[i].kept_for.is_none() {
            going.push(i);
        }
    }
}

/// What [`look`] found out without reading an entry's data.
// One at a time, and taken apart at once.
#[allow(clippy::large_enum_variant)]
pub enum Look {
    Done(Report),
    /// Every entry has a file of its kind and size: the contents decide.
    Compare(Comparison),
}

/// An archive whose entries all seem to be on disk.
pub struct Comparison {
    job: Job,
    report: Report,
    rels: HashSet<PathBuf>,
    mac: HashSet<PathBuf>,
    attributes: bool,
}

/// Opens the archive at `primary` and looks for its contents where people
/// extract to: the folder named after it, the folder it is in, and each of
/// `into` with the folder named after it inside. `password` and then
/// whatever `ask` gives are tried on an encrypted archive, as in
/// [`session::open_encrypted`].
pub fn look(
    primary: &Path,
    into: &[PathBuf],
    names: Option<NameEncoding>,
    password: Option<String>,
    reads: &Arc<Reads>,
    ask: impl FnMut(bool) -> Option<String>,
) -> Look {
    let _quiet = platform::NoDownloads::begin();
    let mut report = Report::new(primary);
    if let Some((why, detail)) = in_the_way(primary, &mut report) {
        return Look::Done(report.skipped(why, detail));
    }
    let mut password = password;
    let opened = session::with_password(&mut password, ask, |password| {
        let job = Job::open_names(primary, false, password, names, reads.clone())?;
        job.check_password()?;
        Ok(job)
    });
    let job = match opened {
        Ok(job) => job,
        Err(e) => {
            let (why, detail) = refused(primary, &e);
            return Look::Done(report.skipped(why, detail));
        }
    };
    report.format = Some(job.format_name);
    report.entries = Some(job.item_count());
    if let Some(why) = job.extraction_refusal() {
        return Look::Done(report.skipped(Why::SameName, why));
    }
    if job.item_count() == 0 {
        return Look::Done(match job.accounts_for_itself() {
            Some(_) => report.skipped(Why::Empty, "it holds no entries"),
            None => report.skipped(Why::Unlisted, UNLISTED),
        });
    }

    let mut best: Option<Seen> = None;
    for root in roots(primary, job.format_name, into) {
        let seen = Seen::of(&job, &root, &report.volumes);
        if best.as_ref().is_none_or(|b| seen.rank() > b.rank()) {
            best = Some(seen);
        }
    }
    let Some(seen) = best.filter(|s| s.tally.matched > 0) else {
        return Look::Done(report);
    };
    let whole = seen.tally.different + seen.tally.missing == 0;
    report.tally = Some(seen.tally);
    if !whole {
        report.outcome = Outcome::Different;
        return Look::Done(report);
    }
    if seen.cloud > 0 {
        let why = format!(
            "{} of its files are in the cloud and not on this disk; comparing them would \
             download them",
            seen.cloud
        );
        return Look::Done(report.skipped(Why::Placeholder, why));
    }
    let root = &report.tally.as_ref().expect("set above").root;
    if job.check_case(root).is_err() {
        let why = "it holds names that are one file on this disk, so one of them can't be there";
        return Look::Done(report.skipped(Why::SameName, why));
    }
    let Some(accounted) = job.accounts_for_itself() else {
        return Look::Done(report.skipped(Why::Unlisted, UNLISTED));
    };
    Look::Compare(Comparison {
        job,
        report,
        rels: seen.rels,
        mac: seen.mac,
        attributes: accounted.attributes,
    })
}

const UNLISTED: &str = "it holds data that is none of its files, or may, so a comparison of its \
                        files would not cover all of it";

/// What rules an archive out before it is read, and its volumes.
fn in_the_way(primary: &Path, report: &mut Report) -> Option<(Why, String)> {
    let pack = {
        let mut s = primary.as_os_str().to_owned();
        s.push(".hatchzip-pack");
        PathBuf::from(s)
    };
    if Paths::for_archive(primary).any_exist() || fs::symlink_metadata(&pack).is_ok() {
        return Some((
            Why::InProgress,
            "HatchZip has progress files next to it: finish or restore that run first".into(),
        ));
    }
    // Opens the first volume without reading it, which downloads nothing.
    let parts: Vec<PathBuf> = match Storage::open(primary, false) {
        Ok(s) => s.parts().iter().map(|p| p.path.clone()).collect(),
        Err(e) => return Some((Why::Unreadable, one_line(format!("{e:#}")))),
    };
    for path in parts {
        let (meta, id) = match fs::symlink_metadata(&path)
            .and_then(|m| Ok((platform::meta_identity(&path, &m)?, m)))
        {
            Ok((id, meta)) => (meta, id),
            Err(e) => return Some((Why::Unreadable, e.to_string())),
        };
        report.size = report.size.saturating_add(meta.len());
        if meta.is_symlink() {
            return Some((
                Why::Link,
                "it is a link, so removing it would free nothing".into(),
            ));
        }
        if placeholder(&path, &meta) {
            return Some((
                Why::Placeholder,
                "it is in the cloud and not on this disk; reading it would download it".into(),
            ));
        }
        if platform::names(&path, &meta).unwrap_or(1) > 1 {
            return Some((
                Why::HardLinked,
                "it has another hard link, so removing it would free nothing".into(),
            ));
        }
        // A clock that says the file is from the future says nothing about
        // how long ago that was.
        let settled = meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= STILL_ARRIVING);
        let downloading = DOWNLOAD_SUFFIXES.iter().any(|suffix| {
            let mut s = path.as_os_str().to_owned();
            s.push(suffix);
            fs::symlink_metadata(PathBuf::from(s)).is_ok()
        });
        if !settled || downloading {
            return Some((
                Why::Recent,
                "it may still be downloading: it changed within the last minute, or a partial \
                 download is next to it"
                    .into(),
            ));
        }
        report.volumes.push(Volume { path, id });
    }
    None
}

/// Whether reading the file, or listing the folder, would download it.
fn placeholder(path: &Path, meta: &fs::Metadata) -> bool {
    // Only the system can make a real one, so debug builds let the tests
    // name a file to be taken for one.
    let named = cfg!(debug_assertions)
        && std::env::var_os("HATCHZIP_PLACEHOLDER")
            .is_some_and(|name| path.file_name() == Some(&name));
    named || platform::is_placeholder(meta)
}

/// Why an archive that did not open was skipped.
fn refused(primary: &Path, e: &anyhow::Error) -> (Why, String) {
    if e.is::<archive::PasswordNeeded>() {
        return (Why::Encrypted, "give its password to check it".into());
    }
    if e.is::<archive::WrongPassword>() {
        return (Why::WrongPassword, "no password given opens it".into());
    }
    let detail = one_line(format!("{e:#}"));
    if e.is::<archive::Damaged>() {
        (Why::Damaged, detail)
    } else if archive::nested_kind(primary).is_none() && names_an_archive(primary) {
        (
            Why::Unreadable,
            format!("it does not read as what its name says: {detail}"),
        )
    } else {
        (Why::Unreadable, detail)
    }
}

/// The folders an archive's contents may be in, each once.
fn roots(primary: &Path, format: &str, into: &[PathBuf]) -> Vec<PathBuf> {
    let own = session::default_output_for(primary, format);
    let mut roots = vec![own.clone()];
    roots.extend(primary.parent().map(Path::to_path_buf));
    for folder in into {
        roots.push(folder.clone());
        if let Some(name) = session::default_output(primary).file_name() {
            roots.push(folder.join(name));
        }
    }
    let mut seen = HashSet::new();
    roots
        .into_iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .filter(|r| r.is_dir() && seen.insert(r.clone()))
        .collect()
}

/// The names in one folder, spelled as the disk has them, decomposed since
/// HFS+ stores them so.
type Listing = HashSet<String>;

fn spelling(name: &OsStr) -> String {
    name.to_string_lossy().nfd().collect()
}

/// An archive's entries held against one folder by name, kind and size.
struct Seen {
    tally: Tally,
    bytes: u64,
    cloud: usize,
    rels: HashSet<PathBuf>,
    mac: HashSet<PathBuf>,
}

impl Seen {
    fn of(job: &Job, root: &Path, volumes: &[Volume]) -> Self {
        let mut disk = Disk {
            root,
            folders: HashMap::new(),
            cloud: false,
        };
        let mut seen = Self {
            tally: Tally {
                root: root.to_path_buf(),
                ..Tally::default()
            },
            bytes: 0,
            cloud: 0,
            rels: HashSet::new(),
            mac: HashSet::new(),
        };
        let own: HashSet<_> = volumes.iter().map(|v| file_key(&v.id)).collect();
        let items = || job.units.iter().flat_map(|u| &u.items);
        let symlinks: HashSet<&Path> = items()
            .filter(|i| i.kind == Kind::Symlink)
            .map(|i| i.path.as_path())
            .collect();
        for item in items() {
            let tally = &mut seen.tally;
            let there = match item.kind {
                Kind::Dir => disk.folder(&item.path).then_some(true),
                _ => disk.meta(&item.path).map(|(path, meta)| {
                    let same = match &item.kind {
                        Kind::Symlink => meta.is_symlink(),
                        Kind::HardLink(to) if symlinks.contains(to.as_path()) => meta.is_symlink(),
                        _ => meta.is_file() && meta.len() == item.size,
                    };
                    // An archive is no proof of itself.
                    let itself = same
                        && !meta.is_symlink()
                        && platform::meta_identity(&path, &meta)
                            .is_ok_and(|id| own.contains(&file_key(&id)));
                    if same && !itself && placeholder(&path, &meta) {
                        seen.cloud += 1;
                    }
                    same && !itself
                }),
            };
            match there {
                Some(true) => {
                    tally.matched += 1;
                    seen.bytes = seen.bytes.saturating_add(item.size);
                    if matches!(item.kind, Kind::File | Kind::Symlink) {
                        seen.rels.insert(item.path.clone());
                    }
                }
                None if mac_metadata(item) => {
                    tally.mac += 1;
                    if item.kind != Kind::Dir {
                        seen.mac.insert(item.path.clone());
                    }
                }
                other => {
                    match other {
                        Some(_) => tally.different += 1,
                        None => tally.missing += 1,
                    }
                    tally.example.get_or_insert_with(|| item.path.clone());
                }
            }
        }
        // A folder in the cloud can't be listed without downloading it, so
        // what is in it is not known to be missing.
        if disk.cloud {
            seen.cloud += seen.tally.missing;
            seen.tally.matched += seen.tally.missing;
            seen.tally.missing = 0;
        }
        seen
    }

    /// The folder that holds the most of the archive is the one reported.
    fn rank(&self) -> (bool, u64, usize) {
        let whole = self.tally.different + self.tally.missing == 0;
        (whole, self.bytes, self.tally.matched)
    }
}

/// Whether an entry that is not on disk is one Apple's archivers add to
/// carry a file's extended attributes, by its name. Its first bytes are
/// checked when the archive is read.
fn mac_metadata(item: &Item) -> bool {
    let in_folder = item.path.iter().next() == Some(OsStr::new("__MACOSX"));
    match item.kind {
        Kind::Dir => in_folder,
        Kind::File => item
            .path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("._")),
        _ => false,
    }
}

/// What is on disk below one folder, never followed through a link, with
/// every folder listed once.
struct Disk<'a> {
    root: &'a Path,
    folders: HashMap<PathBuf, Option<Listing>>,
    cloud: bool,
}

impl Disk<'_> {
    /// Whether `rel` is a folder spelled as in the entry.
    fn folder(&mut self, rel: &Path) -> bool {
        self.listing(rel).is_some()
    }

    /// What is at `rel`, if every name on the way is spelled as in the
    /// entry: where the disk ignores case, `makefile` also opens a
    /// `Makefile`.
    fn meta(&mut self, rel: &Path) -> Option<(PathBuf, fs::Metadata)> {
        let name = spelling(rel.file_name()?);
        if !self.listing(rel.parent()?)?.contains(&name) {
            return None;
        }
        let path = self.root.join(rel);
        let meta = fs::symlink_metadata(&path).ok()?;
        Some((path, meta))
    }

    fn listing(&mut self, rel: &Path) -> Option<&Listing> {
        if !self.folders.contains_key(rel) {
            let listed = self.list(rel);
            self.folders.insert(rel.to_path_buf(), listed);
        }
        self.folders.get(rel)?.as_ref()
    }

    fn list(&mut self, rel: &Path) -> Option<Listing> {
        let (path, meta) = if rel.as_os_str().is_empty() {
            (self.root.to_path_buf(), fs::metadata(self.root).ok()?)
        } else {
            self.meta(rel)?
        };
        if !meta.is_dir() {
            return None;
        }
        if placeholder(&path, &meta) {
            self.cloud = true;
            return None;
        }
        fs::read_dir(path)
            .ok()?
            .map(|e| e.map(|e| spelling(&e.file_name())))
            .collect::<std::io::Result<_>>()
            .ok()
    }
}

impl Comparison {
    /// How many bytes [`Self::run`] decodes, for a progress bar.
    pub fn total(&self) -> u64 {
        let files = self.job.units.iter().flat_map(|u| &u.items);
        files
            .filter(|i| i.kind == Kind::File)
            .fold(0, |sum, i| sum.saturating_add(i.size))
    }

    /// Decodes every entry and compares it with its file. `None` once `stop`
    /// is set.
    pub fn run(self, on_bytes: &(dyn Fn(u64) + Sync), stop: &AtomicBool) -> Option<Report> {
        let _quiet = platform::NoDownloads::begin();
        let Self {
            job,
            mut report,
            rels,
            mac,
            attributes,
        } = self;
        let root = report.tally.as_ref()?.root.clone();
        let reads = job.storage.reads();
        let gaps = reads.gaps.load(Ordering::Relaxed);
        let compared = job.compare_all(&root, &rels, on_bytes, stop);
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let compared = match compared {
            Ok(c) => c,
            Err(e) => {
                let detail = one_line(format!("{e:#}"));
                return Some(report.skipped(Why::Damaged, detail));
            }
        };
        // A volume that went away reads as zeros, which a file can hold too.
        if reads.gaps.load(Ordering::Relaxed) != gaps {
            let why = "part of it could not be read";
            return Some(report.skipped(Why::Changed, why));
        }
        // Data under a folder or a hard link, which no file has: only the
        // decoder can tell in a format that packs entries together.
        let mut items = job.units.iter().flat_map(|u| &u.items);
        if items.any(|i| {
            matches!(i.kind, Kind::Dir | Kind::HardLink(_) | Kind::FileCopy(_))
                && compared.starts.get(&i.path).is_some_and(|s| !s.is_empty())
        }) {
            return Some(report.skipped(Why::Unlisted, UNLISTED));
        }

        let mut same = compared.same;
        for item in job.units.iter().flat_map(|u| &u.items) {
            // The entry must decode to what the archive records for it.
            if item.kind == Kind::File
                && same.get(&item.path).is_some_and(|id| id.size != item.size)
            {
                same.remove(&item.path);
            }
        }
        let links = hard_links(&job, &root, &same);
        same.extend(links);
        let mut wrong = BTreeSet::new();
        for item in job.units.iter().flat_map(|u| &u.items) {
            let expected = item.kind != Kind::Dir && !mac.contains(&item.path);
            if expected && !same.contains_key(&item.path) {
                wrong.insert(&item.path);
            }
        }
        // Named like Mac metadata, and something else: a file that is gone.
        let lost: BTreeSet<&PathBuf> = mac
            .iter()
            .filter(|p| compared.starts.get(*p).is_none_or(|s| *s != APPLE_DOUBLE))
            .collect();
        let tally = report.tally.as_mut()?;
        tally.compared = true;
        tally.matched -= wrong.len();
        tally.different = wrong.len();
        tally.mac -= lost.len();
        tally.missing = lost.len();
        tally.example = wrong.first().or(lost.first()).map(|p| (*p).clone());
        report.outcome = match tally {
            t if t.different + t.missing > 0 => Outcome::Different,
            t if t.mac > 0 => Outcome::MacMetadata,
            _ => Outcome::Identical,
        };
        if report.outcome == Outcome::Different {
            return Some(report);
        }
        if attributes && report.outcome == Outcome::Identical {
            let why = "every file is identical, but its headers also hold extended attributes or \
                       other records, which were not compared";
            return Some(report.skipped(Why::Attributes, why));
        }
        report.proof = same
            .into_iter()
            .map(|(rel, id)| Proven { rel, id })
            .collect();
        touch_after_compare(&root);
        if let Err(what) = still_there(&job, &report) {
            return Some(report.skipped(
                Why::Changed,
                format!(
                    "{} changed while it was compared",
                    platform::shown_path(&what)
                ),
            ));
        }
        Some(report)
    }
}

/// The hard link entries that are on disk, as a link to their target or as a
/// copy of it, which for a symbolic link is another to the same place. The
/// archive holds no data for them, only the target's name, and the target is
/// in `same` only once it was compared.
fn hard_links(
    job: &Job,
    root: &Path,
    same: &HashMap<PathBuf, Identity>,
) -> Vec<(PathBuf, Identity)> {
    let mut found = Vec::new();
    for item in job.units.iter().flat_map(|u| &u.items) {
        let (Kind::HardLink(target) | Kind::FileCopy(target)) = &item.kind else {
            continue;
        };
        let path = root.join(&item.path);
        let (Some(of), Ok(id)) = (same.get(target), platform::path_identity(&path)) else {
            continue;
        };
        let linked = file_key(of) == file_key(&id);
        let target = root.join(target);
        let copied = || match fs::read_link(&target) {
            Ok(to) => fs::read_link(&path).is_ok_and(|t| t == to),
            Err(_) => engine::same_content(&path, &target),
        };
        if linked || copied() && platform::path_identity(&path).is_ok_and(|now| now == id) {
            found.push((item.path.clone(), id));
        }
    }
    found
}

/// Checks that the archive and everything it was compared with are what they
/// were when they were read, or gives the path of what is not.
fn still_there(job: &Job, report: &Report) -> Result<(), PathBuf> {
    let same = |path: &Path, id: &Identity| match platform::path_identity(path) {
        Ok(now) if now == *id => Ok(()),
        _ => Err(path.to_path_buf()),
    };
    for v in &report.volumes {
        same(&v.path, &v.id)?;
    }
    let parts = job.storage.parts();
    if parts.len() != report.volumes.len()
        || parts
            .iter()
            .zip(&report.volumes)
            .any(|(p, v)| p.path != v.path)
    {
        return Err(report.archive.clone());
    }
    let Some(tally) = &report.tally else {
        return Ok(());
    };
    for p in &report.proof {
        same(&tally.root.join(&p.rel), &p.id)?;
    }
    // A folder swapped for a link leads somewhere else, whatever is there.
    session::check_no_links_on_the_way(job, &tally.root).map_err(|_| tally.root.clone())?;
    for item in job.units.iter().flat_map(|u| &u.items) {
        let path = tally.root.join(&item.path);
        if item.kind == Kind::Dir
            && !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir())
            && !mac_metadata(item)
        {
            return Err(path);
        }
    }
    Ok(())
}

/// Lets the test suite change something between the comparison and the check
/// that nothing changed: `HATCHZIP_TOUCH_AFTER_COMPARE=<path>`, relative to
/// the folder compared with or absolute, gets a byte added.
fn touch_after_compare(root: &Path) {
    use std::io::Write;
    if cfg!(debug_assertions)
        && let Some(path) = std::env::var_os("HATCHZIP_TOUCH_AFTER_COMPARE")
        && let Ok(mut f) = fs::OpenOptions::new().append(true).open(root.join(path))
    {
        let _ = f.write_all(b"x");
    }
}
