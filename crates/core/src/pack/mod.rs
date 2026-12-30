//! Packing a folder into ZIP or 7z, or a single file into a Zstandard stream.
//!
//! [`plan`] and [`pack`] never remove or change anything in the source
//! folder: they write a new archive next to it, and only under a temporary
//! name until the archive is complete, flushed and read back, so a crash
//! never leaves a half-written archive under the name asked for. [`plan`]
//! walks the folder and refuses whatever it can before a byte is written;
//! [`pack`] writes the plan.
//!
//! [`remove`] packs a folder there is no room to copy, removing each file
//! once it is safely in the archive, with a journal and a resume.
//!
//! ZIP is the default and the only format for [`remove`]. Each file,
//! folder and link has its own entry, with sizes in the local headers
//! and the central directory at the end. With a [`Password`], each file's
//! data is encrypted as WinZip AES-256 (see `aes.rs`).
//!
//! Packing as 7z always keeps the source. Each non-empty file gets its
//! own LZMA2 block so extraction can free it as it goes.
//!
//! ZIP and 7z are compressed on several threads (see `threads.rs`), a
//! Zstandard stream on one. Everything else, from opening a source to
//! writing the archive, stays on the calling one.

mod aes;
mod files;
#[cfg(debug_assertions)]
pub mod inplace;
mod journal;
pub mod remove;
mod sevenz;
mod threads;
pub use threads::with_thread_limit;
mod writer;
mod zst;

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};

pub use aes::Password;
pub(crate) use journal::{SavedId, new_id};
use writer::{Meta, Writer};
pub use writer::{Method, Stopped};

use crate::archive::Kind as ArchiveKind;
use crate::{fsutil, platform};

/// A pack that keeps its source can also write 7z. The ZIP methods used
/// by a pack that removes its sources stay separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip(Method),
    SevenZ,
    /// One regular file, always kept.
    Zstd,
}

impl From<Method> for Format {
    fn from(method: Method) -> Self {
        Self::Zip(method)
    }
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip(_) => "zip",
            Self::SevenZ => "7z",
            Self::Zstd => "zst",
        }
    }

    fn signature(self) -> &'static [u8] {
        match self {
            Self::Zip(_) => b"PK\x03\x04",
            Self::SevenZ => sevenz::SIGNATURE,
            Self::Zstd => b"\x28\xb5\x2f\xfd",
        }
    }
}

/// Added to the archive's name while it is written.
pub const TEMP_SUFFIX: &str = ".hatchzip-pack-part";

/// The disk filled while the archive was written. The partial archive was
/// removed and the source folder is unchanged.
#[derive(Debug)]
pub struct NoSpace(pub anyhow::Error);

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for NoSpace {}

enum Kind {
    Dir,
    /// With its size when the folder was walked.
    File(u64),
    Link(String),
}

struct Entry {
    /// The path in the archive; a folder's without its trailing `/`.
    name: String,
    path: PathBuf,
    kind: Kind,
    mode: u32,
    mtime: Option<SystemTime>,
    /// What the item was when the folder was walked, for a pack that
    /// removes it.
    id: Option<platform::Identity>,
    /// Why a pack that removes its sources leaves this one where it is.
    keep: Option<&'static str>,
}

impl Entry {
    /// What a file held when the folder was walked.
    fn size(&self) -> u64 {
        match self.kind {
            Kind::File(size) => size,
            _ => 0,
        }
    }
}

/// What a pack that removes its sources also looks at in every item, since
/// the archive will be the only copy.
struct Checks {
    keep_hard_links: bool,
    drop_metadata: bool,
    allow_sparse: bool,
    /// Entries an earlier run already has in the archive: whatever is left
    /// of them in the folder is compared with the archive, not checked.
    committed: std::collections::HashSet<String>,
}

/// What a pack that removes its sources says about a folder without
/// refusing it.
#[derive(Default)]
struct Notes {
    /// Files that belong to another user, whom extraction does not give
    /// them back to.
    owners: u64,
    /// Files with setuid, setgid or sticky bits, which extraction drops.
    special_bits: u64,
    /// Files with other hard links, packed and kept.
    hard_links: u64,
    /// Names that differ only in case, in a folder that keeps them apart.
    case: u64,
    /// With `--drop-metadata`: how many items carry each kind of thing a
    /// ZIP made by pack does not bring back.
    lost: std::collections::BTreeMap<&'static str, u64>,
}

/// A symbolic link whose target is outside the folder. It is stored as is
/// and never followed, as every link is, and listed so the person knows the
/// archive refers to something it does not hold.
pub struct Outside {
    /// As the archive names it.
    pub name: String,
    pub target: PathBuf,
}

/// What [`pack`] will write, worked out before anything is.
pub struct Plan {
    /// The folder or single file, canonical.
    pub source: PathBuf,
    /// The only items of it that are packed, when it was given several.
    pub items: Option<Vec<String>>,
    /// The archive to create, in its folder's canonical form.
    pub archive: PathBuf,
    /// Where the archive is written until it is complete.
    pub temp: PathBuf,
    /// A file left at [`Plan::temp`] by an earlier run that stopped: empty,
    /// or starting with the archive's signature. [`pack`] removes it, unless a run is
    /// still writing it.
    pub leftover: bool,
    format: Format,
    entries: Vec<Entry>,
    pub files: u64,
    pub folders: u64,
    pub links: u64,
    /// The files' sizes, summed.
    pub bytes: u64,
    /// Links stored whose targets are outside the folder.
    pub outside: Vec<Outside>,
    /// The most space the archive can take with this format, including its index.
    pub needed: u64,
    /// Free space where the archive goes.
    pub available: u64,
    /// The archive goes on the disk the folder is on.
    pub same_disk: bool,
    /// Every file is to be encrypted, and [`pack`] takes the password.
    pub encrypted: bool,
}

impl Plan {
    pub fn fits(&self) -> bool {
        self.needed <= self.available
    }
}

/// Walks `source` and checks everything that can be checked before writing
/// `archive`, with every file encrypted when `encrypted`. Nothing is
/// written.
pub fn plan(
    source: &Path,
    archive: &Path,
    format: impl Into<Format>,
    encrypted: bool,
) -> Result<Plan> {
    planned(source, None, archive, format.into(), encrypted)
}

/// Plans a pack of only `items` of `folder`, each a name directly in it,
/// into one archive whose entries start with the items' names.
pub fn plan_items(
    folder: &Path,
    items: &[String],
    archive: &Path,
    format: impl Into<Format>,
    encrypted: bool,
) -> Result<Plan> {
    planned(folder, Some(items), archive, format.into(), encrypted)
}

fn ends_with_separator(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .last()
        .is_some_and(|&b| std::path::is_separator(b as char))
}

fn planned(
    source: &Path,
    items: Option<&[String]>,
    archive: &Path,
    format: Format,
    encrypted: bool,
) -> Result<Plan> {
    if format == Format::SevenZ && encrypted && !cfg!(feature = "sevenz-aes256") {
        bail!("7z packing encryption is not available in this build. Nothing was written");
    }
    let source = if format == Format::Zstd {
        if encrypted || items.is_some() {
            bail!("Zstandard takes one file without encryption. Nothing was written");
        }
        if ends_with_separator(source) {
            bail!("Zstandard takes one regular file. Nothing was written");
        }
        // Resolve the parent only. The last component must not be a link.
        let path = std::path::absolute(source)
            .with_context(|| format!("resolving {}", platform::shown_path(source)))?;
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            bail!("Zstandard takes one regular file. Nothing was written");
        };
        fs::canonicalize(parent)
            .with_context(|| format!("cannot open the folder {}", platform::shown_path(parent)))?
            .join(name)
    } else {
        fs::canonicalize(source)
            .with_context(|| format!("cannot open the folder {}", platform::shown_path(source)))?
    };
    let meta = fs::symlink_metadata(&source)
        .with_context(|| format!("reading {}", platform::shown_path(&source)))?;
    if format == Format::Zstd {
        if !meta.is_file() {
            bail!("Zstandard takes one regular file. Nothing was written");
        }
    } else if !meta.is_dir() {
        bail!(
            "{} is not a folder. pack takes a folder and packs everything inside it",
            platform::shown_path(&source)
        );
    }
    let items = match items {
        None if format == Format::Zstd => None,
        Some(items) => Some(check_items(&source, items)?),
        None => {
            check_source(&source, &meta)?;
            None
        }
    };
    let archive = archive_path(archive, &source, items.as_deref(), format.extension())?;
    remove::refuse_if_packing(&archive)?;
    let mut temp = archive.as_os_str().to_owned();
    temp.push(TEMP_SUFFIX);
    let temp = PathBuf::from(temp);
    let leftover = match fs::symlink_metadata(&temp) {
        Ok(m) if m.is_file() && left_by_another_pack(&temp, format)? => true,
        Ok(_) => bail!(not_ours(&temp)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", platform::shown_path(&temp)));
        }
    };

    let mut walk = Walk {
        source: source.clone(),
        items: items.clone(),
        device: platform::device(&meta),
        entries: Vec::new(),
        outside: Vec::new(),
        refused: Vec::new(),
        checks: None,
        notes: Notes::default(),
    };
    match &items {
        Some(items) => {
            for item in items {
                walk.item(&source.join(item), &mut vec![item.clone()])?;
            }
        }
        None if format == Format::Zstd => walk.entries.push(zst::entry(&source, &meta)?),
        None => walk.dir(&source, &mut Vec::new())?,
    }
    walk.refuse("so nothing was written")?;

    let (mut files, mut folders, mut links, mut bytes) = (0, 0, 0, 0);
    let mut needed = match format {
        Format::Zstd => 0,
        Format::Zip(_) => writer::END_RECORDS,
        Format::SevenZ => {
            sevenz::HEADER
                + if encrypted {
                    sevenz::ENCRYPTED_HEADER
                } else {
                    0
                }
        }
    };
    for e in &walk.entries {
        let size = match &e.kind {
            Kind::Dir => {
                folders += 1;
                0
            }
            Kind::Link(t) => {
                if format == Format::SevenZ {
                    bail!(
                        "{} is a symbolic link. Use ZIP to pack links. Nothing was written",
                        e.name
                    );
                }
                links += 1;
                t.len() as u64
            }
            Kind::File(size) => {
                files += 1;
                bytes += size;
                *size
            }
        };
        match format {
            Format::Zstd => needed = zst::bound(size),
            Format::SevenZ => needed += sevenz::bound(&e.name, size, encrypted),
            Format::Zip(method) => {
                let name = e.name.len() as u64 + 1;
                let mut data = size;
                if matches!(e.kind, Kind::File(_)) {
                    if let Method::Deflate(level) = method {
                        data = writer::deflate_bound(size, level);
                    }
                    if encrypted {
                        // And the AES field in both headers.
                        data += aes::OVERHEAD + 2 * aes::EXTRA;
                    }
                }
                needed += writer::LOCAL_FIXED
                    + writer::CENTRAL_FIXED
                    + 2 * (name + writer::EXTRA_MAX)
                    + data;
            }
        }
    }
    let folder = archive.parent().unwrap_or(Path::new("."));
    Ok(Plan {
        available: fsutil::available_space(folder)?,
        same_disk: fsutil::same_filesystem(&source, folder),
        source,
        items,
        archive,
        temp,
        leftover,
        format,
        entries: walk.entries,
        files,
        folders,
        links,
        bytes,
        outside: walk.outside,
        needed,
        encrypted,
    })
}

/// Items of one folder packed together: each a name directly in it, once,
/// and each checked as a folder packed whole is. Returns them under the
/// names the folder lists them by, which are the ones to use from then on.
/// An item that is gone keeps the name given and is left to the walk, which
/// knows whether a resume removed it.
fn check_items(folder: &Path, items: &[String]) -> Result<Vec<String>> {
    if items.is_empty() {
        bail!("no items to pack in {}", platform::shown_path(folder));
    }
    let listed: Vec<String> = fs::read_dir(folder)
        .and_then(|entries| entries.collect::<io::Result<Vec<_>>>())
        .with_context(|| format!("reading the folder {}", platform::shown_path(folder)))?
        .into_iter()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut real = Vec::with_capacity(items.len());
    for item in items {
        if item.is_empty()
            || item == "."
            || item == ".."
            || item.chars().any(std::path::is_separator)
        {
            bail!(
                "'{item}' is not the name of an item in {}",
                platform::shown_path(folder)
            );
        }
        let name = listed_name(folder, item, &listed)?;
        if !seen.insert(fsutil::fold_name(&name)) {
            bail!(
                "'{item}' is given twice, or with another name that differs only in case. \
                 Nothing was written"
            );
        }
        let path = folder.join(&name);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            check_source(&path, &meta)?;
            // A system folder may be a link, as /etc is on macOS and /bin
            // on many Linux systems, and the list has where it leads.
            if meta.is_symlink()
                && let Ok(target) = fs::canonicalize(&path)
            {
                check_system(&target)?;
            }
        }
        real.push(name);
    }
    Ok(real)
}

/// The name `folder` lists `item` by. Where the disk ignores case or how an
/// accent is written, what was typed opens an item listed under another
/// name, and the archive would bring it back under the one typed.
fn listed_name(folder: &Path, item: &str, listed: &[String]) -> Result<String> {
    let path = folder.join(item);
    if listed.iter().any(|n| n == item) {
        return Ok(item.to_owned());
    }
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(item.to_owned()),
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", platform::shown_path(&path)));
        }
    }
    let key = fsutil::fold_name(item);
    let mut alike = listed.iter().filter(|n| fsutil::fold_name(n) == key);
    if let (Some(name), None) = (alike.next(), alike.next()) {
        return Ok(name.clone());
    }
    // A short name on Windows, or several names that fold alike: the system
    // says which one it is, and its answer has to be a name in the folder.
    fs::canonicalize(&path)
        .ok()
        .filter(|p| p.parent() == Some(folder))
        .and_then(|p| p.file_name()?.to_str().map(str::to_owned))
        .filter(|name| listed.contains(name))
        .with_context(|| {
            format!(
                "{} is listed in its folder under another name. Give the name as the folder \
                 lists it. Nothing was written",
                platform::shown_path(&path)
            )
        })
}

/// A drive's root, a mount point, and the system's own folders are never
/// packed, nor a folder that holds one.
fn check_source(source: &Path, meta: &fs::Metadata) -> Result<()> {
    let Some(parent) = source.parent() else {
        bail!(
            "{} is the root of a drive. Pack a folder on it instead",
            platform::shown_path(source)
        );
    };
    if let (Some(here), Ok(up)) = (platform::device(meta), fs::metadata(parent))
        && platform::device(&up) != Some(here)
    {
        bail!(
            "{} is where a drive is mounted. Pack a folder on it instead",
            platform::shown_path(source)
        );
    }
    check_system(source)
}

/// Refuses one of the system's own folders, the home folder, and a folder
/// that holds one.
fn check_system(source: &Path) -> Result<()> {
    for system in platform::system_folders() {
        let system = fs::canonicalize(&system).unwrap_or(system);
        if system.ancestors().any(|a| fsutil::same_path(a, source)) {
            if fsutil::same_path(&system, source) {
                bail!(
                    "{} is a system folder or the home folder, which pack does not take whole. \
                     Pack a folder inside it instead",
                    platform::shown_path(source)
                );
            }
            bail!(
                "{} holds {}, a system folder or the home folder, which pack does not take \
                 whole. Pack a folder inside it instead",
                platform::shown_path(source),
                platform::shown_path(&system)
            );
        }
    }
    Ok(())
}

/// The archive's path with its folder canonical, refused when it is inside
/// the folder being packed, or an item of it, or already exists.
fn archive_path(
    archive: &Path,
    source: &Path,
    items: Option<&[String]>,
    extension: &str,
) -> Result<PathBuf> {
    let archive = archive_place(archive, source, items, extension)?;
    match fs::symlink_metadata(&archive) {
        Ok(_) => bail!(
            "{} already exists. pack never overwrites a file; choose another name or remove it. \
             Nothing was written",
            platform::shown_path(&archive)
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(archive),
        Err(e) => Err(e).with_context(|| format!("reading {}", platform::shown_path(&archive))),
    }
}

/// The archive's path with its folder canonical, refused when it is inside
/// the folder being packed or named for another format. An existing folder, or a
/// path ending in a separator, means the archive goes inside it under the
/// source folder's name.
fn archive_place(
    archive: &Path,
    source: &Path,
    items: Option<&[String]>,
    extension: &str,
) -> Result<PathBuf> {
    // Without its trailing separator, which makes a file's metadata fail as
    // "not a directory" instead of saying it is a file.
    let given: PathBuf = std::path::absolute(archive)
        .with_context(|| format!("resolving {}", platform::shown_path(archive)))?
        .components()
        .collect();
    let ends_in_separator = archive
        .as_os_str()
        .as_encoded_bytes()
        .last()
        .is_some_and(|&b| std::path::is_separator(b as char));
    let (name, folder) = match fs::metadata(&given) {
        Ok(m) if m.is_dir() => {
            let Some(name) = source.file_name() else {
                bail!(
                    "{} is not a file name for the archive",
                    platform::shown_path(archive)
                );
            };
            let mut name = name.to_os_string();
            name.push(".");
            name.push(extension);
            (name, given.as_path())
        }
        Ok(_) if ends_in_separator => bail!(
            "{} is a file, not a folder. Give a folder for the archive to go in, or a name \
             ending in .{extension}. Nothing was written",
            platform::shown_path(&given)
        ),
        Err(e) if ends_in_separator && e.kind() == io::ErrorKind::NotFound => {
            bail!(missing_folder(&given))
        }
        _ => {
            let (Some(name), Some(folder)) = (given.file_name(), given.parent()) else {
                bail!(
                    "{} is not a file name for the archive",
                    platform::shown_path(archive)
                );
            };
            (name.to_os_string(), folder)
        }
    };
    let folder = match fs::canonicalize(folder) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!(missing_folder(folder)),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading the folder for the archive, {}",
                    platform::shown_path(folder)
                )
            });
        }
    };
    let archive = folder.join(&name);
    let as_named = Path::new(&name);
    // A pack that removes its sources, started before names were checked,
    // has files only in that archive: it must still resume or restore.
    let matches = as_named
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension));
    if !(matches || extension == "zip" && removing_into(&archive)) {
        let what = match extension {
            "zip" => "a ZIP",
            "zst" => "a Zstandard",
            _ => "a 7z",
        };
        bail!(
            "pack writes {what} archive; name it {}.{extension}. Nothing was written",
            as_named.file_stem().unwrap_or(&name).to_string_lossy()
        );
    }
    // With items the archive can go in their folder, but in none of them.
    let packed: Vec<PathBuf> = match items {
        Some(items) => items.iter().map(|i| source.join(i)).collect(),
        None => vec![source.to_path_buf()],
    };
    // Also by what the paths open: on Linux a folder that ignores case or
    // Unicode form keeps the spelling typed in a canonical path.
    let above: Vec<_> = folder
        .ancestors()
        .filter_map(|a| journal::FolderId::of(a).ok())
        .collect();
    if packed.iter().any(|p| {
        folder.ancestors().any(|a| fsutil::same_path(a, p))
            || journal::FolderId::of(p).is_ok_and(|id| above.contains(&id))
    }) {
        bail!(
            "{} is inside the folder being packed. Put the archive somewhere else, such as next \
             to the folder. Nothing was written",
            platform::shown_path(&archive)
        );
    }
    Ok(archive)
}

/// Whether a pack that removes its sources left its journal or its
/// unfinished archive next to `archive`.
fn removing_into(archive: &Path) -> bool {
    [remove::JOURNAL_SUFFIX, remove::WORK_SUFFIX]
        .iter()
        .any(|suffix| {
            let mut p = archive.as_os_str().to_owned();
            p.push(suffix);
            fs::symlink_metadata(PathBuf::from(p)).is_ok()
        })
}

fn missing_folder(folder: &Path) -> String {
    format!(
        "the folder for the archive, {}, does not exist. Create it first, or choose a folder \
         that exists. Nothing was written",
        platform::shown_path(folder)
    )
}

struct Walk {
    /// The folder, canonical.
    source: PathBuf,
    /// The only items of it that are packed, if not all of it.
    items: Option<Vec<String>>,
    device: Option<u64>,
    entries: Vec<Entry>,
    outside: Vec<Outside>,
    /// Why each item that can't be packed can't, one line each.
    refused: Vec<String>,
    /// Set for a pack that removes its sources.
    checks: Option<Checks>,
    notes: Notes,
}

impl Walk {
    /// Fails with up to ten of the items that can't be packed, if any.
    fn refuse(&self, so: &str) -> Result<()> {
        let n = self.refused.len();
        if n == 0 {
            return Ok(());
        }
        let mut msg = format!(
            "{} cannot be packed, {so}:",
            if n == 1 {
                "one item in this folder".to_string()
            } else {
                format!("{n} items in this folder")
            }
        );
        for r in self.refused.iter().take(10) {
            msg.push_str("\n  ");
            msg.push_str(r);
        }
        if n > 10 {
            msg.push_str(&format!("\n  and {} more", n - 10));
        }
        bail!(msg);
    }

    /// Names in one folder that differ only in case come back as one file
    /// wherever names are folded, and extraction refuses them unless the
    /// folder is known to keep them apart. A pack that removes them has to
    /// be able to put them back here.
    fn case_clashes(&mut self, dir: &Path, rel: &[String], children: &[fs::DirEntry]) {
        if self.checks.is_none() {
            return;
        }
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut apart = None;
        for child in children {
            let Some(name) = child.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(other) = seen.insert(fsutil::fold_name(&name), name.clone()) else {
                continue;
            };
            if *apart.get_or_insert_with(|| crate::engine::keeps_case_apart(dir)) {
                self.notes.case += 1;
                continue;
            }
            let mut full = rel.to_vec();
            full.push(name);
            self.refused.push(format!(
                "{}: differs from '{other}' only in case, and extraction here would refuse two \
                 such names; rename one",
                full.join("/")
            ));
        }
    }

    /// Looks at what an item carries that the archive will not: a reason to
    /// refuse it, or with `--drop-metadata` something to count, so the
    /// person is told what goes before it is gone.
    fn check_lost(&mut self, path: &Path, meta: &fs::Metadata, drop: bool) -> Result<(), String> {
        match platform::lost_metadata(path, meta) {
            Ok(lost) if lost.is_empty() => Ok(()),
            Ok(lost) if drop => {
                for l in lost {
                    *self.notes.lost.entry(l.kind).or_default() += 1;
                }
                Ok(())
            }
            Ok(lost) => {
                let what: Vec<String> = lost.into_iter().map(|l| l.detail).collect();
                Err(format!(
                    "it has {}, which a ZIP made by pack does not hold; --drop-metadata packs \
                     it without",
                    what.join(", ")
                ))
            }
            Err(_) if drop => {
                *self
                    .notes
                    .lost
                    .entry("attributes that could not be read")
                    .or_default() += 1;
                Ok(())
            }
            Err(e) => Err(format!("its attributes cannot be read: {e}")),
        }
    }

    /// The folder being packed carries things of its own, and no entry of
    /// the archive stands for it: the same check as for what is inside it.
    fn own(&mut self, source: &Path, meta: &fs::Metadata) {
        let Some(checks) = &self.checks else {
            return;
        };
        let drop = checks.drop_metadata;
        if let Err(why) = self.check_lost(source, meta, drop) {
            self.refused.push(format!("the folder itself: {why}"));
        }
    }

    /// What only a pack that removes its sources refuses or notes about an
    /// item. Returns why the item is packed but kept, if it is.
    fn check_removable(
        &mut self,
        name: &str,
        path: &Path,
        meta: &fs::Metadata,
    ) -> Result<Option<&'static str>, String> {
        let Some(checks) = &self.checks else {
            return Ok(None);
        };
        if checks.committed.contains(name) {
            return Ok(None);
        }
        if platform::path_len(path) > platform::MAX_PATH_LEN {
            return Err("the path is longer than extraction can write back on this system".into());
        }
        let (drop_metadata, allow_sparse, keep_hard_links) = (
            checks.drop_metadata,
            checks.allow_sparse,
            checks.keep_hard_links,
        );
        self.check_lost(path, meta, drop_metadata)?;
        let ft = meta.file_type();
        if ft.is_symlink() && !platform::LINKS_COME_BACK {
            return Err(
                "a symbolic link, which extraction on this system writes back as a small text \
                 file; remove the link, or pack with --keep-source"
                    .into(),
            );
        }
        if !ft.is_file() {
            return Ok(None);
        }
        if platform::foreign_owner(meta) {
            self.notes.owners += 1;
        }
        if platform::zip_mode(meta) & 0o7000 != 0 {
            self.notes.special_bits += 1;
        }
        let size = meta.len();
        // Anything smaller than a megabyte can't make the way back not fit.
        if size >= 1 << 20
            && !allow_sparse
            && let Ok(on_disk) = platform::allocated_bytes(path)
            && size.saturating_sub(on_disk) > (size / 4).max(1 << 20)
        {
            return Err(format!(
                "it takes {} on disk but {} when extracted back (a sparse file, or one the \
                 file system compresses), so the way back may not fit; --allow-sparse packs it",
                crate::human(on_disk),
                crate::human(size)
            ));
        }
        match platform::names(path, meta) {
            Ok(n) if n <= 1 => Ok(None),
            Ok(_) if keep_hard_links => {
                self.notes.hard_links += 1;
                Ok(Some("it has another hard link"))
            }
            Ok(n) => Err(format!(
                "it has {n} hard links: removing this name would free nothing, and the names \
                 would come back as separate files. --keep-hard-links packs it and keeps it"
            )),
            Err(e) => Err(format!("its hard links cannot be counted: {e}")),
        }
    }

    /// Adds what `dir` holds, sorted by name, each folder before what is
    /// inside it. `rel` is the components from the source to `dir`.
    fn dir(&mut self, dir: &Path, rel: &mut Vec<String>) -> Result<()> {
        let mut children: Vec<fs::DirEntry> = fs::read_dir(dir)
            .with_context(|| format!("reading the folder {}", platform::shown_path(dir)))?
            .collect::<io::Result<_>>()
            .with_context(|| format!("reading the folder {}", platform::shown_path(dir)))?;
        children.sort_by_key(|c| c.file_name());
        self.case_clashes(dir, rel, &children);
        for child in children {
            let path = child.path();
            let Some(name) = child.file_name().to_str().map(str::to_owned) else {
                self.refused.push(format!(
                    "{}: the name is not valid Unicode, which ZIP cannot hold",
                    platform::shown_path(&path)
                ));
                continue;
            };
            rel.push(name);
            let result = self.item(&path, rel);
            rel.pop();
            result?;
        }
        Ok(())
    }

    fn item(&mut self, path: &Path, rel: &mut Vec<String>) -> Result<()> {
        let name = rel.join("/");
        let last = rel.last().map(String::as_str).unwrap_or_default();
        if let Some(why) = reserved(&last.to_lowercase()).or_else(|| unreadable_name(last)) {
            self.refused.push(format!("{name}: {why}"));
            return Ok(());
        }
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("reading {}", platform::shown_path(path)))?;
        if let Some(why) = platform::special_file(path, &meta) {
            self.refused.push(format!("{name}: {why}"));
            return Ok(());
        }
        let keep = match self.check_removable(&name, path, &meta) {
            Ok(keep) => keep,
            Err(why) => {
                self.refused.push(format!("{name}: {why}"));
                return Ok(());
            }
        };
        let id = match &self.checks {
            Some(_) => Some(
                platform::meta_identity(path, &meta)
                    .with_context(|| format!("reading {}", platform::shown_path(path)))?,
            ),
            // Keep-source packing also needs the identity: size and mtime
            // alone miss same-size rewrites that preserve the timestamp.
            None if meta.is_file() => platform::meta_identity(path, &meta).ok(),
            None => None,
        };
        let mtime = meta.modified().ok();
        let mode = platform::zip_mode(&meta);
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(path)
                .with_context(|| format!("reading the link {}", platform::shown_path(path)))?;
            let Some(text) = platform::zip_link_target(&target) else {
                self.refused.push(format!(
                    "{name}: the link's target is not valid Unicode, which ZIP cannot hold"
                ));
                return Ok(());
            };
            if !inside(
                &self.source,
                self.items.as_deref(),
                &rel[..rel.len() - 1],
                &target,
            ) {
                self.outside.push(Outside {
                    name: name.clone(),
                    target,
                });
            }
            self.entries.push(Entry {
                name,
                path: path.to_owned(),
                kind: Kind::Link(text),
                mode,
                mtime,
                id,
                keep,
            });
        } else if ft.is_dir() {
            if self.device.is_some() && platform::device(&meta) != self.device {
                self.refused.push(format!(
                    "{name}: another drive is mounted here, and pack does not cross into it"
                ));
                return Ok(());
            }
            self.entries.push(Entry {
                name,
                path: path.to_owned(),
                kind: Kind::Dir,
                mode,
                mtime,
                id,
                keep,
            });
            self.dir(path, rel)?;
        } else if ft.is_file() {
            self.entries.push(Entry {
                name,
                path: path.to_owned(),
                kind: Kind::File(meta.len()),
                mode,
                mtime,
                id,
                keep,
            });
        } else {
            self.refused.push(format!(
                "{name}: not a file, folder or link (a device, pipe or socket)"
            ));
        }
        Ok(())
    }
}

/// Why a name can't go into an archive HatchZip has to extract in place:
/// extraction refuses names it gives its own files.
fn reserved(lower: &str) -> Option<String> {
    #[cfg(debug_assertions)]
    if lower.ends_with(inplace::WORK_SUFFIX) || lower.ends_with(inplace::PART_SUFFIX) {
        return Some("HatchZip's in-place lab gives this name to a file it is writing".into());
    }
    if lower.ends_with(crate::engine::PART_SUFFIX)
        || lower.ends_with(TEMP_SUFFIX)
        || lower.ends_with(remove::WORK_SUFFIX)
        || lower.ends_with(crate::convert::WORK_SUFFIX)
    {
        return Some(
            "HatchZip gives this name to a file while it writes it; finish or remove the run \
             that is writing it"
                .into(),
        );
    }
    if let Some(s) = crate::engine::PROGRESS_SUFFIXES
        .iter()
        .find(|s| lower.ends_with(*s))
    {
        return Some(format!(
            "names ending in {s} are HatchZip progress files, which an extraction would refuse; \
             finish or discard the extraction they belong to"
        ));
    }
    if lower == crate::replace::FOLDER {
        return Some(format!(
            "{} holds files an extraction with --replace moved aside; finish or restore that \
             extraction first",
            crate::replace::FOLDER
        ));
    }
    None
}

/// Why pack would refuse an item with `name` as one component of its path,
/// for `convert`, which checks an archive's names before it extracts them.
pub(crate) fn name_refusal(name: &str) -> Option<String> {
    reserved(&name.to_lowercase()).or_else(|| unreadable_name(name))
}

/// Why a name that is fine on this system would not come back under the
/// same name. HatchZip's reader, like the zip crate and Windows tools,
/// takes `\` for a folder separator and a `:` for a drive, so `a\b.txt`
/// would come back as a folder, `..\x` would be refused as a way out of
/// the destination, and `x:y.txt` would lose its start. On macOS a `/` in a
/// Finder name is a `:` on disk. Names this system cannot create are
/// refused too, as extraction would refuse them here.
fn unreadable_name(name: &str) -> Option<String> {
    if name.contains('\\') {
        return Some(
            "the name holds a backslash, which ZIP readers take for a folder separator; \
             rename it"
                .into(),
        );
    }
    if name.contains(':') {
        return Some(
            "the name holds a colon (a slash in the Finder), which ZIP readers take for a \
             drive; rename it"
                .into(),
        );
    }
    platform::name_problem(name).map(|why| format!("extraction would refuse the name: {why}"))
}

/// Whether a link in the folder `parent` (components below `source`, the
/// canonical folder) pointing at `target` stays inside the folder, judged
/// by its text alone. An absolute target counts as inside when it names a
/// path under the folder. With `items` only what is in one of them counts,
/// since the archive holds nothing else of the folder.
fn inside(source: &Path, items: Option<&[String]>, parent: &[String], target: &Path) -> bool {
    let packed = |first: Option<&std::ffi::OsStr>| {
        items.is_none_or(|items| first.is_some_and(|f| items.iter().any(|i| f == i.as_str())))
    };
    if target.as_os_str().is_empty() {
        return false;
    }
    if target.has_root() {
        let mut path = PathBuf::new();
        for c in target.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    path.pop();
                }
                c => path.push(c),
            }
        }
        return path != source
            && path
                .strip_prefix(source)
                .is_ok_and(|rel| packed(rel.iter().next()));
    }
    let mut path: Vec<&std::ffi::OsStr> = parent.iter().map(AsRef::as_ref).collect();
    for c in target.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if path.pop().is_none() {
                    return false;
                }
            }
            Component::Normal(name) => path.push(name),
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    packed(path.first().copied())
}

/// Test knobs, read only by debug builds: every ZIP64 field written whether
/// needed or not, and a crash after a number of entries.
fn knob(name: &str) -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(name).ok()
    } else {
        None
    }
}

/// What a finished pack that keeps its sources wrote and left out.
#[derive(Debug)]
pub struct Report {
    pub size: u64,
    pub left: Vec<(String, String)>,
}

/// Writes the archive the plan describes: under [`Plan::temp`], then
/// flushed, read back and renamed to [`Plan::archive`], every file
/// encrypted with `password` for a plan made to be encrypted. `read` hears
/// how many bytes of the files each read took. On any failure the
/// temporary file is removed; the source folder is never changed. For ZIP,
/// the report lists files skipped because they changed or could not be read.
pub fn pack(
    plan: &Plan,
    format: impl Into<Format>,
    password: Option<&Password>,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<Report> {
    if format.into() != plan.format {
        bail!("the archive format changed after planning. Nothing was written");
    }
    if password.is_some() != plan.encrypted {
        bail!("the plan and the password disagree on whether to encrypt. Nothing was written");
    }
    if plan.leftover {
        remove_leftover(&plan.temp, plan.format)?;
    }
    // The lock is held from here until the archive has its name: a second
    // run on the same output finds this file locked and leaves it alone.
    let file = platform::create_new_no_follow(&plan.temp)
        .with_context(|| format!("creating {}", platform::shown_path(&plan.temp)))?;
    // Two runs writing one archive would remove each other's file.
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            bail!(
                "another HatchZip run is writing {}",
                platform::shown_path(&plan.temp)
            )
        }
        Err(fs::TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", platform::shown_path(&plan.temp)));
        }
    }
    let (file, report) = match write(plan, file, password, stop, read) {
        Ok(written) => written,
        Err(e) => {
            let _ = fs::remove_file(&plan.temp);
            return Err(explain(e, plan.format));
        }
    };
    // The name was free when the plan was made; something may have taken
    // it since, and this rename never replaces it.
    match platform::rename_no_replace(&plan.temp, &plan.archive) {
        Ok(()) => {}
        Err(e) => {
            let _ = fs::remove_file(&plan.temp);
            if e.kind() == io::ErrorKind::AlreadyExists {
                bail!(
                    "{} appeared while the archive was written, and pack never overwrites a \
                     file. Nothing was kept",
                    platform::shown_path(&plan.archive)
                );
            }
            return Err(e).with_context(|| {
                format!(
                    "renaming {} to {}. Nothing was kept",
                    platform::shown_path(&plan.temp),
                    platform::shown_path(&plan.archive)
                )
            });
        }
    }
    fsutil::sync_dir(plan.archive.parent().unwrap_or(Path::new(".")))?;
    drop(file);
    Ok(report)
}

/// [`left_by_pack`] for a file no lock is held on yet. A run still writing
/// it holds a lock, which Windows enforces on reads: such a file is pack's,
/// and [`pack`] then says another run is writing it.
fn left_by_another_pack(temp: &Path, format: Format) -> Result<bool> {
    let f = platform::open_read_no_follow(temp)
        .with_context(|| format!("opening {}", platform::shown_path(temp)))?;
    match left_by_pack(&f, temp, format) {
        Err(e) if e.downcast_ref().is_some_and(platform::is_locked) => Ok(true),
        r => r,
    }
}

/// Every file pack writes starts with its signature, unless the run
/// stopped before the first one reached the disk. Read through `f`, from
/// its start: a second handle can't read a file this process has locked
/// on Windows.
fn left_by_pack(mut f: &fs::File, temp: &Path, format: Format) -> Result<bool> {
    let mut buf = [0; 6];
    let start = &mut buf[..format.signature().len()];
    let mut n = 0;
    while n < start.len() {
        match io::Read::read(&mut f, &mut start[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", platform::shown_path(temp)));
            }
        }
    }
    Ok(n == 0 || (n == start.len() && start == format.signature()))
}

fn not_ours(temp: &Path) -> String {
    format!(
        "{} already exists and is not an archive HatchZip was writing. Move it away and run the \
         command again. Nothing was written",
        platform::shown_path(temp)
    )
}

/// A temporary archive a run that stopped left behind, removed unless a run
/// still has it open.
fn remove_leftover(temp: &Path, format: Format) -> Result<()> {
    // Held until the file is gone, so no run that starts writing in the
    // meantime has its file removed.
    let lock = match platform::open_existing_no_follow(temp) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("opening {}", platform::shown_path(temp)));
        }
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            bail!(
                "another HatchZip run is writing {}",
                platform::shown_path(temp)
            )
        }
        Err(fs::TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking {}", platform::shown_path(temp)));
        }
    }
    // It may have changed since the plan looked.
    if !left_by_pack(&lock, temp, format)? {
        bail!(not_ours(temp));
    }
    let removed = match fs::remove_file(temp) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", platform::shown_path(temp))),
    };
    drop(lock);
    removed
}

fn check_source_meta(
    e: &Entry,
    id: Option<platform::Identity>,
    src: &fs::File,
    size: u64,
    when: &str,
) -> Result<(), String> {
    let m = src
        .metadata()
        .map_err(|err| format!("checking the file: {err}"))?;
    if m.len() != size || m.modified().ok() != e.mtime {
        return Err(format!("it changed {when}"));
    }
    if let Some(listed) = id {
        let now = platform::file_identity(src)
            .map_err(|err| format!("checking the file's identity: {err}"))?;
        if now != listed {
            return Err(format!("it changed {when}"));
        }
    }
    Ok(())
}

fn write(
    plan: &Plan,
    file: fs::File,
    password: Option<&Password>,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<(fs::File, Report)> {
    let mut left = Vec::new();
    let file = match plan.format {
        Format::Zstd => zst::write(plan, file, stop, read)?,
        Format::Zip(method) => write_zip(plan, file, method, password, stop, read, &mut left)?,
        Format::SevenZ => {
            let file = sevenz::write(plan, file, password, stop, read)?;
            file.sync_all().context("flushing the archive to disk")?;
            sevenz::verify(&file, plan, password, stop)
                .context("the 7z archive written does not read back")?;
            file
        }
    };
    let size = file.metadata()?.len();
    Ok((file, Report { size, left }))
}

/// Aborts before entry `n` is written, when the test suite asks for it.
fn crash_before(n: usize) {
    if knob("HATCHZIP_PACK_CRASH_AFTER").is_some_and(|v| v.parse() == Ok(n)) {
        std::process::abort();
    }
}

/// The files of a pack that keeps its sources: one that changed or can't be
/// read is skipped and listed.
struct Keep<'a> {
    source: &'a Path,
    left: &'a mut Vec<(String, String)>,
    /// The entries written, as the index has to list them.
    written: Vec<(String, ArchiveKind)>,
}

impl files::Files for Keep<'_> {
    fn begins(&mut self, n: usize) {
        crash_before(n);
    }

    fn open(&mut self, e: &Entry) -> Result<files::Opened, String> {
        remove::touch("listed", self.source, Some(&e.name));
        let src = platform::open_read_no_follow(&e.path)
            .map_err(|err| format!("it could not be opened: {err}"))?;
        check_source_meta(e, e.id, &src, e.size(), "since the folder was listed")?;
        let id = e.id.map(|id| platform::settled_identity(&src, id));
        Ok(files::Opened { src, id })
    }

    fn unchanged(&mut self, e: &Entry, file: &files::Opened) -> Result<(), String> {
        check_source_meta(e, file.id, &file.src, e.size(), "while it was read")
    }

    fn add_other(&mut self, w: &mut Writer, e: &Entry) -> Result<()> {
        let meta = Meta {
            name: &e.name,
            mode: e.mode,
            mtime: e.mtime,
        };
        let kind = match &e.kind {
            Kind::Link(target) => {
                w.add_link(&meta, target)?;
                ArchiveKind::Symlink
            }
            _ => {
                w.add_dir(&Meta {
                    name: &format!("{}/", e.name),
                    ..meta
                })?;
                ArchiveKind::Dir
            }
        };
        self.written.push((e.name.clone(), kind));
        Ok(())
    }

    fn added(&mut self, _: &mut Writer, e: &Entry, how: files::How) -> Result<()> {
        match how {
            Ok(_) => self.written.push((e.name.clone(), ArchiveKind::File)),
            Err(why) => self.left.push((e.name.clone(), why)),
        }
        Ok(())
    }
}

fn write_zip(
    plan: &Plan,
    file: fs::File,
    method: Method,
    password: Option<&Password>,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
    left: &mut Vec<(String, String)>,
) -> Result<fs::File> {
    let mut w = Writer::new(file, knob("HATCHZIP_PACK_ZIP64").is_some());
    w.protect(password.cloned());
    let mut keep = Keep {
        source: &plan.source,
        left,
        written: Vec::with_capacity(plan.entries.len()),
    };
    files::add(&mut w, &plan.entries, method, &mut keep, stop, read)?;
    let expected: Vec<(&str, ArchiveKind)> = keep
        .written
        .iter()
        .map(|(name, kind)| (name.as_str(), kind.clone()))
        .collect();
    let file = w.finish().context("writing the archive's index")?;
    file.sync_all().context("flushing the archive to disk")?;
    verify_index(&file, &expected)?;
    Ok(file)
}

/// Reads the index back through the zip crate, a reader that is not this
/// writer, and checks it lists every entry under its name. Then reads it
/// as extraction would and checks each entry comes back at the path and
/// as the kind it was packed from. Expected names omit a folder's trailing
/// slash and appear in the order they were written.
fn verify_index(file: &fs::File, expected: &[(&str, ArchiveKind)]) -> Result<()> {
    let bad = |e: anyhow::Error| anyhow!("the archive written does not read back: {e:#}");
    let mut zip = zip::ZipArchive::new(file).map_err(|e| bad(e.into()))?;
    if zip.len() != expected.len() {
        return Err(bad(anyhow!(
            "{} entries written, {} read",
            expected.len(),
            zip.len()
        )));
    }
    for (i, (name, kind)) in expected.iter().enumerate() {
        let got = zip.by_index_raw(i).map_err(|e| bad(e.into()))?;
        let want = match kind {
            ArchiveKind::Dir => format!("{name}/"),
            _ => name.to_string(),
        };
        let name = got.name().map_err(|e| bad(e.into()))?;
        if name != want {
            return Err(bad(anyhow!("entry {i} reads as '{name}', not '{want}'")));
        }
    }
    drop(zip);

    let units = crate::archive::read_back_zip(|| file).map_err(bad)?;
    for ((name, kind), unit) in expected.iter().zip(&units) {
        let path: PathBuf = name.split('/').collect();
        match unit.items.as_slice() {
            [item] if item.path == path && item.kind == *kind => {}
            [item] => {
                let what = match &item.kind {
                    ArchiveKind::File => "a file".to_owned(),
                    ArchiveKind::Dir => "a folder".to_owned(),
                    ArchiveKind::Symlink => "a symbolic link".to_owned(),
                    ArchiveKind::HardLink(to) => format!("a hard link to '{}'", to.display()),
                };
                return Err(bad(anyhow!(
                    "'{name}' would be extracted as {what} at '{}'",
                    item.path.display()
                )));
            }
            _ => return Err(bad(anyhow!("'{name}' does not read as one entry"))),
        }
    }
    Ok(())
}

/// Says what went wrong in terms of what to do next.
fn explain(e: anyhow::Error, format: Format) -> anyhow::Error {
    let io = e.chain().find_map(|c| c.downcast_ref::<io::Error>());
    if io.is_some_and(|io| io.get_ref().is_some_and(|i| i.is::<Stopped>())) || e.is::<Stopped>() {
        return Stopped.into();
    }
    let source = if format == Format::Zstd {
        "file"
    } else {
        "folder"
    };
    if io.is_some_and(|io| io.kind() == io::ErrorKind::StorageFull) {
        return NoSpace(e.context(format!(
            "the disk is full. The partial archive was removed and the {source} is unchanged; free \
             up space and run the command again"
        )))
        .into();
    }
    e.context(format!(
        "the partial archive was removed and the {source} is unchanged"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn links_inside_the_folder_are_told_from_links_out_of_it() {
        let src = std::env::temp_dir().join("site");
        let inside =
            |parent: &[String], target: &str| inside(&src, None, parent, Path::new(target));
        assert!(inside(&[], "a"));
        assert!(inside(&parts(&["d"]), "../a"));
        assert!(inside(&parts(&["d", "e"]), "./../../x/y"));
        assert!(!inside(&[], "../a"));
        assert!(!inside(&parts(&["d"]), "../../a"));
        assert!(!inside(&parts(&["d"]), "a/../../.."));
        assert!(!inside(&[], "/etc/passwd"));
        assert!(!inside(&[], ""));
        let under = src.join("index.html");
        assert!(inside(&[], under.to_str().unwrap()));
        let back_out = src.join("d/../../elsewhere");
        assert!(!inside(&[], back_out.to_str().unwrap()));
        assert!(!inside(&[], src.to_str().unwrap()));
    }

    /// Pack walks the canonical folder, which on Windows starts with
    /// `\\?\`. A folder that can't be read is named the way the user wrote
    /// it.
    #[test]
    fn a_folder_that_cannot_be_read_is_named_without_the_verbatim_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let source = fs::canonicalize(tmp.path()).unwrap();
        let gone = source.join("gone");
        let mut walk = Walk {
            source: source.clone(),
            items: None,
            device: None,
            entries: Vec::new(),
            outside: Vec::new(),
            refused: Vec::new(),
            checks: None,
            notes: Notes::default(),
        };
        let err = walk.dir(&gone, &mut Vec::new()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains(r"\\?\"), "{msg}");
        assert!(msg.contains(&platform::shown_path(&gone)), "{msg}");
    }

    /// A temporary place with a folder `site` to pack, canonical.
    fn place() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let source = root.join("site");
        fs::create_dir(&source).unwrap();
        (tmp, root, source)
    }

    const SIBLING: &[u8] = b"unchanged sibling";

    fn check_archive(plan: &Plan, password: Option<&Password>, files: &[(&str, &[u8])]) {
        use std::io::Read;
        assert!(!plan.temp.exists());
        let mut zip = zip::ZipArchive::new(fs::File::open(&plan.archive).unwrap()).unwrap();
        assert_eq!(zip.len(), files.len());
        for (name, expected) in files {
            let mut file = match password {
                Some(password) => zip.by_name_decrypt(name, password.as_bytes()).unwrap(),
                None => zip.by_name(name).unwrap(),
            };
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(&bytes, expected);
        }
    }

    fn keep_source_change(change: impl Fn(&Path)) {
        for method in [Method::Store, Method::Deflate(6)] {
            for encrypted in [false, true] {
                let (_tmp, root, source) = place();
                let path = source.join("data");
                fs::write(&path, b"original").unwrap();
                fs::write(source.join("sibling"), SIBLING).unwrap();
                let plan = plan(&source, &root.join("site.zip"), method, encrypted).unwrap();
                change(&path);
                let bytes = fs::read(&path).unwrap();
                let mtime = fs::metadata(&path).unwrap().modified().unwrap();
                let password = encrypted.then(|| Password::new("test password").unwrap());
                let mut read = 0;
                let report = pack(
                    &plan,
                    method,
                    password.as_ref(),
                    &AtomicBool::new(false),
                    &mut |n| read += n,
                )
                .unwrap();
                assert_eq!(read, SIBLING.len() as u64);
                assert_eq!(
                    report.left,
                    [(
                        "data".into(),
                        "it changed since the folder was listed".into()
                    )]
                );
                check_archive(&plan, password.as_ref(), &[("sibling", SIBLING)]);
                assert_eq!(fs::read(&path).unwrap(), bytes);
                assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
            }
        }
    }

    #[test]
    fn keep_source_skips_growth() {
        keep_source_change(|p| fs::write(p, b"original plus more").unwrap());
    }

    #[test]
    fn keep_source_skips_shrinkage() {
        keep_source_change(|p| fs::write(p, b"less").unwrap());
    }

    fn set_old_mtime(path: &Path) {
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    fn overwrite(path: &Path) {
        fs::write(path, b"modified").unwrap();
        set_old_mtime(path);
    }

    fn overwrite_preserving_mtime(path: &Path) {
        let mtime = fs::metadata(path).unwrap().modified().unwrap();
        fs::write(path, b"modified").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    #[test]
    fn keep_source_skips_a_same_size_edit() {
        keep_source_change(overwrite);
    }

    #[test]
    fn keep_source_skips_a_same_size_edit_that_preserves_mtime() {
        keep_source_change(overwrite_preserving_mtime);
    }

    #[test]
    fn keep_source_skips_a_replacement() {
        keep_source_change(|p| {
            let old = p.with_extension("old");
            fs::rename(p, &old).unwrap();
            fs::copy(old, p).unwrap();
            set_old_mtime(p);
        });
    }

    #[test]
    fn keep_source_skips_a_folder_in_place_of_a_file() {
        let (_tmp, root, source) = place();
        let path = source.join("data");
        fs::write(&path, b"original").unwrap();
        fs::write(source.join("sibling"), SIBLING).unwrap();
        let plan = plan(&source, &root.join("site.zip"), Method::Store, false).unwrap();
        fs::rename(&path, root.join("original")).unwrap();
        fs::create_dir(&path).unwrap();
        let report = pack(
            &plan,
            Method::Store,
            None,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        let [(name, why)] = report.left.as_slice() else {
            panic!("{report:?}");
        };
        assert_eq!(name, "data");
        assert!(why.starts_with("it could not be opened: "), "{why}");
        assert!(path.is_dir());
        assert_eq!(fs::read(root.join("original")).unwrap(), b"original");
        check_archive(&plan, None, &[("sibling", SIBLING)]);
    }

    fn change_during_read(change: impl FnOnce(&Path), bytes: &[u8], sibling: bool) {
        let (_tmp, root, source) = place();
        let path = source.join("data");
        fs::write(&path, b"original").unwrap();
        if sibling {
            fs::write(source.join("sibling"), SIBLING).unwrap();
        }
        let plan = plan(&source, &root.join("site.zip"), Method::Store, false).unwrap();
        let mut change = Some(change);
        let mut mtime = None;
        let mut read = 0;
        let report = pack(
            &plan,
            Method::Store,
            None,
            &AtomicBool::new(false),
            &mut |n| {
                read += n;
                if let Some(change) = change.take() {
                    change(&path);
                    mtime = Some(fs::metadata(&path).unwrap().modified().unwrap());
                }
            },
        )
        .unwrap();
        assert_eq!(
            report.left,
            [("data".into(), "it changed while it was read".into())]
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::metadata(&path).unwrap().modified().ok(), mtime);
        assert_eq!(
            read,
            (bytes.len() + if sibling { SIBLING.len() } else { 0 }) as u64
        );
        if sibling {
            check_archive(&plan, None, &[("sibling", SIBLING)]);
        } else {
            check_archive(&plan, None, &[]);
            assert_eq!(
                fs::read(&plan.archive).unwrap(),
                b"PK\x05\x06"
                    .iter()
                    .copied()
                    .chain([0; 18])
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn keep_source_checks_the_file_after_reading() {
        change_during_read(overwrite, b"modified", true);
    }

    #[test]
    fn keep_source_checks_the_file_after_reading_when_mtime_is_preserved() {
        change_during_read(overwrite_preserving_mtime, b"modified", true);
    }

    #[test]
    fn keep_source_rewinds_when_the_writer_reads_extra_bytes() {
        use std::io::Write;
        change_during_read(
            |p| {
                fs::OpenOptions::new()
                    .append(true)
                    .open(p)
                    .unwrap()
                    .write_all(b" plus more")
                    .unwrap();
            },
            b"original plus more",
            true,
        );
    }

    #[test]
    fn keep_source_writes_an_empty_zip_if_all_files_are_skipped() {
        change_during_read(overwrite, b"modified", false);
    }

    #[test]
    fn zst_does_not_publish_a_stopped_or_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("dump");
        let archive = tmp.path().join("dump.zst");
        fs::write(&source, b"original").unwrap();
        let plan = plan(&source, &archive, Format::Zstd, false).unwrap();
        let stop = AtomicBool::new(false);
        let result = pack(&plan, Format::Zstd, None, &stop, &mut |_| {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        assert!(result.is_err_and(|e| e.is::<Stopped>()));
        assert!(!archive.exists() && !plan.temp.exists());
        assert_eq!(fs::read(&source).unwrap(), b"original");

        let result = pack(
            &plan,
            Format::Zstd,
            None,
            &AtomicBool::new(false),
            &mut |_| {
                fs::write(&source, b"changed while reading").unwrap();
            },
        );
        assert!(result.is_err_and(|e| format!("{e:#}").contains("it changed while it was read")));
        assert!(!archive.exists() && !plan.temp.exists());
        assert_eq!(fs::read(&source).unwrap(), b"changed while reading");

        let result = pack(
            &plan,
            Format::Zstd,
            None,
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(result.is_err_and(|e| format!("{e:#}").contains("it changed since planning")));
        assert!(!archive.exists() && !plan.temp.exists());
        assert_eq!(fs::read(&source).unwrap(), b"changed while reading");
    }

    #[test]
    fn keep_source_packs_an_unchanged_file() {
        for method in [Method::Store, Method::Deflate(6)] {
            for encrypted in [false, true] {
                let (_tmp, root, source) = place();
                let path = source.join("data");
                let data = b"unchanged".repeat(100);
                fs::write(&path, &data).unwrap();
                let plan = plan(&source, &root.join("site.zip"), method, encrypted).unwrap();
                let password = encrypted.then(|| Password::new("test password").unwrap());
                let report = pack(
                    &plan,
                    method,
                    password.as_ref(),
                    &AtomicBool::new(false),
                    &mut |_| {},
                )
                .unwrap();
                assert!(report.left.is_empty());
                check_archive(&plan, password.as_ref(), &[("data", &data)]);
                assert_eq!(fs::read(path).unwrap(), data);
            }
        }
    }

    fn with_separator(p: &Path) -> PathBuf {
        let mut s = p.as_os_str().to_owned();
        s.push(std::path::MAIN_SEPARATOR_STR);
        PathBuf::from(s)
    }

    #[test]
    fn an_existing_folder_takes_the_archive_under_the_source_name() {
        let (_tmp, root, source) = place();
        let out = root.join("out");
        fs::create_dir(&out).unwrap();
        let want = out.join("site.zip");
        assert_eq!(archive_path(&out, &source, None, "zip").unwrap(), want);
        assert_eq!(
            archive_path(&with_separator(&out), &source, None, "zip").unwrap(),
            want
        );
        fs::write(&want, b"").unwrap();
        let err = format!(
            "{:#}",
            archive_path(&out, &source, None, "zip").unwrap_err()
        );
        assert!(err.contains("already exists"), "{err}");
    }

    #[test]
    fn a_missing_folder_given_with_a_separator_is_refused() {
        let (_tmp, root, source) = place();
        let missing = root.join("site2");
        let err = format!(
            "{:#}",
            archive_path(&with_separator(&missing), &source, None, "zip").unwrap_err()
        );
        assert!(err.contains("does not exist. Create it first"), "{err}");
        assert!(!missing.exists());
    }

    #[test]
    fn a_file_given_with_a_separator_is_refused() {
        let (_tmp, root, source) = place();
        let file = root.join("note");
        fs::write(&file, b"x").unwrap();
        let err = format!(
            "{:#}",
            archive_path(&with_separator(&file), &source, None, "zip").unwrap_err()
        );
        assert!(err.contains("is a file, not a folder"), "{err}");
    }

    #[test]
    fn zip_packing_requires_a_zip_name() {
        let (_tmp, root, source) = place();
        for (name, stem) in [("out.7z", "out"), ("out.tar.gz", "out.tar"), ("out", "out")] {
            let err = format!(
                "{:#}",
                archive_path(&root.join(name), &source, None, "zip").unwrap_err()
            );
            assert!(
                err.contains(&format!("pack writes a ZIP archive; name it {stem}.zip")),
                "{name}: {err}"
            );
            assert!(!root.join(name).exists());
        }
        for name in ["out.zip", "OUT.ZIP", "out.Zip"] {
            assert_eq!(
                archive_path(&root.join(name), &source, None, "zip").unwrap(),
                root.join(name)
            );
        }
    }

    /// A pack that removes its sources into `out.7z`, started on a build
    /// that took any name, has files only in that archive. Its journal or
    /// unfinished archive lets the name through, so the resume or restore
    /// is reached.
    #[test]
    fn a_pack_that_removes_its_sources_under_another_name_still_resumes() {
        for suffix in [remove::JOURNAL_SUFFIX, remove::WORK_SUFFIX] {
            let (_tmp, root, source) = place();
            fs::write(source.join("a.txt"), b"a").unwrap();
            let archive = root.join("out.7z");
            let mut left = archive.as_os_str().to_owned();
            left.push(suffix);
            fs::write(PathBuf::from(left), b"left by an interrupted run").unwrap();
            assert_eq!(
                archive_place(&archive, &source, None, "zip").unwrap(),
                archive
            );
            let opts = remove::Options {
                encrypt: false,
                method: Method::Store,
                keep_free: 0,
                keep_hard_links: false,
                drop_metadata: false,
                allow_sparse: false,
            };
            // The planted file is not a journal this computer recorded, so
            // the plan is refused for that, not for the name.
            let err = match remove::plan(&source, &archive, &opts) {
                Ok(_) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            assert!(
                !err.contains("pack writes a ZIP archive"),
                "{suffix}: {err}"
            );
            // A pack that keeps its sources is told about the unfinished one.
            let err = match plan(&source, &archive, Method::Store, false) {
                Ok(_) => panic!("{suffix}: planned over an unfinished pack"),
                Err(e) => format!("{e:#}"),
            };
            assert!(err.contains("is not complete"), "{suffix}: {err}");
        }
    }

    #[test]
    fn a_missing_parent_folder_says_to_create_it() {
        let (_tmp, root, source) = place();
        let err = format!(
            "{:#}",
            archive_path(&root.join("nodir").join("x.zip"), &source, None, "zip").unwrap_err()
        );
        assert!(err.contains("does not exist. Create it first"), "{err}");
        assert!(!err.contains("os error"), "{err}");
        assert_eq!(err.matches("does not exist").count(), 1, "{err}");
    }

    #[test]
    fn the_source_folder_as_output_is_refused_as_inside_it() {
        let (_tmp, _root, source) = place();
        let err = format!(
            "{:#}",
            archive_path(&source, &source, None, "zip").unwrap_err()
        );
        assert!(err.contains("inside the folder being packed"), "{err}");
    }

    #[test]
    fn names_that_would_come_back_different_are_refused() {
        for name in ["..\\evil.txt", "a\\b.txt", "x:y.txt", "c:z.txt"] {
            assert!(unreadable_name(name).is_some(), "{name}");
        }
        assert!(unreadable_name("plain name.txt").is_none());
    }

    #[test]
    fn names_extraction_refuses_are_refused() {
        assert!(reserved("a.zip.hatchzip").is_some());
        assert!(reserved("a.zip.hatchzip-pack").is_some());
        assert!(reserved("x.hatchzip-part").is_some());
        assert!(reserved("x.zip.hatchzip-pack-part").is_some());
        assert!(reserved("x.zip.hatchzip-packing").is_some());
        assert!(reserved(".hatchzip-replaced").is_some());
        assert!(reserved("hatchzip.txt").is_none());
    }

    /// With items, a link to something else in their folder points out of
    /// what the archive holds.
    #[test]
    fn a_link_to_an_item_that_is_not_packed_points_outside() {
        let src = std::env::temp_dir().join("folder");
        let items = parts(&["a", "b"]);
        let inside = |parent: &[String], target: &Path| inside(&src, Some(&items), parent, target);
        assert!(inside(&parts(&["a"]), Path::new("../b/x")));
        assert!(inside(&parts(&["a"]), Path::new("x")));
        assert!(inside(&[], Path::new("b")));
        assert!(inside(&[], &src.join("b").join("x")));
        assert!(!inside(&parts(&["a"]), Path::new("../c")));
        assert!(!inside(&parts(&["a"]), Path::new("..")));
        assert!(!inside(&[], Path::new("c/../../b")));
        assert!(!inside(&[], Path::new("c")));
        assert!(!inside(&[], &src.join("c")));
        assert!(!inside(&[], &src));
    }

    /// A link to a system folder is refused as an item, by what it leads to:
    /// /etc on macOS and /bin on many Linux systems are such links.
    #[cfg(unix)]
    #[test]
    fn an_item_that_links_to_a_system_folder_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(root.join("a")).unwrap();
        std::os::unix::fs::symlink("a", root.join("plain")).unwrap();
        std::os::unix::fs::symlink("gone", root.join("dangling")).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("system")).unwrap();
        check_items(&root, &parts(&["a", "plain", "dangling"])).unwrap();
        let e = check_items(&root, &parts(&["a", "system"])).unwrap_err();
        assert!(format!("{e:#}").contains("system folder"), "{e:#}");
    }

    /// Items are checked one by one as a folder packed whole is, so the
    /// folder they are in is not: a system folder given as an item is
    /// refused, and so are names that are not one item of the folder.
    #[test]
    fn items_are_each_checked_as_a_folder_is() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        std::fs::write(tmp.path().join("b.txt"), b"b").unwrap();
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        check_items(tmp.path(), &names(&["a", "b.txt"])).unwrap();
        for bad in [&[][..], &["a", "a"], &["."], &[".."], &["a/b"], &[""]] {
            assert!(
                check_items(tmp.path(), &names(bad)).is_err(),
                "{bad:?} was taken"
            );
        }
        let system = platform::system_folders()
            .into_iter()
            .filter_map(|f| fs::canonicalize(f).ok())
            .find(|f| f.parent().is_some() && f.file_name().is_some());
        if let Some(system) = system {
            let name = system.file_name().unwrap().to_string_lossy().into_owned();
            let e = check_items(system.parent().unwrap(), &[name]).unwrap_err();
            assert!(format!("{e:#}").contains("system folder"), "{e:#}");
        }
    }
}
