//! Packing a folder that is larger than the free space, by removing each
//! file once it is safely in the archive.
//!
//! This removes the person's own files, so the order is everything:
//!
//! 1. A batch of files is compressed into the archive, after its last
//!    committed byte. A file that is not what it was when the folder was
//!    walked, or that changes while it is read, is left out and left alone.
//! 2. The archive is flushed to disk.
//! 3. Every entry of the batch is read back from the archive, decoded, and
//!    compared byte for byte with its source, read again.
//! 4. The journal is saved with the batch's entries and the archive's new
//!    committed length.
//! 5. Only then is each source removed, if it is still the file that was
//!    compared.
//!
//! So at any crash a file is in the folder unchanged, or in the archive
//! below the journal's committed length, or both. A resume cuts the archive
//! back to that length, compares every committed entry whose source is
//! still there with the archive byte for byte before removing it, and goes
//! on. [`restore`] instead finishes the archive as it is and extracts it
//! back into the folder.
//!
//! With a password, step 3 decrypts each entry with it and checks its
//! authentication code before comparing, and a resume asks for the
//! password again and checks it against an entry already committed before
//! it touches anything (see [`Plan::check_password`]). The journal holds
//! nothing of the password.
//!
//! The archive is written under its name plus [`WORK_SUFFIX`] and gets its
//! name once it is complete. That is not the temporary name of a pack that
//! keeps its sources, which the next such run removes as a leftover.

pub mod held;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use super::aes::{self, CheckFailed, Decrypt};
pub use super::journal::FolderId;
use super::journal::{self, Folder, Journal, Kept};
use super::writer::{self, Changed, Known, Meta, Record, SourceRead, Writer};
use super::{Checks, Entry, Kind, Method, NoSpace, Notes, Outside, Password, Stopped, Walk};
use crate::archive::Kind as ArchiveKind;
use crate::archive::storage::Shared;
use crate::archive::{PasswordNeeded, WrongPassword};
use crate::engine::{crash_point, human};
use crate::platform::Identity;
use crate::{chosen, convert, fsutil, platform};

/// Added to the archive's name while it is packed.
pub const WORK_SUFFIX: &str = ".hatchzip-packing";
/// Added to the archive's name for the journal.
pub const JOURNAL_SUFFIX: &str = ".hatchzip-pack";

/// A batch holds at most this many files and this much data, as a batch of
/// an extraction does.
const BATCH_MAX_FILES: usize = 512;
const BATCH_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub method: Method,
    /// Encrypt every file, with the password [`run`] takes. A resume goes
    /// on as the pack began instead.
    pub encrypt: bool,
    /// Free space the run never eats into.
    pub keep_free: u64,
    /// Pack files that have other hard links, and leave them in the folder.
    pub keep_hard_links: bool,
    /// Pack items whose extended attributes, access control lists, flags or
    /// alternate data streams a ZIP does not hold, losing those.
    pub drop_metadata: bool,
    /// Pack files that take much less room on disk than they hold.
    pub allow_sparse: bool,
}

struct Places {
    source: PathBuf,
    archive: PathBuf,
    work: PathBuf,
    journal: PathBuf,
}

fn suffixed(archive: &Path, suffix: &str) -> PathBuf {
    let mut s = archive.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

impl Places {
    fn of(source: &Path, archive: &Path) -> Self {
        Self {
            source: source.to_path_buf(),
            archive: archive.to_path_buf(),
            work: suffixed(archive, WORK_SUFFIX),
            journal: suffixed(archive, JOURNAL_SUFFIX),
        }
    }

    fn folder(&self) -> &Path {
        self.archive.parent().unwrap_or(Path::new("."))
    }
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", platform::shown_path(path))),
    }
}

/// A pack that keeps its sources must not write an archive another run is
/// still packing a folder into.
pub(crate) fn refuse_if_packing(archive: &Path) -> Result<()> {
    let places = Places::of(Path::new(""), archive);
    for p in [&places.journal, &places.work] {
        if present(p)? {
            bail!(
                "a pack that removes its sources was started for {} and is not complete (see \
                 {}). Run that command again to finish it, or `hatchzip pack --restore {}` to \
                 put the files back. Nothing was written",
                platform::shown_path(archive),
                platform::shown_path(p),
                platform::shown_path(archive)
            );
        }
    }
    Ok(())
}

/// What [`run`] will do, worked out before anything is changed.
pub struct Plan {
    /// The folder, canonical.
    pub source: PathBuf,
    /// Which folder that path named when it was planned.
    pub source_id: FolderId,
    /// The archive's name once it is complete.
    pub archive: PathBuf,
    /// Where it is written until then.
    pub work: PathBuf,
    pub journal: PathBuf,
    /// The method in force: the journal's, for a pack that is resumed.
    pub method: Method,
    /// Every file is encrypted: as the journal says, for a pack that is
    /// resumed. [`run`] then needs the password.
    pub encrypted: bool,
    pub keep_free: u64,
    /// The files and links still to pack, in the order they are packed.
    todo: Vec<Entry>,
    /// Every folder, as it was before anything was removed.
    folders: Vec<Folder>,
    resume: Option<Journal>,
    /// Every ZIP64 field is written, for the tests.
    zip64: bool,
    /// Files and links still to pack, and their size.
    pub files: u64,
    pub links: u64,
    pub bytes: u64,
    pub folders_listed: u64,
    /// Entries an interrupted run already has in the archive.
    pub packed: u64,
    /// The most the largest file still to pack can take in the archive.
    pub largest: u64,
    /// Room kept for the folder entries, the central directory and the
    /// journal, which grow with the number of entries.
    pub reserve: u64,
    /// Bytes of the files still to pack that a copy or a snapshot shares,
    /// which removing the files does not free. 0 where the system does not
    /// tell.
    pub shared: u64,
    /// Bytes of them that only a snapshot holds which the system normally
    /// deletes by itself, as macOS does. In neither `shared` nor `needed`.
    pub snapshot: u64,
    /// Free space the run needs to make progress: `reserve`, `shared`, every
    /// file that stays in the folder and the largest of the others. No more
    /// than keeping every file would take.
    pub needed: u64,
    /// What an archive of everything still to pack takes at most, which is
    /// what a pack that keeps the folder needs.
    pub whole: u64,
    /// Free space where the archive goes.
    pub available: u64,
    /// Links stored whose targets are outside the folder.
    pub outside: Vec<Outside>,
    /// What comes back differently, said before anything is removed.
    pub notes: Vec<String>,
    /// With `--drop-metadata`: each kind of thing the archive will not
    /// hold, and how many items carry it, the folder itself included.
    pub lost: Vec<(&'static str, u64)>,
    /// The folder's own permissions and time.
    own: Option<journal::Own>,
    /// The only items of the folder the pack takes, when it was given
    /// several: the folder itself stays.
    items: Option<Vec<String>>,
}

/// What no ZIP made by pack holds for any item, whatever the item carries.
/// Said by `--check` and before the question, since the archive will be the
/// only copy.
pub const NEVER_KEPT: &str = "creation times, access times, the fraction of a second of each \
                              modification time, links' own times and permissions, and owners \
                              and groups";

impl Plan {
    /// The items of the folder a pack of several takes; `None` when it
    /// takes the folder whole.
    pub fn items(&self) -> Option<&[String]> {
        self.items.as_deref()
    }

    pub fn fits(&self) -> bool {
        self.needed.saturating_add(self.keep_free) <= self.available
    }

    pub fn resuming(&self) -> bool {
        self.resume.is_some()
    }

    /// [`run`] needs the password: the pack encrypts, and there is more to
    /// pack or to compare than the archive's name.
    pub fn needs_password(&self) -> bool {
        self.encrypted && !self.resume.as_ref().is_some_and(|j| j.done)
    }

    /// Whether to ask for a new password twice.
    /// An uncommitted encrypted batch needs its original password unless
    /// this conversion can independently check both copies.
    pub fn password_is_new(&self) -> bool {
        self.needs_password()
            && !self
                .resume
                .as_ref()
                .is_some_and(|j| needs_original_password(j, &self.work))
    }

    /// Checks `password` is the one an interrupted pack began with, by
    /// decrypting the smallest file it already committed and checking that
    /// entry's authentication code. Reads the archive and changes nothing.
    /// Uncommitted entries are checked against the source before cutting.
    pub fn check_password(&self, password: &Password) -> Result<()> {
        self.pin_password(password).map(drop)
    }

    /// [`Plan::check_password`], returning the password in the form the
    /// archive was encrypted with, which the rest of the run keeps to, so
    /// one archive never mixes two.
    fn pin_password(&self, password: &Password) -> Result<Password> {
        if !self.encrypted {
            bail!(
                "this pack began without a password, and the files already packed are not \
                 encrypted. Run it again without one, or `hatchzip pack --restore {}` to put the \
                 files back. Nothing was modified",
                platform::shown_path(&self.archive)
            );
        }
        let Some(journal) = &self.resume else {
            return Ok(password.clone());
        };
        let file = if !journal.done || present(&self.work)? {
            &self.work
        } else {
            &self.archive
        };
        check_password_in(file, &journal.entries, password)
    }
}

fn needs_original_password(j: &Journal, work: &Path) -> bool {
    if any_encrypted(j) {
        return true;
    }
    if !j.encrypted || j.done || first_conversion_entry(j).is_some() {
        return false;
    }
    // A link is stored in the clear. A nonempty tail alone cannot
    // confirm a password. Ask once only if recovery will check encrypted
    // data before allowing the pack to continue.
    let Ok(file) = platform::open_read_no_follow(work) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    meta.len() > j.committed_len
        && check_tail(
            &file,
            &Places::of(&j.source, &j.archive),
            j,
            meta.len(),
            Tail::Password,
        )
        .is_err_and(|err| err.is::<PasswordNeeded>())
}

fn first_conversion_entry(j: &Journal) -> Option<chosen::FirstEntry> {
    if !j.paired || !j.encrypted || j.committed_len != 0 || !j.entries.is_empty() {
        return None;
    }
    chosen::first_entry(&j.archive, &j.source, &j.id)
        .filter(|_| convert::is_packing(&j.archive, &j.source))
}

fn any_encrypted(journal: &Journal) -> bool {
    journal.entries.iter().any(|e| e.encrypted)
}

/// [`Plan::check_password`] against the archive at `path`, whose entries up
/// to the committed length the journal lists as `entries`. Every form of
/// the password is tried (see [`Password::forms`]): a pack begun on a
/// Windows computer and resumed elsewhere was encrypted with that system's
/// ANSI code page. Returns the password in the form that decrypted.
fn check_password_in(
    path: &Path,
    entries: &[journal::Entry],
    password: &Password,
) -> Result<Password> {
    // The smallest first, as it decrypts soonest. A few more are tried when
    // it does not decrypt: a damaged entry says nothing of the password.
    let mut candidates: Vec<&journal::Entry> = entries.iter().filter(|e| e.encrypted).collect();
    if candidates.is_empty() {
        return Ok(password.clone());
    }
    let forms = password.forms();
    candidates.sort_by_key(|e| e.compressed);
    let archive = platform::open_read_no_follow(path)
        .with_context(|| format!("opening {}", platform::shown_path(path)))?;
    let mut wrong = false;
    let mut damaged = None;
    for e in candidates.into_iter().take(PASSWORD_CANDIDATES) {
        let data_at = match read_header(&archive, e) {
            Ok(at) => at,
            Err(err) => {
                damaged.get_or_insert((e, err));
                continue;
            }
        };
        // Data that does not decode is no verdict on the form that read it:
        // a wrong form whose check value matched by chance decrypts to noise,
        // which fails to inflate before its authentication code is reached.
        // So every form is tried, and the entry says "wrong password" only
        // when each one failed the check value or the code.
        let mut undecoded = None;
        for form in &forms {
            let tried = password.in_form(form);
            match decode_and_compare(&archive, e, data_at, None, Some(&tried)) {
                Ok(_) => return Ok(tried),
                Err(err) if err.is::<WrongPassword>() || err.is::<AuthFailed>() => {}
                Err(err) => {
                    undecoded.get_or_insert(err);
                }
            }
        }
        match undecoded {
            Some(err) => {
                damaged.get_or_insert((e, err));
            }
            None => wrong = true,
        }
    }
    if wrong {
        return Err(WrongPassword.into());
    }
    let (e, err) = damaged.expect("a candidate was tried");
    Err(err.context(format!(
        "'{}' does not read back from {} (at byte {}), so the password could not be checked. \
         Nothing was modified",
        e.name,
        platform::shown_path(path),
        e.offset
    )))
}

/// How many committed entries [`check_password_in`] tries at most.
const PASSWORD_CANDIDATES: usize = 3;

/// An encrypted entry's authentication code does not match its data:
/// another password than the one it was encrypted with, or damage.
#[derive(Debug)]
struct AuthFailed;

impl std::fmt::Display for AuthFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("its authentication code does not match")
    }
}

impl std::error::Error for AuthFailed {}

fn knob(name: &str) -> Option<String> {
    super::knob(name)
}

/// Why files are not removed from a folder at `source`, whose archive goes
/// in `folder`.
pub(crate) enum Unsafe {
    /// A file system whose flushes or times can't be relied on.
    Unreliable(&'static str),
    /// Inside a folder a cloud service keeps in sync, named.
    Synced(String),
}

pub(crate) fn unsafe_place(source: &Path, folder: &Path) -> Option<Unsafe> {
    let unreliable = match knob("HATCHZIP_PACK_FS").as_deref() {
        Some("network") => Some(platform::NETWORK),
        Some("fuse") => Some(platform::FUSE),
        Some("exfat") => Some(platform::EXFAT),
        Some("fat") => None,
        _ => platform::unreliable_filesystem(source)
            .or_else(|| platform::unreliable_filesystem(folder)),
    };
    if let Some(what) = unreliable {
        return Some(Unsafe::Unreliable(what));
    }
    platform::sync_root(source).map(Unsafe::Synced)
}

/// Why nothing is removed from `path`, inside the cloud folder `root`.
fn synced(path: &Path, root: &str, untouched: &str) -> String {
    format!(
        "{} is inside {root}, a folder a cloud service keeps in sync. Removing a file there can \
         remove it from the cloud and from every other device, so no files are removed there. \
         Pack with --keep-source. {untouched}",
        platform::shown_path(path)
    )
}

/// The most an entry can take in the archive, header included.
fn worst(e: &Entry, method: Method, encrypted: bool) -> u64 {
    let size = match &e.kind {
        Kind::Dir => None,
        Kind::Link(target) => Some((target.len() as u64, false)),
        Kind::File(size) => Some((*size, true)),
    };
    worst_entry(e.name.len() as u64, size, method, encrypted)
}

/// [`worst`] for an entry named `name` bytes long holding `data`: its size
/// and whether it is a file, which is compressed and encrypted, or `None`
/// for a folder.
pub(crate) fn worst_entry(
    name: u64,
    data: Option<(u64, bool)>,
    method: Method,
    encrypted: bool,
) -> u64 {
    let data = match data {
        None => 0,
        Some((len, false)) => len,
        Some((size, true)) => {
            let data = match method {
                Method::Store => size,
                Method::Deflate(level) => writer::deflate_bound(size, level),
            };
            if encrypted {
                data + aes::OVERHEAD + aes::EXTRA
            } else {
                data
            }
        }
    };
    writer::LOCAL_FIXED + name + writer::EXTRA_MAX + data
}

/// The most the folder entries and the central directory take, and the
/// journal, for an archive with files and links named `names` bytes long
/// and folders named `folders` bytes long.
pub(crate) fn room_for(
    names: impl Iterator<Item = u64>,
    folders: impl Iterator<Item = u64>,
    encrypted: bool,
) -> (u64, u64) {
    let (mut index, mut journal_room) = (
        writer::END_RECORDS + super::continuity::WIDTH as u64 + 4,
        4096,
    );
    for name in names {
        index += writer::CENTRAL_FIXED + name + writer::EXTRA_MAX;
        if encrypted {
            index += aes::EXTRA;
        }
        journal_room += 2 * name + 464;
    }
    for name in folders {
        let name = name + 1;
        index += writer::LOCAL_FIXED + writer::CENTRAL_FIXED + 2 * (name + writer::EXTRA_MAX);
        journal_room += 2 * name + 96;
    }
    (index, journal_room)
}

/// Loads the journal next to the archive, if there is one, and refuses it
/// unless this computer recorded starting that pack: a resume removes
/// files, and a journal next to an archive proves nothing about who put it
/// there.
fn open_journal(places: &Places) -> Result<Option<Journal>> {
    let Some((journal, recorded)) = load_journal(places)? else {
        return Ok(None);
    };
    if !fsutil::same_path(&journal.archive, &places.archive) {
        bail!(
            "{} is the journal of a pack into {}, not into {}. Nothing was modified",
            platform::shown_path(&places.journal),
            platform::shown_path(&journal.archive),
            platform::shown_path(&places.archive)
        );
    }
    if !recorded {
        return Err(unrecorded(places, &journal));
    }
    Ok(Some(journal))
}

/// The journal next to the archive, if there is one, and whether this
/// computer's record of starting a pack vouches for it: the same archive,
/// the same folder and the id the journal holds.
fn load_journal(places: &Places) -> Result<Option<(Journal, bool)>> {
    if !present(&places.journal)? {
        return Ok(None);
    }
    let journal = Journal::load(&places.journal)?;
    let recorded = fsutil::same_path(&journal.archive, &places.archive)
        && chosen::packing(&journal.archive, &journal.source, &journal.id);
    Ok(Some((journal, recorded)))
}

/// Why a journal with no record is not followed, and the two ways on that
/// remove nothing from any folder.
fn unrecorded(places: &Places, journal: &Journal) -> anyhow::Error {
    anyhow!(
        "{} is the journal of a pack of {} into {}, but HatchZip on this computer has no record \
         of starting it, so it was not used and nothing was removed. If you did not start that \
         pack, delete it and {work}. If you did (on another computer, as another user, or \
         before this profile was reset), keep {work}: it holds the files already removed from \
         the folder. `hatchzip pack --finish {archive}` makes it a normal ZIP of those files, \
         and `hatchzip pack --restore {archive} --into <folder>` puts them back into the \
         folder you name. Neither deletes, writes over or changes anything already in a \
         folder",
        platform::shown_path(&places.journal),
        platform::shown_path(&journal.source),
        platform::shown_path(&journal.archive),
        work = platform::shown_path(&places.work),
        archive = platform::shown_path(&places.archive),
    )
}

/// A path with its folder canonical, for a file or folder that may be gone.
fn in_real_folder(path: &Path) -> Option<PathBuf> {
    let given = std::path::absolute(path).ok()?;
    Some(
        fs::canonicalize(given.parent()?)
            .ok()?
            .join(given.file_name()?),
    )
}

fn being_restored(archive: &Path) -> anyhow::Error {
    anyhow!(
        "a restore of this pack was started, which puts the files back. Run `hatchzip pack \
         --restore {}` again to complete it. Nothing was modified",
        platform::shown_path(archive)
    )
}

/// The plan for a pack whose folder is gone because the pack removed it: a
/// run killed after its last folder went has only its journal and record
/// left to remove.
fn finishing(source: &Path, archive: &Path, opts: &Options) -> Result<Option<Plan>> {
    let Some(source) = in_real_folder(source) else {
        return Ok(None);
    };
    let Ok(archive) = super::archive_place(archive, &source, None, "zip") else {
        return Ok(None);
    };
    let places = Places::of(&source, &archive);
    let Some(journal) = open_journal(&places)? else {
        return Ok(None);
    };
    if !fsutil::same_path(&journal.source, &source) {
        return Ok(None);
    }
    if journal.restoring {
        return Err(being_restored(&archive));
    }
    if !journal.done {
        return Ok(None);
    }
    Ok(Some(Plan {
        available: fsutil::available_space(places.folder())?,
        source,
        // The folder is gone, so there is nothing to tell it by.
        source_id: journal.source_id.id,
        archive,
        work: places.work,
        journal: places.journal,
        method: journal.method(),
        encrypted: journal.encrypted,
        keep_free: opts.keep_free,
        todo: Vec::new(),
        folders: journal.folders.clone(),
        zip64: journal.zip64,
        files: 0,
        links: 0,
        bytes: 0,
        folders_listed: journal.folders.len() as u64,
        packed: journal.entries.len() as u64,
        largest: 0,
        reserve: 0,
        shared: 0,
        snapshot: 0,
        needed: 0,
        whole: 0,
        outside: Vec::new(),
        notes: Vec::new(),
        lost: Vec::new(),
        own: journal.own,
        items: journal.items.clone(),
        resume: Some(journal),
    }))
}

/// Walks `source` and checks everything that can be checked before
/// anything is packed or removed. Nothing is written. A pack that was
/// interrupted is planned from its journal and what is left in the folder.
pub fn plan(source: &Path, archive: &Path, opts: &Options) -> Result<Plan> {
    planned(source, None, archive, opts)
}

/// Plans a pack of only `items` of `folder`, each a name directly in it,
/// into one archive whose entries start with the items' names. The folder
/// itself is never removed. As [`plan`], nothing is written.
pub fn plan_items(folder: &Path, items: &[String], archive: &Path, opts: &Options) -> Result<Plan> {
    planned(folder, Some(items), archive, opts)
}

fn planned(
    source: &Path,
    items: Option<&[String]>,
    archive: &Path,
    opts: &Options,
) -> Result<Plan> {
    let source = match fs::canonicalize(source) {
        Ok(source) => source,
        Err(e) => {
            if let Some(plan) = finishing(source, archive, opts)?.filter(|_| items.is_none()) {
                return Ok(plan);
            }
            return Err(e).with_context(|| {
                format!("cannot open the folder {}", platform::shown_path(source))
            });
        }
    };
    let meta = fs::metadata(&source)
        .with_context(|| format!("reading {}", platform::shown_path(&source)))?;
    if !meta.is_dir() {
        bail!(
            "{} is not a folder. pack takes a folder and packs everything inside it",
            platform::shown_path(&source)
        );
    }
    let mut items = match items {
        Some(items) => Some(super::check_items(&source, items)?),
        None => {
            super::check_source(&source, &meta)?;
            None
        }
    };
    let archive = super::archive_place(archive, &source, items.as_deref(), "zip")?;
    let places = Places::of(&source, &archive);
    let source_id = FolderId::of(&source)?;
    let resume = open_journal(&places)?;
    // The folder no longer lists an item the pack removed, so the journal
    // has its name.
    if let (Some(items), Some(packed)) =
        (&mut items, resume.as_ref().and_then(|j| j.items.as_ref()))
    {
        for item in items.iter_mut() {
            if !present(&source.join(&*item))?
                && let Some(name) = packed
                    .iter()
                    .find(|p| fsutil::fold_name(p) == fsutil::fold_name(item))
            {
                item.clone_from(name);
            }
        }
    }
    match &resume {
        Some(journal) => {
            if journal.items != items {
                bail!(
                    "{} is already being packed from {} with {}. Run that pack again to \
                     complete it, or `hatchzip pack --restore {}` to put its files back. Nothing \
                     was modified",
                    platform::shown_path(&archive),
                    platform::shown_path(&journal.source),
                    match &journal.items {
                        Some(items) => format!("only {}", items.join(", ")),
                        None => "everything in it".to_string(),
                    },
                    platform::shown_path(&archive)
                );
            }
            if !fsutil::same_path(&journal.source, &source) {
                bail!(
                    "{} is already being packed from {}. Run that pack again to complete it, \
                     or `hatchzip pack --restore {}` to put its files back. Nothing was modified",
                    platform::shown_path(&archive),
                    platform::shown_path(&journal.source),
                    platform::shown_path(&archive)
                );
            }
            if !journal.source_id.is(&source, places.folder()) {
                bail!(
                    "{} is not the folder this pack was taking files from: a folder of the same \
                     name, or a link on the way to it, was put there since. Put the original \
                     folder back at that path and run the command again. Nothing was modified",
                    platform::shown_path(&source)
                );
            }
            if journal.restoring {
                return Err(being_restored(&archive));
            }
            // Asked to encrypt a pack that began in the clear: going on would
            // finish it unencrypted, files the person meant to protect.
            if opts.encrypt && !journal.encrypted {
                bail!(
                    "this pack began without a password, and the files already packed are not \
                     encrypted. Run it again without --encrypt or a password to finish it as it \
                     began, or `hatchzip pack --restore {}` to put the files back and pack them \
                     again with one. Nothing was modified",
                    platform::shown_path(&archive)
                );
            }
        }
        None => {
            if present(&archive)? {
                bail!(
                    "{} already exists. pack never overwrites a file; choose another name or \
                     remove it. Nothing was modified",
                    platform::shown_path(&archive)
                );
            }
            if let Some(other) = chosen::packing_into(&source)
                .into_iter()
                .find(|a| !fsutil::same_path(a, &archive))
                .filter(|a| present(&suffixed(a, JOURNAL_SUFFIX)).unwrap_or(true))
            {
                bail!(
                    "{} is already being packed into {}. Run that command again to finish it, \
                     or `hatchzip pack --restore {}` to put the files back. Nothing was modified",
                    platform::shown_path(&source),
                    platform::shown_path(&other),
                    platform::shown_path(&other)
                );
            }
            // A run that stopped right after it began leaves an empty file
            // and a record, and nothing else.
            let ours = fs::symlink_metadata(&places.work)
                .is_ok_and(|m| m.is_file() && m.len() == 0)
                && chosen::pack_id(&archive, &source).is_some();
            if present(&places.work)? && !ours {
                bail!(
                    "{} already exists and has no journal, so it is not a pack this command \
                     can go on with. Move it away and run the command again. Nothing was \
                     modified",
                    platform::shown_path(&places.work)
                );
            }
        }
    }
    let untouched = if resume.is_some() {
        "The pack did not go on, and nothing more was removed"
    } else {
        "Nothing was modified"
    };
    let folder = places.folder();
    // The archive has to grow on the disk the files leave, or nothing is
    // gained by removing them.
    if !fsutil::same_filesystem(&source, folder) {
        bail!(
            "{} is on another drive than {}. Removing sources is only done when the archive is \
             on the folder's own drive; put the archive there, or pack with --keep-source. \
             {untouched}",
            platform::shown_path(&archive),
            platform::shown_path(&source)
        );
    }
    let kind = knob("HATCHZIP_PACK_FS");
    match unsafe_place(&source, folder) {
        Some(Unsafe::Unreliable(what)) => bail!(
            "{} is on {what}. HatchZip removes no files there; pack with --keep-source. \
             {untouched}",
            platform::shown_path(&source)
        ),
        Some(Unsafe::Synced(root)) => bail!(synced(&source, &root, untouched)),
        None => {}
    }
    // An item can be a cloud folder in a folder that is not one, as Documents
    // is in the home folder.
    for item in items.iter().flatten() {
        let path = source.join(item);
        if let Some(root) = platform::sync_root(&path) {
            bail!(synced(&path, &root, untouched));
        }
    }

    let method = resume.as_ref().map_or(opts.method, Journal::method);
    let encrypted = resume.as_ref().map_or(opts.encrypt, |j| j.encrypted);
    let committed: HashSet<String> = resume
        .iter()
        .flat_map(|j| &j.entries)
        .map(|e| e.name.clone())
        .collect();
    let mut walk = Walk {
        source: source.clone(),
        items: items.clone(),
        device: platform::device(&meta),
        entries: Vec::new(),
        outside: Vec::new(),
        refused: Vec::new(),
        checks: Some(Checks {
            keep_hard_links: opts.keep_hard_links,
            drop_metadata: opts.drop_metadata,
            allow_sparse: opts.allow_sparse,
            committed,
        }),
        notes: Notes::default(),
    };
    let own = match &items {
        // Only the items are packed and removed, and the folder stays as
        // it is. The pack removes a file or link once it is committed, and
        // folders only when it is done: an item gone before that was taken
        // away by someone else, with files the archive may not have.
        Some(items) => {
            for item in items {
                let path = source.join(item);
                if !present(&path)? {
                    if let Some(journal) = &resume {
                        if journal.done || journal.entries.iter().any(|e| e.name == *item) {
                            continue;
                        }
                        bail!(
                            "{} is gone, and this pack did not remove it, so the pack did not \
                             go on and nothing more was removed. Put it back and run the \
                             command again, or run `hatchzip pack --finish {archive}` to keep \
                             what is packed so far, or `hatchzip pack --restore {archive}` to \
                             put the packed files back",
                            platform::shown_path(&path),
                            archive = platform::shown_path(&archive)
                        );
                    }
                    bail!(
                        "{} does not exist. {untouched}",
                        platform::shown_path(&path)
                    );
                }
                walk.item(&path, &mut vec![item.clone()])?;
            }
            None
        }
        None => {
            walk.dir(&source, &mut Vec::new())?;
            // The walk goes through what the folder holds. The folder is
            // removed too once it is empty, and comes back as a new one.
            walk.own(&source, &meta);
            resume.as_ref().map_or(
                Some(journal::Own {
                    mode: platform::zip_mode(&meta),
                    mtime: journal::secs(meta.modified().ok()),
                }),
                |j| j.own,
            )
        }
    };
    // With every file packed, only the archive's name and the cleanup are
    // left, and what is in the folder now is no longer packed.
    if !resume.as_ref().is_some_and(|j| j.done) {
        walk.refuse(if resume.is_some() {
            "so the pack did not go on and nothing more was removed"
        } else {
            "so nothing was packed or removed"
        })?;
    }
    let Walk {
        entries,
        outside,
        checks,
        notes,
        ..
    } = walk;
    let committed = checks.map(|c| c.committed).unwrap_or_default();

    let mut folders: Vec<Folder> = resume
        .as_ref()
        .map(|j| j.folders.clone())
        .unwrap_or_default();
    let known: HashSet<String> = folders.iter().map(|f| f.name.clone()).collect();
    let mut todo = Vec::new();
    let (mut files, mut links, mut bytes) = (0, 0, 0);
    // What was a folder is one in the archive's index, and what was packed
    // as a file is a file there: neither can have become the other.
    if let Some(e) = entries.iter().find(|e| match e.kind {
        Kind::Dir => committed.contains(&e.name),
        _ => known.contains(&e.name),
    }) && !resume.as_ref().is_some_and(|j| j.done)
    {
        bail!(
            "'{}' was {} when this pack began and is not one now, so the pack did not go on \
             and nothing more was removed. Put it back as it was, or run `hatchzip pack \
             --restore {}`",
            e.name,
            if matches!(e.kind, Kind::Dir) {
                "a file or link"
            } else {
                "a folder"
            },
            platform::shown_path(&archive)
        );
    }
    for e in entries {
        match &e.kind {
            // A folder that appeared since the run began has no entry yet.
            Kind::Dir => {
                if !known.contains(&e.name) {
                    folders.push(Folder {
                        name: e.name,
                        mode: e.mode,
                        mtime: journal::secs(e.mtime),
                    });
                }
                continue;
            }
            _ if committed.contains(&e.name) => continue,
            Kind::Link(_) => links += 1,
            Kind::File(size) => {
                files += 1;
                bytes += size;
            }
        }
        todo.push(e);
    }

    // The folder entries and the central directory are written at the very
    // end, and the journal is rewritten with every batch, so their room is
    // kept from the start: a run that could not finish would be worse than
    // one that did not begin.
    let packed = resume.as_ref().map_or(&[][..], |j| &j.entries[..]);
    let names = packed
        .iter()
        .map(|e| e.name.len() as u64)
        .chain(todo.iter().map(|e| e.name.len() as u64));
    let (index, journal_room) = room_for(
        names,
        folders.iter().map(|f| f.name.len() as u64),
        encrypted,
    );
    // Twice: the journal is replaced by writing the new one next to it.
    let reserve = index + 2 * journal_room;
    let largest = todo
        .iter()
        .map(|e| worst(e, method, encrypted))
        .max()
        .unwrap_or(0);
    let whole = todo
        .iter()
        .map(|e| worst(e, method, encrypted))
        .sum::<u64>()
        + index;

    // Removing a file whose data a copy or a snapshot shares frees none of
    // that data, so the archive grows next to it. At worst nothing is freed
    // before the end. A file kept for its other hard links frees nothing
    // either, and is counted whole.
    let room = |kept: bool| {
        todo.iter()
            .filter(move |e| e.keep.is_some() == kept)
            .map(|e| worst(e, method, encrypted))
    };
    let next = room(false).max().unwrap_or(0);
    // Asking what is shared flushes a file written just before, and a hard
    // disk seeks for each of those. One flush of the whole file system
    // leaves them nothing to do. If it fails, each file is still flushed on
    // its own, and a run stops at a file it cannot read back.
    if files > 0 && platform::flush_to_ask(&source).unwrap_or(false) {
        fsutil::log_step("flush-to-ask", &source);
    }
    let shared = todo
        .iter()
        .filter(|e| e.keep.is_none() && matches!(e.kind, Kind::File(_)))
        .filter_map(|e| platform::open_source(&e.path).ok())
        .map(|file| Shared::of(&file))
        .fold(Shared::default(), Shared::and);
    // What only a snapshot holds that the system deletes by itself is not
    // counted. If its space comes back too late, the run stops with
    // everything packed so far kept.
    let needed = (room(true).sum::<u64>() + next + reserve)
        .saturating_add(shared.lasting)
        .min(whole.saturating_add(reserve));

    let limit = match kind.as_deref() {
        Some("fat") => Some(u32::MAX as u64),
        _ => platform::max_file_size(folder),
    };
    let so_far = resume.as_ref().map_or(0, |j| j.committed_len);
    if let Some(limit) = limit
        && so_far.saturating_add(whole) > limit
    {
        bail!(
            "the archive can take up to {}, and the file system of {} holds no file over {}. \
             {untouched}",
            human(so_far.saturating_add(whole)),
            platform::shown_path(folder),
            human(limit)
        );
    }

    let mut said = Vec::new();
    let files_that = |n: u64, one: &str, many: &str| {
        if n == 1 {
            format!("1 file {one}")
        } else {
            format!("{n} files {many}")
        }
    };
    if notes.hard_links > 0 {
        said.push(format!(
            "{} packed and kept in the folder, which frees no space",
            files_that(
                notes.hard_links,
                "has another hard link and is",
                "have other hard links and are"
            )
        ));
    }
    if notes.owners > 0 {
        said.push(format!(
            "{}; extraction gives every file to whoever runs it",
            files_that(
                notes.owners,
                "belongs to another user",
                "belong to another user"
            )
        ));
    }
    if notes.special_bits > 0 {
        said.push(format!(
            "{} setuid, setgid or sticky bits, which extraction does not set again",
            files_that(notes.special_bits, "has", "have")
        ));
    }
    if notes.case > 0 {
        said.push(format!(
            "{} from another only in case; they come back here, but not on a file system that \
             ignores case",
            if notes.case == 1 {
                "1 name differs".to_string()
            } else {
                format!("{} names differ", notes.case)
            }
        ));
    }

    // What a crashed or dropped batch wrote past the last commit is cut off
    // before anything else, so its space counts as free.
    let stale = resume
        .as_ref()
        .map_or(0, |j| held_past(&places.work, j.committed_len));
    let available = fsutil::available_space(folder)?.saturating_add(stale);
    let packed = packed.len() as u64;
    let zip64 = resume
        .as_ref()
        .map_or(knob("HATCHZIP_PACK_ZIP64").is_some(), |j| j.zip64);
    Ok(Plan {
        available,
        source,
        source_id,
        archive,
        work: places.work,
        journal: places.journal,
        method,
        encrypted,
        keep_free: opts.keep_free,
        files,
        links,
        bytes,
        folders_listed: folders.len() as u64,
        packed,
        largest,
        reserve,
        shared: shared.lasting,
        snapshot: shared.snapshot,
        needed,
        whole,
        outside,
        notes: said,
        lost: notes.lost.into_iter().collect(),
        own,
        items,
        todo,
        folders,
        zip64,
        resume,
    })
}

/// What the front end hears while a pack runs.
pub struct Progress<'a> {
    /// How many bytes of the files each read took.
    pub read: &'a mut dyn FnMut(u64),
    /// The archive's length after a batch was committed and its sources
    /// removed.
    pub committed: &'a mut dyn FnMut(u64),
}

pub enum Outcome {
    Finished(Report),
    /// Stopped between two steps. Nothing packed so far is lost, and the
    /// same command goes on.
    Paused,
}

/// What a finished pack did.
pub struct Report {
    pub archive: PathBuf,
    /// The archive's size.
    pub size: u64,
    /// Files, folders and links in the archive, as a pack that keeps its
    /// sources counts them: each is an entry the archive holds. The folders
    /// are every folder the journal lists, which a resume brings up to date
    /// with folders that appeared since the run began, because their
    /// entries are written too. A pack that keeps its sources scans once,
    /// so its count is the scan's, which is also what its archive holds.
    pub files: u64,
    pub folders: u64,
    pub links: u64,
    /// In the archive and still in the folder, each with why it was not
    /// removed.
    pub kept: Vec<(String, String)>,
    /// Not in the archive and still in the folder, each with why.
    pub left: Vec<(String, String)>,
    /// Other files found in the folder at the end, which appeared while it
    /// was packed. At most 100 are named.
    pub others: Vec<String>,
    pub others_count: u64,
    /// The folder itself is gone, since nothing was left in it. For a pack
    /// of some items, every item is gone and the folder stays.
    pub folder_removed: bool,
    /// The pack took some items of the folder, not the folder whole.
    pub items: bool,
    pub free_before: u64,
    pub free_after: u64,
}

fn name_path(name: &str) -> PathBuf {
    name.split('/').collect()
}

fn packed(e: &Entry, r: &Record, id: Identity) -> journal::Entry {
    journal::Entry {
        name: e.name.clone(),
        link: matches!(e.kind, Kind::Link(_)),
        offset: r.offset,
        method: r.method,
        compressed: r.compressed,
        size: r.size,
        crc: r.crc,
        mode: e.mode,
        mtime: journal::secs(e.mtime),
        zip64: r.zip64_sizes,
        encrypted: r.aes,
        stored_hash: None,
        source: id,
    }
}

fn record(e: &journal::Entry) -> Record {
    Record::known(&Known {
        meta: Meta {
            name: &e.name,
            mode: e.mode,
            mtime: journal::time(e.mtime),
        },
        method: e.method,
        crc: e.crc,
        compressed: e.compressed,
        size: e.size,
        offset: e.offset,
        zip64_sizes: e.zip64,
        aes: e.encrypted,
    })
}

/// Less than this past a file's length is block rounding, not held space.
const HELD_SLACK: u64 = 1 << 20;

/// What the file at `path` holds on disk beyond `len` bytes.
fn held_past(path: &Path, len: u64) -> u64 {
    platform::allocated_bytes(path)
        .unwrap_or(0)
        .saturating_sub(len)
}

/// Cuts the archive to `len` and gives the space past it back. APFS, on a
/// volume a failed write just filled, shortens the file but keeps its
/// blocks, and a second truncation to the same length does nothing.
/// Measured on macOS 27.0: once about 2 MiB were free again, extending the
/// file over the blocks it still held and cutting it again released them.
/// Nothing past `len` is ever read, so the bytes that come and go are
/// nobody's.
fn cut(file: &File, path: &Path, len: u64) -> io::Result<()> {
    platform::set_len_now(file, len)?;
    let held = held_past(path, len);
    if held > HELD_SLACK {
        platform::set_len_now(file, len + held)?;
        platform::set_len_now(file, len)?;
    }
    Ok(())
}

fn lock(file: &File, work: &Path) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(fs::TryLockError::WouldBlock) => {
            bail!(
                "another HatchZip run is packing into {}",
                platform::shown_path(work)
            )
        }
        Err(fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", platform::shown_path(work)))
        }
    }
}

/// Opens the archive being packed, locked for this run, and cuts off what a
/// crashed batch wrote past the journal's committed length: the sources of
/// that batch were never touched.
fn open_work(places: &Places, journal: &Journal, password: Option<&Password>) -> Result<File> {
    let file = match platform::open_existing_no_follow(&places.work) {
        Ok(file) => file,
        // Removed by hand before anything was in it.
        Err(e) if e.kind() == io::ErrorKind::NotFound && journal.entries.is_empty() => {
            let file = platform::create_new_no_follow(&places.work)
                .with_context(|| format!("creating {}", platform::shown_path(&places.work)))?;
            fsutil::sync_dir(places.folder())?;
            file
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => bail!(
            "{} is missing: it holds the {} files this pack already removed from {}. Put it \
             back and run the command again. Nothing was modified",
            platform::shown_path(&places.work),
            journal.entries.len(),
            platform::shown_path(&journal.source)
        ),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("opening {}", platform::shown_path(&places.work)));
        }
    };
    lock(&file, &places.work)?;
    let len = file
        .metadata()
        .with_context(|| format!("reading {}", platform::shown_path(&places.work)))?
        .len();
    if len < journal.committed_len {
        bail!(
            "{} is {len} bytes, shorter than the {} its journal says were committed, so it is \
             not the archive this pack wrote. Nothing was removed",
            platform::shown_path(&places.work),
            journal.committed_len
        );
    }
    refuse_stale(&file, places, journal, len, password)?;
    cut(&file, &places.work, journal.committed_len)
        .with_context(|| format!("cutting {} back", platform::shown_path(&places.work)))?;
    Ok(file)
}

/// What is past the journal's committed length is a batch that was never
/// committed, so its files are all still in the folder: none is removed
/// before the journal that names it is saved. A journal that is older than
/// the archive breaks that. A drive that did not keep a rename and the
/// removals after it in order can leave one behind at a power cut, and
/// cutting the archive back to it would cut away the only copy of files
/// already removed. So before anything is cut, every entry found there is
/// looked up in the folder, and one that is missing stops the run.
fn refuse_stale(
    archive: &File,
    places: &Places,
    journal: &Journal,
    len: u64,
    password: Option<&Password>,
) -> Result<()> {
    held::verify_prefix(archive, journal)?;
    check_tail(archive, places, journal, len, Tail::Folder(password))
}

enum Tail<'a> {
    Password,
    Folder(Option<&'a Password>),
    List(&'a mut Vec<(String, u64, u64)>),
    Documents(&'a HashMap<String, u64>, &'a HashMap<String, [u8; 32]>),
}

fn content_hash(mut reader: impl Read, expected: Option<(u64, Option<u32>)>) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut crc = crc32fast::Hasher::new();
    let mut size = 0u64;
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            if expected.is_some_and(|(n, checksum)| {
                n != size || checksum.is_some_and(|want| want != crc.finalize())
            }) {
                bail!("Invalid ZIP entry size or checksum. Nothing was cut");
            }
            return Ok(hash.finalize().into());
        }
        if expected.is_some() {
            crc.update(&buf[..n]);
            size += n as u64;
        }
        hash.update(&buf[..n]);
    }
}

// A kill can leave only the start of the last payload. Compare every
// recoverable byte with the same prefix of a full-sized original. A full
// payload still goes through the usual length and authentication checks.
fn partial_payload(
    mut archive: &File,
    e: &Record,
    password: Option<&Password>,
) -> Result<Option<(u64, [u8; 32])>> {
    let start = archive.stream_position()?;
    let bytes = e.compressed;
    if e.method == STORED && bytes >= e.size.saturating_add(if e.aes { aes::OVERHEAD } else { 0 }) {
        return Ok(None);
    }
    let raw = if e.aes {
        if bytes <= aes::HEAD {
            return Ok(Some((0, content_hash(io::empty(), None)?)));
        }
        let mut head = [0; aes::HEAD as usize];
        archive.read_exact(&mut head)?;
        let len = bytes - aes::HEAD;
        let len = if e.method == STORED {
            len.min(e.size)
        } else {
            len
        };
        let password = password.ok_or(PasswordNeeded)?;
        Raw::Aes(Box::new(
            Decrypt::new(archive.take(len), password, &head).map_err(|_| WrongPassword)?,
        ))
    } else {
        Raw::Plain(archive.take(bytes))
    };
    let mut decoder = if e.method == STORED {
        Decoder::Stored(raw)
    } else {
        Decoder::Deflate(flate2::read::DeflateDecoder::new(raw))
    };
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    let mut count = 0u64;
    let incomplete = loop {
        match decoder.read(&mut buf) {
            Ok(0) => break e.method == STORED,
            Ok(n) => {
                count += n as u64;
                if count > e.size {
                    bail!("The unfinished entry exceeds its original size. Nothing was cut");
                }
                hash.update(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof && e.method == DEFLATED => {
                break true;
            }
            Err(err) => return Err(err).context("reading the unfinished entry"),
        }
    };
    let consumed = match decoder {
        Decoder::Stored(_) => count,
        Decoder::Deflate(d) => d.total_in(),
    };
    archive.seek(SeekFrom::Start(start))?;
    let data = bytes - if e.aes { aes::HEAD } else { 0 };
    // Accept an interrupted stream only at physical EOF. If the stream
    // ended normally, all that can still be missing is part of the MAC.
    if incomplete && consumed == data
        || e.aes
            && count == e.size
            && data >= consumed
            && data - consumed < aes::OVERHEAD - aes::HEAD
    {
        return Ok(Some((count, hash.finalize().into())));
    }
    Ok(None)
}

fn check_tail(
    mut archive: &File,
    places: &Places,
    journal: &Journal,
    len: u64,
    mut listing: Tail<'_>,
) -> Result<()> {
    let mut at = journal.committed_len;
    let mut missing = Vec::new();
    let mut folders = journal.folders.iter();
    let mut writing_folders = false;
    if journal.paired {
        journal.check_continuity(&places.journal)?;
        journal.verify(archive)?;
    }
    // The first conversion batch covers a single file. The local record
    // binds its work file to the source bytes read by the writer.
    // A torn write can lose part of that entry. Never drop bytes beyond
    // its recorded end or a different file, and always recheck the source.
    if matches!(listing, Tail::Folder(_))
        && let Some(first) = first_conversion_entry(journal)
    {
        // An empty work file may have just been recreated. There are no
        // bytes to discard, but the source must still match below.
        let same_work = len == 0
            || match first.work {
                Some(id) => len <= id.size && platform::file_identity(archive)?.file == id.file,
                None => Some(held::stored_hash(archive, 0, len)?) == first.stored,
            };
        if !journal::inside(&first.name) || !same_work {
            bail!("The first converted ZIP entry changed. Nothing was cut");
        }
        let path = places.source.join(name_path(&first.name));
        let file = platform::open_read_no_follow(&path)
            .with_context(|| format!("reopening {} before continuing", path.display()))?;
        if content_hash(file, None)? != first.source {
            bail!("{} differs from the archive. Nothing was cut", first.name);
        }
        return Ok(());
    }
    // Before checkpoints, nothing binds an unfinished batch to its journal.
    // Only the complete index can independently account for a legacy tail.
    if !journal.paired && len > at {
        return verify_journal_index(archive, journal).context(
            "Cannot account for the end of this older ZIP. Keep the unfinished ZIP and its journal. Nothing was cut"
        );
    }
    // A journal can say any length was committed, one past any file included.
    while len.saturating_sub(at) >= writer::LOCAL_FIXED {
        let mut fixed = [0u8; writer::LOCAL_FIXED as usize];
        let read = archive
            .seek(SeekFrom::Start(at))
            .and_then(|_| archive.read_exact(&mut fixed));
        read.context("reading the unfinished ZIP header")?;
        if &fixed[..4] == b"PK\x01\x02" || &fixed[..4] == b"PK\x05\x06" {
            verify_journal_index(archive, journal)?;
            at = len;
            break;
        }
        if &fixed[..4] != b"PK\x03\x04" {
            bail!("The unfinished ZIP header is damaged. Nothing was cut");
        }
        let u16_at = |i: usize| u64::from(u16::from_le_bytes([fixed[i], fixed[i + 1]]));
        let u32_at = |i: usize| {
            u64::from(u32::from_le_bytes([
                fixed[i],
                fixed[i + 1],
                fixed[i + 2],
                fixed[i + 3],
            ]))
        };
        let (name_len, extra_len) = (u16_at(26), u16_at(28));
        let mut rest = vec![0u8; (name_len + extra_len) as usize];
        archive
            .read_exact(&mut rest)
            .context("reading the unfinished ZIP name")?;
        let (name, extra) = rest.split_at(name_len as usize);
        let name = std::str::from_utf8(name).context("reading the unfinished ZIP name")?;
        let mut entry = Writer::tail_record(&fixed, name, extra, at, journal.checkpoint())
            .context("Invalid unfinished ZIP header. Nothing was cut")?;
        // Only the final entry can still be waiting for its sizes. Require
        // the entire available prefix to match the source.
        let provisional = journal.paired && entry.compressed == 0 && entry.crc == writer::WRITING;
        if provisional {
            entry.compressed = len
                .checked_sub(archive.stream_position()?)
                .context("unfinished header past the end of the ZIP")?;
        }
        let (compressed, size) = (entry.compressed, entry.size);
        if entry.aes && !journal.encrypted
            || entry.method == DEFLATED && journal.method() == Method::Store
        {
            bail!("The unfinished ZIP entry does not match the pack options. Nothing was cut");
        }
        let Some(next) = at
            .checked_add(writer::LOCAL_FIXED + name_len + extra_len)
            .and_then(|n| n.checked_add(compressed))
        else {
            bail!("Invalid ZIP entry size. Nothing was cut");
        };
        if name.is_empty() || !journal::inside(name.strip_suffix('/').unwrap_or(name)) {
            bail!("Invalid ZIP entry name. Nothing was cut");
        }
        if let Some(folder) = name.strip_suffix('/') {
            writing_folders = true;
            if folders.next().map(|f| f.name.as_str()) != Some(folder)
                || size != 0
                || compressed != 0
                || u32_at(14) != 0
                || u16_at(8) != u64::from(STORED)
                || u16_at(6) != u64::from(writer::FLAGS)
            {
                bail!("Invalid ZIP folder header. Nothing was cut");
            }
        } else {
            if writing_folders || (entry.aes && !provisional && entry.crc != 0) {
                bail!("Invalid ZIP file header. Nothing was cut");
            }
            let partial = if provisional && !matches!(listing, Tail::Password) {
                let password = match &listing {
                    Tail::Folder(p) => *p,
                    _ => None,
                };
                partial_payload(archive, &entry, password)?
            } else {
                None
            };
            let source = match &mut listing {
                Tail::Password => {
                    // Inspect headers only. The prompt must not open source
                    // paths from a journal before the run is authorized.
                    if entry.aes && (!provisional || compressed > aes::HEAD) {
                        return Err(PasswordNeeded.into());
                    }
                    None
                }
                Tail::List(names) => {
                    names.push((name.to_owned(), size, partial.map_or(size, |(n, _)| n)));
                    None
                }
                Tail::Documents(files, hashes) => match files.get(name) {
                    None => {
                        missing.push(name.to_owned());
                        None
                    }
                    Some(actual) if *actual != size => {
                        bail!("{name} changed size. Nothing was cut")
                    }
                    Some(_) => Some(
                        *hashes
                            .get(name)
                            .with_context(|| format!("Reopen {name} before continuing"))?,
                    ),
                },
                Tail::Folder(password) => {
                    let path = places.source.join(name_path(name));
                    match fs::symlink_metadata(&path) {
                        Ok(m) if m.is_file() => {
                            let mut source = platform::open_read_no_follow(&path)?;
                            if let Some((n, hash)) = partial {
                                if source.metadata()?.len() != size
                                    || content_hash(source.take(n), Some((n, None)))? != hash
                                {
                                    bail!("{name} differs from the archive. Nothing was cut");
                                }
                                at = next;
                                continue;
                            }
                            if entry.aes && password.is_none() {
                                return Err(PasswordNeeded.into());
                            }
                            if decode_record(
                                archive,
                                &entry,
                                next - compressed,
                                Some(&mut source),
                                *password,
                                !provisional,
                            )?
                            .is_some()
                            {
                                bail!("{name} differs from the archive. Nothing was cut");
                            }
                            None
                        }
                        Ok(_) if entry.aes => bail!("Cannot verify {name}. Nothing was cut"),
                        Ok(m) if m.is_symlink() => {
                            let target = platform::zip_link_target(&fs::read_link(path)?)
                                .context("reading link target")?;
                            Some(content_hash(target.as_bytes(), None)?)
                        }
                        _ => {
                            missing.push(name.to_owned());
                            None
                        }
                    }
                }
            };
            if let Some(source) = source {
                if next > len {
                    bail!("Incomplete ZIP entry {name}. Nothing was cut");
                }
                if let Some((_, hash)) = partial {
                    if source != hash {
                        bail!("{name} differs from the archive. Nothing was cut");
                    }
                    at = next;
                    continue;
                }
                let raw = archive.take(compressed);
                let expected = Some((size, (!provisional).then_some(entry.crc)));
                let stored = match u16_at(8) {
                    0 => content_hash(raw, expected)?,
                    8 => {
                        let mut decoder = flate2::read::DeflateDecoder::new(raw);
                        let hash =
                            content_hash((&mut decoder).take(size.saturating_add(1)), expected)?;
                        if decoder.total_in() != compressed {
                            bail!("Invalid compressed length for {name}. Nothing was cut");
                        }
                        hash
                    }
                    _ => bail!("Cannot verify {name}. Nothing was cut"),
                };
                if stored != source {
                    bail!("{name} differs from the archive. Nothing was cut");
                }
            }
        }
        at = next;
    }
    if at != len
        && len >= journal.committed_len
        && !(at == 0 && len == 22 && !super::continuity::has_header(archive)?)
    {
        if journal.entries.is_empty() || (!journal.paired && any_encrypted(journal)) {
            bail!(
                "Incomplete ZIP header. Nothing was cut. Keep the unfinished ZIP and its journal"
            );
        }
        bail!(
            "Incomplete ZIP header. Nothing was cut. To copy the verified files to a new ZIP, \
             run `hatchzip pack --finish {} --salvage saved.zip`",
            platform::shown_path(&places.archive)
        );
    }
    let [one, ..] = missing.as_slice() else {
        return Ok(());
    };
    // With the folder gone, nothing says whether those files were removed:
    // a drive moved to another computer, or a folder moved or renamed,
    // takes the files with it.
    if fs::symlink_metadata(&places.source).is_err() {
        bail!(
            "{work} holds '{one}'{more} past the {committed} bytes its journal records, and \
             {source}, the folder those files would be in, is not there, so it cannot tell \
             whether they are still in the folder. Nothing was cut and nothing was removed. If \
             the folder was moved, name where it is now: `hatchzip pack --finish {archive} \
             --into <folder>` makes the archive a normal ZIP of what was packed and removes \
             nothing",
            work = platform::shown_path(&places.work),
            more = match missing.len() - 1 {
                0 => String::new(),
                1 => " and 1 other file".into(),
                n => format!(" and {n} other files"),
            },
            committed = journal.committed_len,
            source = platform::shown_path(&places.source),
            archive = platform::shown_path(&places.archive),
        );
    }
    bail!(
        "{work} holds '{one}'{more} past the {committed} bytes its journal records, and that \
         is not in {source} any more. A pack removes a file only once the journal names it, so \
         the journal is older than the archive: the drive did not keep what was written to it \
         in order, or the journal was put back from a copy. Cutting the archive back to the \
         journal would cut that file away, so nothing was cut and nothing was removed. Keep \
         {work} as it is: it may be the only copy. A tool that reads a ZIP without its index, \
         such as `zip -FF`, can read the files out of a copy of it. If you removed '{one}' \
         from the folder yourself, put the original file back at its path and run the same command \
         again",
        work = platform::shown_path(&places.work),
        more = match missing.len() - 1 {
            0 => String::new(),
            1 => " and 1 other file".into(),
            n => format!(" and {n} other files"),
        },
        committed = journal.committed_len,
        source = platform::shown_path(&places.source),
    )
}

// Use the locked handle so this test also runs on Windows.
fn after_removal(file: &File) {
    if let Some(change) = knob("HATCHZIP_PACK_CHANGE_TAIL") {
        let at = file.metadata().unwrap().len() - 1;
        match change.as_str() {
            "truncate" => platform::set_len_now(file, at).unwrap(),
            "overwrite" => platform::write_all_at(file, b"!", at).unwrap(),
            _ => {}
        }
    }
    crash_point("pack-after-remove");
}

/// Lets the test suite change a source at a named moment, as another
/// program might: `HATCHZIP_PACK_TOUCH=<moment>:<how>:<path in the folder>`.
/// Debug builds only.
pub(super) fn touch(moment: &str, source: &Path, current: Option<&str>) {
    static DONE: AtomicBool = AtomicBool::new(false);
    let Some(spec) = knob("HATCHZIP_PACK_TOUCH") else {
        return;
    };
    let mut parts = spec.splitn(3, ':');
    let (Some(at), Some(how), Some(rel)) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    if at != moment || current.is_some_and(|c| c != rel) || DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let path = source.join(name_path(rel));
    let done = match how {
        "grow" => fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut f| io::Write::write_all(&mut f, b"grown while packing")),
        "shrink" => fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(1)),
        // Another file of the same length under the same name.
        "replace" => fs::metadata(&path).and_then(|m| {
            let other = suffixed(&path, ".swap");
            fs::write(&other, vec![b'r'; m.len() as usize])?;
            fs::rename(&other, &path)
        }),
        "delete" => fs::remove_file(&path),
        _ => Ok(()),
    };
    if let Err(e) = done {
        eprintln!(
            "hatchzip: touching {} failed: {e}",
            platform::shown_path(&path)
        );
    }
}

/// Where an entry's data starts, after checking that its local header in
/// the archive says what the journal says.
fn read_header(mut archive: &File, e: &journal::Entry) -> Result<u64> {
    let wrong = |what: &str| anyhow!("its header in the archive has another {what}");
    archive.seek(SeekFrom::Start(e.offset))?;
    let mut fixed = [0u8; writer::LOCAL_FIXED as usize];
    archive.read_exact(&mut fixed)?;
    let u16_at = |i: usize| u16::from_le_bytes([fixed[i], fixed[i + 1]]);
    let u32_at =
        |i: usize| u32::from_le_bytes([fixed[i], fixed[i + 1], fixed[i + 2], fixed[i + 3]]);
    if u32_at(0) != 0x0403_4b50 {
        bail!("no entry starts there");
    }
    let (name_len, extra_len) = (usize::from(u16_at(26)), usize::from(u16_at(28)));
    let mut rest = vec![0u8; name_len + extra_len];
    archive.read_exact(&mut rest)?;
    let (name, mut extra) = rest.split_at(name_len);
    let (mut compressed, mut size) = (u64::from(u32_at(18)), u64::from(u32_at(22)));
    let zip64 = compressed == u64::from(u32::MAX) || size == u64::from(u32::MAX);
    let (mut sized, mut aes_method) = (!zip64, None);
    while extra.len() >= 4 {
        let tag = u16::from_le_bytes([extra[0], extra[1]]);
        let len = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
        let Some(field) = extra.get(4..4 + len) else {
            break;
        };
        // The ZIP64 field: both sizes, the uncompressed one before the
        // other.
        if zip64 && tag == 0x0001 && len >= 16 {
            size = u64::from_le_bytes(field[..8].try_into().expect("8 bytes"));
            compressed = u64::from_le_bytes(field[8..16].try_into().expect("8 bytes"));
            sized = true;
        }
        // The AES field: AE-2, AES-256, then the real method.
        if tag == aes::TAG && len == 7 && field[..5] == [2, 0, b'A', b'E', 3] {
            aes_method = Some(u16::from_le_bytes([field[5], field[6]]));
        }
        extra = &extra[4 + len..];
    }
    if !sized {
        bail!("its header in the archive holds no sizes");
    }
    if name != e.name.as_bytes() {
        return Err(wrong("name"));
    }
    let encrypted = u16_at(6) & 1 != 0;
    let method = match (encrypted, aes_method) {
        (true, Some(m)) if u16_at(8) == aes::METHOD => Some(m),
        (false, None) => Some(u16_at(8)),
        _ => None,
    };
    if encrypted != e.encrypted {
        return Err(wrong("encryption"));
    }
    if method != Some(e.method) || !matches!(e.method, STORED | DEFLATED) {
        return Err(wrong("method"));
    }
    if u32_at(14) != e.crc {
        return Err(wrong("checksum"));
    }
    if compressed != e.compressed || size != e.size {
        return Err(wrong("size"));
    }
    Ok(e.offset + writer::LOCAL_FIXED + (name_len + extra_len) as u64)
}

/// An entry's stored or compressed bytes, decrypted if they are encrypted.
enum Raw<'a> {
    Plain(io::Take<&'a File>),
    Aes(Box<Decrypt<io::Take<&'a File>>>),
}

impl Raw<'_> {
    /// How many of the bytes it was given are still unread.
    fn left(&self) -> u64 {
        match self {
            Self::Plain(r) => r.limit(),
            Self::Aes(r) => r.inner().limit(),
        }
    }
}

impl Read for Raw<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(r) => r.read(buf),
            Self::Aes(r) => r.read(buf),
        }
    }
}

enum Decoder<'a> {
    Stored(Raw<'a>),
    Deflate(flate2::read::DeflateDecoder<Raw<'a>>),
}

impl Read for Decoder<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Stored(r) => r.read(buf),
            Self::Deflate(r) => r.read(buf),
        }
    }
}

/// Reads until `buf` is full or the reader ends.
fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Decodes an entry's data from the archive to its end and checks its
/// length and CRC-32 against the journal's, which is an error when they
/// differ: the archive does not hold what was written. An encrypted entry
/// is decrypted with `password` and its authentication code checked
/// instead of a CRC; one whose check value is not the password's is
/// [`WrongPassword`]. Meanwhile compares the bytes with `source`, read from
/// where it is to its end, and returns why they differ if they do.
fn decode_and_compare(
    archive: &File,
    e: &journal::Entry,
    data_at: u64,
    source: Option<&mut dyn Read>,
    password: Option<&Password>,
) -> Result<Option<String>> {
    decode_record(archive, &record(e), data_at, source, password, true)
}

fn decode_record(
    mut archive: &File,
    e: &Record,
    data_at: u64,
    mut source: Option<&mut dyn Read>,
    password: Option<&Password>,
    check_crc: bool,
) -> Result<Option<String>> {
    archive.seek(SeekFrom::Start(data_at))?;
    let (raw, data_len) = if e.aes {
        let Some(password) = password else {
            return Err(PasswordNeeded.into());
        };
        let Some(data_len) = e.compressed.checked_sub(aes::OVERHEAD) else {
            bail!("it is too short to be encrypted");
        };
        let mut head = [0u8; aes::HEAD as usize];
        archive.read_exact(&mut head)?;
        match Decrypt::new(archive.take(data_len), password, &head) {
            Ok(d) => (Raw::Aes(Box::new(d)), data_len),
            Err(CheckFailed) => return Err(WrongPassword.into()),
        }
    } else {
        (Raw::Plain(archive.take(e.compressed)), e.compressed)
    };
    let mut decoder = match e.method {
        STORED => Decoder::Stored(raw),
        _ => Decoder::Deflate(flate2::read::DeflateDecoder::new(raw)),
    };
    let mut differs: Option<String> = None;
    let mut crc = crc32fast::Hasher::new();
    let mut total = 0u64;
    let mut ours = vec![0u8; 1 << 18];
    let mut theirs = vec![0u8; 1 << 18];
    loop {
        let n = fill(&mut decoder, &mut ours).context("it does not decode")?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > e.size {
            bail!("it decodes to more than the {} bytes written", e.size);
        }
        crc.update(&ours[..n]);
        if differs.is_none()
            && let Some(src) = source.as_deref_mut()
        {
            match fill(src, &mut theirs[..n]) {
                Ok(m) if m == n && theirs[..n] == ours[..n] => {}
                Ok(_) => differs = Some("it changed after it was read".into()),
                Err(e) => differs = Some(format!("it could not be read again: {e}")),
            }
        }
    }
    let consumed = match &decoder {
        Decoder::Stored(r) => data_len - r.left(),
        Decoder::Deflate(r) => r.total_in(),
    };
    if total != e.size || consumed != data_len {
        bail!(
            "it decodes to {total} bytes from {consumed}, not {} from {data_len}",
            e.size,
        );
    }
    let raw = match decoder {
        Decoder::Stored(r) => r,
        Decoder::Deflate(r) => r.into_inner(),
    };
    match raw {
        Raw::Aes(d) => {
            // Every encrypted byte went through the HMAC: the decoder took
            // all of them, as `consumed` says.
            let mut code = [0u8; (aes::OVERHEAD - aes::HEAD) as usize];
            archive.seek(SeekFrom::Start(data_at + aes::HEAD + data_len))?;
            archive.read_exact(&mut code)?;
            if !d.authentic(&code) {
                return Err(AuthFailed.into());
            }
        }
        Raw::Plain(_) => {
            if check_crc && crc.finalize() != e.crc {
                bail!("its checksum does not match");
            }
        }
    }
    // The source must end where the entry does.
    if differs.is_none()
        && let Some(src) = source
    {
        match fill(src, &mut theirs[..1]) {
            Ok(0) => {}
            Ok(_) => differs = Some("it changed after it was read".into()),
            Err(e) => differs = Some(format!("it could not be read again: {e}")),
        }
    }
    Ok(differs)
}

enum Compared {
    /// The source holds exactly the entry's bytes, and was this file.
    Same(Identity),
    Differs(String),
    /// Nothing is at the source's path any more.
    Gone,
}

/// Reads one entry back from the archive and compares it with its source,
/// byte for byte. An error means the archive itself does not read back.
/// With `was`, the source must also still be the file it was when read.
fn compare(
    archive: &File,
    e: &journal::Entry,
    path: &Path,
    was: Option<&Identity>,
    password: Option<&Password>,
) -> Result<Compared> {
    let unreadable = |why: anyhow::Error| {
        anyhow!(
            "'{}' does not read back from the archive (at byte {}): {why:#}",
            e.name,
            e.offset
        )
    };
    let data_at = read_header(archive, e).map_err(unreadable)?;
    if e.link {
        let mut held = Vec::new();
        if e.method != STORED || e.size > 1 << 20 {
            return Err(unreadable(anyhow!("it is not a link's entry")));
        }
        let mut a = archive;
        a.seek(SeekFrom::Start(data_at))
            .map_err(|e| unreadable(e.into()))?;
        a.take(e.size)
            .read_to_end(&mut held)
            .map_err(|e| unreadable(e.into()))?;
        if held.len() as u64 != e.size || crc32fast::hash(&held) != e.crc {
            return Err(unreadable(anyhow!("its checksum does not match")));
        }
        let id = match platform::path_identity(path) {
            Ok(id) => id,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Compared::Gone),
            Err(e) => {
                return Ok(Compared::Differs(format!(
                    "it could not be read again: {e}"
                )));
            }
        };
        let same = fs::read_link(path)
            .ok()
            .and_then(|t| platform::zip_link_target(&t))
            .is_some_and(|t| t.as_bytes() == held);
        return Ok(match (same, was) {
            (false, _) => Compared::Differs("it changed after it was read".into()),
            (true, Some(was)) if *was != id => {
                Compared::Differs("it changed after it was read".into())
            }
            (true, _) => Compared::Same(id),
        });
    }
    let mut source = match platform::open_source(path) {
        Ok(f) => Some(f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            decode_and_compare(archive, e, data_at, None, password).map_err(unreadable)?;
            return Ok(Compared::Differs(format!(
                "it could not be opened again: {err}"
            )));
        }
    };
    let before = source.as_ref().map(platform::file_identity).transpose();
    let differs = decode_and_compare(
        archive,
        e,
        data_at,
        source.as_mut().map(|f| f as &mut dyn Read),
        password,
    )
    .map_err(unreadable)?;
    let Some(source) = source else {
        return Ok(Compared::Gone);
    };
    if let Some(why) = differs {
        return Ok(Compared::Differs(why));
    }
    match (before, platform::file_identity(&source)) {
        (Ok(Some(before)), Ok(after)) if before == after && was.is_none_or(|w| *w == before) => {
            Ok(Compared::Same(before))
        }
        (Err(e), _) | (_, Err(e)) => Ok(Compared::Differs(format!(
            "it could not be checked again: {e}"
        ))),
        _ => Ok(Compared::Differs("it changed after it was read".into())),
    }
}

/// Folders below the source that are still real folders all the way down,
/// so nothing is removed through a link someone put in a folder's place.
struct RealFolders<'a> {
    source: &'a Path,
    known: HashMap<String, bool>,
}

impl<'a> RealFolders<'a> {
    fn new(source: &'a Path) -> Self {
        Self {
            source,
            known: HashMap::new(),
        }
    }

    /// Whether every folder from the source down to the one `name` is in is
    /// a folder and no link.
    fn hold(&mut self, name: &str) -> bool {
        let parent = name.rsplit_once('/').map_or("", |(dir, _)| dir);
        if let Some(real) = self.known.get(parent) {
            return *real;
        }
        let is_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        let mut path = self.source.to_path_buf();
        let mut real = is_dir(&path);
        for part in parent.split('/').filter(|p| !p.is_empty()) {
            path.push(part);
            real = real && is_dir(&path);
        }
        self.known.insert(parent.to_owned(), real);
        real
    }
}

enum Removal {
    Removed,
    /// Already gone, which is where it was going.
    Gone,
    /// Why it stays, and whether it is still the file that was compared.
    Kept(String, bool),
}

/// Removes the source `name` in the folder, which was compared with the
/// archive, unless it is no longer the file that was compared. The check
/// and the removal are one step as far as the system allows: through one
/// handle on Windows, and on Linux and macOS through the file's folder,
/// reached without following a link (see `platform::remove_same`).
fn remove_source(source: &Path, name: &str, compared: &Identity) -> Removal {
    match platform::remove_same(source, name, compared) {
        Ok(true) => Removal::Removed,
        Ok(false) => Removal::Kept("it changed after it was packed".into(), false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Removal::Gone,
        Err(e) => {
            // Whether it is still the file that was compared decides if a
            // restore may take it for the archive's copy.
            let same = platform::path_identity(&source.join(name_path(name)))
                .is_ok_and(|now| now == *compared);
            Removal::Kept(format!("it could not be removed: {e}"), same)
        }
    }
}

/// Flushes the folders files were removed from: one `syncfs` on Linux, each
/// folder elsewhere. A removal that never reached the disk is harmless, as
/// a resume finds the file, compares it and removes it again; flushing
/// keeps the free space the next batch is sized against honest.
fn flush_folders(source: &Path, folders: &BTreeSet<PathBuf>) -> Result<()> {
    if !platform::SYNC_EACH_FILE {
        return platform::sync_batch(source)
            .with_context(|| format!("flushing {}", platform::shown_path(source)));
    }
    for dir in folders {
        match fsutil::sync_dir(dir) {
            Ok(()) => {}
            // Removed by someone else since.
            Err(_) if !dir.exists() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// Deflate may rewind and write the file again stored. Hash the bytes
// that actually went into the final entry, starting over on that rewind.
struct FirstSource<'a> {
    file: &'a mut File,
    hash: Sha256,
}

impl Read for FirstSource<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

impl Seek for FirstSource<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = self.file.seek(to)?;
        if pos != 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.hash.reset();
        Ok(pos)
    }
}

struct Run<'a> {
    places: &'a Places,
    journal: Journal,
    writer: Writer,
    method: Method,
    /// What encrypted entries are encrypted with, checked against the
    /// archive before this run began.
    password: Option<Password>,
    keep_free: u64,
    reserve: u64,
    stop: &'a AtomicBool,
    /// Sources this run left out of the archive, each with why.
    left: Vec<(String, String)>,
    /// A save that changes what the journal commits failed, and nothing
    /// says whether the journal on disk is the old one or the new one: a
    /// save can fail after the new journal is in place. The archive is not
    /// cut then. The next run reads whichever journal is there and cuts to
    /// that.
    unsure: bool,
}

/// One entry of a batch, written and not yet committed.
struct Pending {
    entry: journal::Entry,
    id: Identity,
    /// Why its source stays in the folder, once that is known.
    keep: Option<String>,
    /// The source was compared with the entry and holds the same bytes.
    same: bool,
    gone: bool,
}

/// Writes the folder entries, the central directory and the end records
/// after the last committed entry, from the journal, flushes them and
/// reads the index back. Returns the archive's length.
///
/// The central directory lists the folders ahead of what is in them.
/// Info-ZIP `unzip` goes by its order, and sets no permissions or time
/// on a folder it already made for a file inside it.
fn write_index(writer: &mut Writer, journal: &mut Journal) -> Result<u64> {
    writer.checkpoint = journal.checkpoint();
    writer.reposition()?;
    let (_, folders_at) = writer.mark();
    for f in &journal.folders {
        writer
            .add_dir(&Meta {
                name: &format!("{}/", f.name),
                mode: f.mode,
                mtime: journal::time(f.mtime),
            })
            .context("writing the archive's folder entries")?;
    }
    let len = writer
        .index(folders_at)
        .context("writing the archive's index")?;
    let archive = writer.file();
    archive.sync_all().context("flushing the archive to disk")?;
    verify_journal_index(archive, journal)?;
    if journal.paired {
        journal.index_hash = Some(held::stored_hash(archive, journal.committed_len, len)?);
    }
    Ok(len)
}

fn verify_journal_index(archive: &File, journal: &Journal) -> Result<()> {
    let expected: Vec<(&str, ArchiveKind)> = journal
        .folders
        .iter()
        .map(|f| (f.name.as_str(), ArchiveKind::Dir))
        .chain(journal.entries.iter().map(|e| {
            let kind = if e.link {
                ArchiveKind::Symlink
            } else {
                ArchiveKind::File
            };
            (e.name.as_str(), kind)
        }))
        .collect();
    super::verify_index(archive, &expected)?;
    if !journal.paired {
        verify_legacy_index(archive, journal)?;
    }
    Ok(())
}

/// The journal accounts for contiguous file records through committed_len.
/// Only folder headers can lie between that boundary and the directory.
fn verify_legacy_index(archive: &File, journal: &Journal) -> Result<()> {
    let mut zip = zip::ZipArchive::new(archive)?;
    let mut at = journal.committed_len;
    for (i, folder) in journal.folders.iter().enumerate() {
        let entry = zip.by_index_raw(i)?;
        let name = format!("{}/", folder.name);
        let record = Record::known(&Known {
            meta: Meta {
                name: &name,
                mode: folder.mode,
                mtime: journal::time(folder.mtime),
            },
            method: STORED,
            crc: 0,
            size: 0,
            compressed: 0,
            offset: at,
            zip64_sizes: journal.zip64,
            aes: false,
        });
        check_encoding(archive, &record, entry.central_header_start())?;
        let expected = Writer::local_header(&record, None)?;
        let mut header = vec![0; expected.len()];
        platform::read_exact_at(archive, &mut header, at)?;
        // DOS dates depend on the machine's local time zone.
        if header[..10] != expected[..10]
            || header[14..] != expected[14..]
            || entry.header_start() != at
            || entry.name_raw() != name.as_bytes()
            || entry.crc32() != 0
            || entry.size() != 0
            || entry.compressed_size() != 0
        {
            bail!("The folder header for {name} differs from the ZIP index or journal");
        }
        at = at
            .checked_add(header.len() as u64)
            .context("invalid folder offset")?;
    }
    if at != zip.central_directory_start() {
        bail!("The ZIP index does not follow the recorded entries");
    }
    for (i, e) in journal.entries.iter().enumerate() {
        let entry = zip.by_index_raw(journal.folders.len() + i)?;
        check_encoding(archive, &record(e), entry.central_header_start())?;
        if entry.header_start() != e.offset
            || entry.name_raw() != e.name.as_bytes()
            || entry.crc32() != e.crc
            || entry.size() != e.size
            || entry.compressed_size() != e.compressed
        {
            bail!("The ZIP index differs from the journal for {}", e.name);
        }
    }
    Ok(())
}

/// A ZIP reader can normalize encryption and compression when exposing
/// metadata. Compare the two on-disk fields with the writer's exact values.
fn check_encoding(file: &File, record: &Record, central: u64) -> Result<()> {
    let mut expected = [0; 4];
    expected[..2].copy_from_slice(&writer::flags(record).to_le_bytes());
    expected[2..].copy_from_slice(&writer::header_method(record).to_le_bytes());
    for (offset, field) in [(record.offset, 6), (central, 8)] {
        let mut actual = [0; 4];
        let at = offset
            .checked_add(field)
            .context("invalid ZIP header offset")?;
        platform::read_exact_at(file, &mut actual, at).context("reading ZIP flags and method")?;
        if actual != expected {
            bail!("The ZIP flags or compression method differ from the pack journal");
        }
    }
    Ok(())
}

fn entry_hash(file: &File, e: &journal::Entry, paired: bool) -> Result<[u8; 32]> {
    let end = read_header(file, e)?
        .checked_add(e.compressed)
        .context("invalid ZIP entry length")?;
    held::range_hash(file, e.offset, end, paired)
}

/// The work file stays open across a batch. Check the entry again at the
/// point its source can be released, then check the name after the read.
fn check_before_removal(
    file: &File,
    places: &Places,
    journal: &Journal,
    entry: &journal::Entry,
    expected: [u8; 32],
) -> Result<()> {
    let actual = entry_hash(file, entry, journal.paired)
        .with_context(|| format!("checking {} before removing its source", entry.name))?;
    if actual != expected
        || file
            .metadata()
            .context("checking the unfinished ZIP length")?
            .len()
            < journal.committed_len
    {
        bail!("The unfinished ZIP changed. Nothing more was removed");
    }
    if journal.paired {
        journal.check_continuity(&places.journal)?;
        journal.verify(file)?;
    }
    check_work_name(file, &places.work)
}

fn check_work_name(file: &File, path: &Path) -> Result<()> {
    let held = platform::file_identity(file).context("checking the open ZIP")?;
    let named = platform::path_identity(path)
        .with_context(|| format!("checking {}", platform::shown_path(path)))?;
    if (held.volume, held.file) != (named.volume, named.file) {
        bail!(
            "{} was replaced. Nothing more was removed",
            platform::shown_path(path)
        );
    }
    Ok(())
}

impl Run<'_> {
    fn save(&self) -> Result<()> {
        self.journal
            .save_with(&self.places.journal, Some(self.writer.file()))
    }

    /// Appends to the journal what it holds from `from` on (see
    /// [`Journal::append_with`]).
    fn append(&self, from: (usize, usize)) -> Result<()> {
        self.journal
            .append_with(&self.places.journal, from, Some(self.writer.file()))
    }

    /// Drops whatever was written past the last commit, unless a failed
    /// save left it unknown where that is.
    fn cut_back(&mut self) {
        if self.unsure
            || (self.journal.paired && self.journal.check_continuity(&self.places.journal).is_err())
        {
            return;
        }
        let mark = (self.journal.committed_len, self.journal.entries.len());
        if self.writer.rewind(mark).is_ok()
            && let Ok(file) = self.writer.settle()
        {
            let _ = cut(file, &self.places.work, mark.0);
        }
    }

    // A crash can separate the durable commit from this cleanup. Repeat
    // it on resume before any committed source is removed.
    fn clear_first_entry(&self) -> Result<()> {
        let p = self.places;
        if chosen::first_entry(&p.archive, &p.source, &self.journal.id).is_some() {
            chosen::remember_pack(&p.archive, &p.source, &self.journal.id)?;
        }
        Ok(())
    }

    /// For every committed entry whose source is still in the folder,
    /// compares the two byte for byte and removes the source only if they
    /// are equal. This is what makes a journal that is wrong harmless: the
    /// worst it can do is have a file removed that the archive holds byte
    /// for byte.
    fn settle_committed(&mut self) -> Result<()> {
        let places = self.places;
        // Nothing is removed on the word of records that may only be in
        // memory: a power cut would take them, and the archive would be cut
        // back below files already gone.
        self.journal
            .make_durable(&places.journal, self.writer.file())?;
        if any_encrypted(&self.journal) {
            self.clear_first_entry()?;
        }
        crash_point("pack-after-durable");
        let source = &places.source;
        let archive = self.writer.settle()?;
        touch("settling", source, None);
        let mut real = RealFolders::new(source);
        let mut kept = Vec::new();
        let mut touched = BTreeSet::new();
        for e in &self.journal.entries {
            let path = source.join(name_path(&e.name));
            if !present(&path).unwrap_or(true) {
                continue;
            }
            let keep = |why: String, same: bool| Kept {
                name: e.name.clone(),
                why,
                same,
            };
            if !real.hold(&e.name) {
                kept.push(keep("its folder is now a link".into(), false));
                continue;
            }
            let expected = if self.journal.paired {
                e.stored_hash.context("missing ZIP entry checksum")?
            } else {
                // A legacy journal has no checkpoint. Bind this comparison
                // to the bytes in the open file for this removal only.
                entry_hash(archive, e, false)?
            };
            match compare(archive, e, &path, None, self.password.as_ref()).with_context(|| {
                format!(
                    "{} does not hold what its journal says. Nothing more was removed",
                    platform::shown_path(&places.work)
                )
            })? {
                Compared::Gone => {}
                Compared::Differs(why) => kept.push(keep(why, false)),
                Compared::Same(id) => {
                    // Removing one name of several frees nothing and would
                    // part the names for good, whichever run finds them.
                    let linked = fs::symlink_metadata(&path)
                        .ok()
                        .filter(fs::Metadata::is_file)
                        .is_some_and(|m| platform::names(&path, &m).is_ok_and(|n| n > 1));
                    if linked {
                        kept.push(keep("it has another hard link".into(), true));
                        continue;
                    }
                    check_before_removal(archive, places, &self.journal, e, expected)?;
                    match remove_source(source, &e.name, &id) {
                        Removal::Kept(why, same) => kept.push(keep(why, same)),
                        Removal::Removed => {
                            touched.extend(path.parent().map(Path::to_path_buf));
                            after_removal(archive);
                        }
                        Removal::Gone => {}
                    }
                }
            }
        }
        flush_folders(source, &touched)?;
        self.journal.kept = kept;
        self.writer.reposition()?;
        self.save()
    }

    /// Packs `todo`, a batch at a time, each sized against the space that
    /// is free at that moment.
    fn batches(&mut self, todo: &[Entry], progress: &mut Progress) -> Result<()> {
        let max_files = knob("HATCHZIP_BATCH_ENTRIES")
            .and_then(|n| n.parse().ok())
            .unwrap_or(BATCH_MAX_FILES);
        let mut next = 0;
        while next < todo.len() {
            if self.stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            let free = fsutil::available_space(self.places.folder())?;
            let budget = free
                .saturating_sub(self.keep_free)
                .saturating_sub(self.reserve);
            let (mut end, mut sum) = (next, 0u64);
            while end < todo.len() && end - next < max_files.max(1) {
                let most = worst(&todo[end], self.method, self.password.is_some());
                if sum.saturating_add(most) > budget || (end > next && sum + most > BATCH_MAX_BYTES)
                {
                    break;
                }
                sum += most;
                end += 1;
            }
            if end == next {
                let most = worst(&todo[next], self.method, self.password.is_some());
                let short = most
                    .saturating_add(self.reserve)
                    .saturating_add(self.keep_free)
                    .saturating_sub(free);
                // A drive that was filled to the last block may not have
                // given back what a dropped batch wrote (see `cut`).
                let held = held_past(&self.places.work, self.journal.committed_len);
                let what = format!(
                    "{} is free, and '{}' can take up to {} in the archive, besides {} for the \
                     archive's index and the journal and {} kept free.",
                    human(free),
                    todo[next].name,
                    human(most),
                    human(self.reserve),
                    human(self.keep_free)
                );
                if held > HELD_SLACK {
                    let more = match short.saturating_sub(held) {
                        0 => "a few megabytes".to_string(),
                        more => human(more),
                    };
                    return Err(NoSpace(anyhow!(
                        "{what} The drive is too full to give back the {} a dropped batch \
                         wrote. Free up {more} and run the same command again: that space is \
                         given back as the run starts. What is packed so far is kept",
                        human(held)
                    ))
                    .into());
                }
                return Err(NoSpace(anyhow!(
                    "{what} Free up {} and run the same command again; what is packed so far \
                     is kept. If removing files did not free their space, a snapshot of the \
                     drive may be holding them",
                    human(short)
                ))
                .into());
            }
            // One private record covers the first encrypted conversion
            // entry. After its commit the ZIP password is fixed.
            if self.first_conversion_batch() {
                end = next + 1;
            }
            self.batch(&todo[next..end], progress)?;
            next = end;
        }
        Ok(())
    }

    fn first_conversion_batch(&self) -> bool {
        self.password.is_some()
            && self.journal.entries.is_empty()
            && convert::is_packing(&self.places.archive, &self.places.source)
    }

    /// Writes one entry, or says why its source is left out. An error is
    /// the archive's, and ends the batch.
    fn add(&mut self, e: &Entry, read: &mut dyn FnMut(u64)) -> Result<Result<Identity, String>> {
        let source = &self.places.source;
        let stop = self.stop;
        let Some(listed) = &e.id else {
            return Ok(Err("it was not checked when the folder was listed".into()));
        };
        let meta = Meta {
            name: &e.name,
            mode: e.mode,
            mtime: e.mtime,
        };
        touch("listed", source, Some(&e.name));
        let changed = || Ok(Err("it changed since the folder was listed".to_string()));
        match &e.kind {
            Kind::Dir => Ok(Err("it is a folder".into())),
            Kind::Link(target) => {
                let now = fs::read_link(&e.path)
                    .ok()
                    .and_then(|t| platform::zip_link_target(&t));
                match platform::path_identity(&e.path) {
                    Ok(id) if id == *listed && now.as_deref() == Some(target) => {}
                    _ => return changed(),
                }
                self.writer
                    .add_link(&meta, target)
                    .with_context(|| format!("adding {}", platform::shown_path(&e.path)))?;
                Ok(Ok(*listed))
            }
            Kind::File(_) => {
                let mut src = match platform::open_source(&e.path) {
                    Ok(f) => f,
                    Err(err) => return Ok(Err(format!("it could not be opened: {err}"))),
                };
                match platform::file_identity(&src) {
                    Ok(id) if id == *listed => {}
                    _ => return changed(),
                }
                let listed = &platform::settled_identity(&src, *listed);
                let mark = self.writer.mark();
                touch("reading", source, Some(&e.name));
                let mut digest = None;
                let added = if self.first_conversion_batch() {
                    let mut input = FirstSource {
                        file: &mut src,
                        hash: Sha256::new(),
                    };
                    let result = self.writer.add_file(
                        &meta,
                        &mut input,
                        listed.size,
                        self.method,
                        stop,
                        read,
                    );
                    digest = Some(input.hash.finalize().into());
                    result
                } else {
                    self.writer
                        .add_file(&meta, &mut src, listed.size, self.method, stop, read)
                };
                if let Err(err) = added {
                    let inner = |err: &io::Error| err.get_ref().map(|i| i.is::<Changed>());
                    if inner(&err) == Some(true) {
                        self.writer.rewind(mark)?;
                        return Ok(Err("it changed while it was read".into()));
                    }
                    if err.get_ref().is_some_and(|i| i.is::<SourceRead>()) {
                        self.writer.rewind(mark)?;
                        return Ok(Err(format!("it could not be read: {err}")));
                    }
                    return Err(err)
                        .with_context(|| format!("adding {}", platform::shown_path(&e.path)));
                }
                // Still the same file, under the same name, as when it was
                // opened: nothing wrote to it and nothing took its place.
                let same = |id: io::Result<Identity>| id.is_ok_and(|id| id == *listed);
                if !same(platform::file_identity(&src)) || !same(platform::path_identity(&e.path)) {
                    self.writer.rewind(mark)?;
                    return Ok(Err("it changed while it was read".into()));
                }
                if let Some(hash) = digest {
                    let archive = self.writer.settle()?;
                    archive
                        .sync_all()
                        .context("flushing the first converted entry")?;
                    let work = platform::file_identity(archive)?;
                    chosen::remember_first(
                        &self.places.archive,
                        source,
                        &self.journal.id,
                        chosen::FirstEntry {
                            name: e.name.clone(),
                            source: hash,
                            stored: None,
                            work: Some(work),
                        },
                    )?;
                }
                Ok(Ok(*listed))
            }
        }
    }

    fn batch(&mut self, batch: &[Entry], progress: &mut Progress) -> Result<()> {
        let places = self.places;
        let source = &places.source;
        self.writer.checkpoint = self.journal.checkpoint();
        self.writer.reposition()?;
        let mut pending: Vec<Pending> = Vec::new();
        for e in batch {
            if self.stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            match self.add(e, &mut *progress.read)? {
                Err(why) => self.left.push((e.name.clone(), why)),
                Ok(id) => {
                    let r = self.writer.last().expect("an entry was just written");
                    pending.push(Pending {
                        entry: packed(e, r, id),
                        id,
                        keep: e.keep.map(str::to_owned),
                        same: false,
                        gone: false,
                    });
                    crash_point("pack-after-entry");
                }
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        crash_point("pack-after-compress");

        // The whole batch reaches the disk before anything vouches for it.
        let archive = self.writer.settle().context("writing the archive")?;
        archive.sync_all().context("flushing the archive to disk")?;
        crash_point("pack-after-flush");
        touch("flushed", source, None);

        for p in &mut pending {
            let path = source.join(name_path(&p.entry.name));
            let password = self.password.as_ref();
            p.entry.stored_hash = Some(entry_hash(archive, &p.entry, self.journal.paired)?);
            match compare(archive, &p.entry, &path, Some(&p.id), password).with_context(|| {
                "the archive did not read back as it was written, so the batch was dropped and \
                 nothing of it was removed"
            })? {
                Compared::Same(_) => p.same = true,
                Compared::Differs(why) => p.keep = Some(why),
                Compared::Gone => p.gone = true,
            }
        }
        crash_point("pack-after-verify");
        touch("verified", source, None);

        let before = (self.journal.committed_len, self.journal.entries.len());
        let (len, _) = self.writer.mark();
        self.journal.committed_len = len;
        self.journal
            .entries
            .extend(pending.iter().map(|p| p.entry.clone()));
        if let Err(e) = self.append((before.1, self.journal.kept.len())) {
            self.journal.committed_len = before.0;
            self.journal.entries.truncate(before.1);
            self.unsure = true;
            return Err(e);
        }
        if before.1 == 0 && pending.iter().any(|p| p.entry.encrypted) {
            self.clear_first_entry()?;
        }
        crash_point("pack-after-journal");
        touch("committed", source, None);
        if self.journal.paired {
            self.journal.check_continuity(&places.journal)?;
            self.journal.verify(self.writer.file())?;
        }

        let mut real = RealFolders::new(source);
        let mut touched = BTreeSet::new();
        let mut kept = Vec::new();
        for p in pending {
            let name = &p.entry.name;
            if p.gone {
                continue;
            }
            let (why, same) = match p.keep {
                Some(why) => (why, p.same),
                None if !real.hold(name) => ("its folder is now a link".into(), false),
                None => {
                    let path = source.join(name_path(name));
                    check_before_removal(
                        self.writer.file(),
                        places,
                        &self.journal,
                        &p.entry,
                        p.entry.stored_hash.context("missing ZIP entry checksum")?,
                    )?;
                    match remove_source(source, name, &p.id) {
                        Removal::Kept(why, same) => (why, same),
                        Removal::Removed => {
                            touched.extend(path.parent().map(Path::to_path_buf));
                            after_removal(self.writer.file());
                            continue;
                        }
                        Removal::Gone => continue,
                    }
                }
            };
            kept.push(Kept {
                name: p.entry.name,
                why,
                same,
            });
        }
        if !kept.is_empty() {
            let from = (self.journal.entries.len(), self.journal.kept.len());
            self.journal.kept.extend(kept);
            self.append(from)?;
        }
        flush_folders(source, &touched)?;
        crash_point("pack-after-folder-flush");
        (progress.committed)(len);
        Ok(())
    }

    /// Finishes the archive: the index, then the journal's word that only
    /// the name and the cleanup are left.
    fn finish_archive(&mut self, point: &str) -> Result<()> {
        let len = write_index(&mut self.writer, &mut self.journal)?;
        crash_point(&format!("{point}-after-index"));
        self.journal.done = true;
        self.journal.final_len = Some(len);
        if let Err(e) = self.save() {
            self.journal.done = false;
            self.journal.final_len = None;
            self.unsure = true;
            return Err(e);
        }
        crash_point(&format!("{point}-after-done"));
        Ok(())
    }
}

/// Gives the finished archive its name, with a rename that never replaces a
/// file, or finds that an earlier run already did.
fn name_archive(places: &Places, len: u64) -> Result<()> {
    match fs::symlink_metadata(&places.work) {
        Ok(m) if m.is_file() && m.len() == len => {}
        Ok(_) => bail!(
            "{} is not the {len} bytes this pack finished, so it was left alone. Nothing was \
             modified",
            platform::shown_path(&places.work)
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if fs::symlink_metadata(&places.archive).is_ok_and(|m| m.is_file() && m.len() == len) {
                return Ok(());
            }
            bail!(
                "the finished archive is missing: neither {} nor {} is the {len} bytes this \
                 pack wrote. Put it back and run the command again. Nothing was modified",
                platform::shown_path(&places.work),
                platform::shown_path(&places.archive)
            );
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("reading {}", platform::shown_path(&places.work)));
        }
    }
    match platform::rename_no_replace(&places.work, &places.archive) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
            "{} appeared while the folder was packed, and pack never overwrites a file. The \
             finished archive is {}; move the other file away and run the same command again \
             to give the archive its name",
            platform::shown_path(&places.archive),
            platform::shown_path(&places.work)
        ),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "renaming {} to {}",
                    platform::shown_path(&places.work),
                    platform::shown_path(&places.archive)
                )
            });
        }
    }
    fsutil::sync_dir(places.folder())
}

/// Removes the folders the run emptied, from the deepest up, and the folder
/// itself if nothing is left in it. A folder that holds anything stays, and
/// so does anything that is no longer a folder. A pack of some items leaves
/// the folder, and says whether every item is gone.
fn remove_folders(source: &Path, folders: &[Folder], items: Option<&[String]>) -> bool {
    // A folder is listed before what is inside it.
    for f in folders.iter().rev() {
        let path = source.join(name_path(&f.name));
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) && fs::remove_dir(&path).is_ok() {
            crash_point("pack-after-rmdir");
        }
    }
    if let Some(items) = items {
        return items
            .iter()
            .all(|item| fs::symlink_metadata(source.join(item)).is_err());
    }
    match fs::symlink_metadata(source) {
        Ok(m) => {
            let gone = m.is_dir() && fs::remove_dir(source).is_ok();
            if gone {
                crash_point("pack-after-rmdir");
            }
            gone
        }
        // A run killed after it removed the folder leaves the resume
        // nothing to remove, and the folder is just as gone.
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Every file and link still in the folder, or in the items a pack of some
/// took, by its path there.
fn remaining(source: &Path, items: Option<&[String]>) -> Vec<String> {
    fn walk(dir: &Path, rel: &mut Vec<String>, out: &mut Vec<String>) {
        let Ok(children) = fs::read_dir(dir) else {
            return;
        };
        let mut children: Vec<_> = children.flatten().collect();
        children.sort_by_key(fs::DirEntry::file_name);
        for child in children {
            rel.push(child.file_name().to_string_lossy().into_owned());
            if child.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&child.path(), rel, out);
            } else {
                out.push(rel.join("/"));
            }
            rel.pop();
        }
    }
    let mut out = Vec::new();
    let Some(items) = items else {
        walk(source, &mut Vec::new(), &mut out);
        return out;
    };
    for item in items {
        let path = source.join(item);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => walk(&path, &mut vec![item.clone()], &mut out),
            Ok(_) => out.push(item.clone()),
            Err(_) => {}
        }
    }
    out
}

fn forget(places: &Places) -> Result<()> {
    match fs::remove_file(&places.journal) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(e)
                .with_context(|| format!("removing {}", platform::shown_path(&places.journal)));
        }
        _ => {}
    }
    chosen::forget_pack(&places.archive);
    Ok(())
}

/// The last steps, which a resume repeats until they are all done: the
/// archive's name, the emptied folders, then the journal and the record.
fn complete(
    places: &Places,
    journal: &Journal,
    held: Option<File>,
    left: Vec<(String, String)>,
    free_before: u64,
) -> Result<Report> {
    let len = journal
        .final_len
        .context("the journal holds no final length")?;
    if journal.paired {
        journal.check_continuity(&places.journal)?;
    }
    if let Some(file) = &held {
        held::verify_file(file, journal)?;
    } else {
        held::verify_complete(places, journal)?;
    }
    name_archive(places, len)?;
    drop(held);
    crash_point("pack-after-rename");
    let folder_removed = remove_folders(&places.source, &journal.folders, journal.items.as_deref());
    let kept: Vec<(String, String)> = journal
        .kept
        .iter()
        .map(|k| (k.name.clone(), k.why.clone()))
        .collect();
    let known: HashSet<&str> = kept
        .iter()
        .chain(&left)
        .map(|(name, _)| name.as_str())
        .collect();
    let mut others: Vec<String> = remaining(&places.source, journal.items.as_deref())
        .into_iter()
        .filter(|name| !known.contains(name.as_str()))
        .collect();
    let others_count = others.len() as u64;
    others.truncate(100);
    let names = journal.entries.iter().map(|e| e.name.as_str());
    convert::note_packed(&places.archive, &places.source, names)?;
    crash_point("pack-before-forget");
    forget(places)?;
    Ok(Report {
        archive: places.archive.clone(),
        size: len,
        files: journal.entries.iter().filter(|e| !e.link).count() as u64,
        folders: journal.folders.len() as u64,
        links: journal.entries.iter().filter(|e| e.link).count() as u64,
        kept,
        left,
        others,
        others_count,
        folder_removed,
        items: journal.items.is_some(),
        free_before,
        free_after: fsutil::available_space(places.folder()).unwrap_or(0),
    })
}

/// Says what a failure left behind, in terms of what to do next.
fn explain(e: anyhow::Error) -> anyhow::Error {
    if e.is::<NoSpace>() {
        return e;
    }
    let full = e
        .chain()
        .filter_map(|c| c.downcast_ref::<io::Error>())
        .any(|io| io.kind() == io::ErrorKind::StorageFull);
    if full {
        return NoSpace(e.context(
            "the disk is full. The batch being packed was dropped and none of its files were \
             removed; what was packed before it is kept. Free up space and run the same \
             command again",
        ))
        .into();
    }
    e.context(
        "the pack stopped. What is packed so far is kept, and no file was removed that is not \
         in the archive; run the same command again to go on",
    )
}

fn stopped(e: &anyhow::Error) -> bool {
    e.is::<Stopped>()
        || e.chain()
            .filter_map(|c| c.downcast_ref::<io::Error>())
            .any(|io| io.get_ref().is_some_and(|i| i.is::<Stopped>()))
}

/// Refuses when another run holds `work` locked. Nothing is changed either
/// way; the lock taken to ask is let go at once.
fn refuse_if_held(work: &Path) -> Result<()> {
    match platform::open_existing_no_follow(work) {
        Ok(file) => lock(&file, work).map_err(|e| e.context("Nothing was modified")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("opening {}", platform::shown_path(work))),
    }
}

/// Why [`begin`] failed, and whether this run held the working file by
/// then. Only a run that held it may remove it: one that did not found it
/// locked by another run, whose archive it is.
struct Begin {
    error: anyhow::Error,
    held: bool,
}

/// Creates the archive under its working name and saves the journal that
/// names it, for a pack this computer has just recorded.
fn begin(places: &Places, mut journal: Journal) -> Result<(Journal, File), Begin> {
    let unheld = |error: anyhow::Error| Begin { error, held: false };
    let file = match platform::create_new_no_follow(&places.work) {
        Ok(file) => file,
        // Left empty by a run that stopped here; the plan checked.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let file = platform::open_existing_no_follow(&places.work)
                .with_context(|| format!("opening {}", platform::shown_path(&places.work)))
                .map_err(unheld)?;
            let len = file
                .metadata()
                .with_context(|| format!("reading {}", platform::shown_path(&places.work)))
                .map_err(unheld)?
                .len();
            if len != 0 {
                return Err(unheld(anyhow!(
                    "{} appeared since the folder was checked. Nothing was modified",
                    platform::shown_path(&places.work)
                )));
            }
            file
        }
        Err(e) => {
            return Err(unheld(anyhow::Error::from(e).context(format!(
                "creating {}",
                platform::shown_path(&places.work)
            ))));
        }
    };
    lock(&file, &places.work).map_err(unheld)?;
    let held = |error: anyhow::Error| Begin { error, held: true };
    fsutil::sync_dir(places.folder()).map_err(held)?;
    crash_point("pack-after-create");
    journal.paired = true;
    journal.save(&places.journal).map_err(held)?;
    crash_point("pack-after-start");
    Ok((journal, file))
}

/// Packs what the plan lists and removes each source once it is safely in
/// the archive, every file encrypted with `password` for a pack that
/// encrypts. Interrupted at any point, the same command goes on from the
/// journal, with the same password: one that is missing is
/// [`PasswordNeeded`], and one that does not decrypt what is committed is
/// [`WrongPassword`], both before anything is changed.
pub fn run(
    plan: Plan,
    password: Option<Password>,
    stop: &AtomicBool,
    progress: &mut Progress,
) -> Result<Outcome> {
    // A finished pack has only its name and cleanup left: a password given
    // to it is not needed, so not checked. One given to a pack in the clear
    // is refused, as nothing would be encrypted with it.
    let password = match password {
        Some(p) if plan.needs_password() || !plan.encrypted => Some(plan.pin_password(&p)?),
        Some(p) => Some(p),
        None if plan.needs_password() => return Err(PasswordNeeded.into()),
        None => None,
    };
    let places = Places {
        source: plan.source,
        archive: plan.archive,
        work: plan.work,
        journal: plan.journal,
    };
    let free_before = fsutil::available_space(places.folder())?;
    let (journal, file) = match plan.resume {
        Some(journal) if journal.done => {
            // Only the archive's name and the cleanup were left.
            let held = match platform::open_existing_no_follow(&places.work) {
                Ok(file) => {
                    lock(&file, &places.work)?;
                    Some(file)
                }
                Err(_) => None,
            };
            let report = complete(&places, &journal, held, Vec::new(), free_before)?;
            return Ok(Outcome::Finished(report));
        }
        Some(journal) => {
            let file = open_work(&places, &journal, password.as_ref())?;
            if first_conversion_entry(&journal).is_some() {
                // The old entry has been cut. A kill while rewriting it
                // must never leave a proof for the previous attempt.
                chosen::remember_pack(&places.archive, &places.source, &journal.id)?;
            }
            (journal, file)
        }
        None => {
            // Another run that holds the working file is between creating
            // it and saving its journal: its record and its file are its
            // own, so neither is touched.
            refuse_if_held(&places.work)?;
            let before = chosen::pack_record(&places.archive);
            if let Some((_, id)) = &before {
                journal::reclaim_snapshot(&places.journal, id)?;
            }
            // The record before anything a resume would act on, and the
            // archive before the journal that names it.
            let id = journal::new_id();
            chosen::remember_pack(&places.archive, &places.source, &id)?;
            crash_point("pack-after-record");
            let journal = Journal::new(
                id,
                (
                    &places.source,
                    plan.source_id.saved(&places.source, places.folder()),
                ),
                &places.archive,
                plan.method,
                plan.zip64,
                plan.encrypted,
                plan.folders.clone(),
                plan.own,
            );
            let journal = match &plan.items {
                Some(items) => journal.with_items(items.clone()),
                None => journal,
            };
            match begin(&places, journal) {
                Ok(begun) => begun,
                Err(Begin { error, held }) => {
                    if held && !present(&places.journal).unwrap_or(true) {
                        // Nothing was packed, and with no journal nothing
                        // ever will be under this record. The empty archive
                        // this run held goes too.
                        if fs::symlink_metadata(&places.work)
                            .is_ok_and(|m| m.is_file() && m.len() == 0)
                        {
                            let _ = fs::remove_file(&places.work);
                        }
                        chosen::forget_pack(&places.archive);
                    } else if !held {
                        // Someone else's file: give back the record this
                        // run wrote over, or take this run's away.
                        match before {
                            Some((source, id)) => {
                                let _ = chosen::remember_pack(&places.archive, &source, &id);
                            }
                            None => chosen::forget_pack(&places.archive),
                        }
                    }
                    return Err(error);
                }
            }
        }
    };
    let resumed = !journal.entries.is_empty();
    let records = journal.entries.iter().map(record).collect();
    let mut writer = Writer::resume(file, journal.committed_len, records, journal.zip64)
        .with_context(|| format!("opening {}", platform::shown_path(&places.work)))?;
    writer.protect(password.clone());
    let mut run = Run {
        places: &places,
        method: journal.method(),
        journal,
        writer,
        password,
        keep_free: plan.keep_free,
        reserve: plan.reserve,
        stop,
        left: Vec::new(),
        unsure: false,
    };
    // Folders that appeared since the run began get their entries too.
    if run.journal.folders.len() != plan.folders.len() {
        run.journal.folders = plan.folders;
        run.save()?;
    }
    let packed = (|| {
        if resumed {
            run.settle_committed()?;
        }
        run.batches(&plan.todo, progress)?;
        // A pack may end without a file and say so, with the folder there
        // to hold it. A conversion's ZIP has to be the whole archive.
        if let Some((name, why)) = run.left.first()
            && convert::is_packing(&places.archive, &places.source)
        {
            bail!(
                "{} could not be packed, and the ZIP is not finished without {}: {name}: {why}",
                match run.left.len() {
                    1 => "1 file".into(),
                    n => format!("{n} files"),
                },
                if run.left.len() == 1 { "it" } else { "them" },
            );
        }
        run.finish_archive("pack")
    })();
    if let Err(e) = packed {
        run.cut_back();
        if stopped(&e) {
            return Ok(Outcome::Paused);
        }
        return Err(explain(e));
    }
    let Run {
        journal,
        writer,
        left,
        ..
    } = run;
    let held = writer.into_file().ok();
    let report = complete(&places, &journal, held, left, free_before)?;
    Ok(Outcome::Finished(report))
}

/// Whether `path`, canonical when it was recorded, is still reached without
/// a link: it is a folder, or it is gone and the nearest folder above it
/// that exists still resolves to itself.
fn reached_as_before(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_dir() => return false,
        Ok(_) => return fs::canonicalize(path).is_ok_and(|real| fsutil::same_path(&real, path)),
        Err(_) => {}
    }
    path.ancestors()
        .skip(1)
        .find(|a| fs::symlink_metadata(a).is_ok())
        .is_some_and(|a| fs::canonicalize(a).is_ok_and(|real| fsutil::same_path(&real, a)))
}

/// What [`restore`] did.
pub struct Restored {
    /// The folder the files are back in.
    pub source: PathBuf,
    /// Entries that were in the archive and came back.
    pub entries: u64,
    /// Files that had changed in the folder after they were packed, so both
    /// are there now: the folder's own under its name, the archive's copy
    /// next to it under a numbered one.
    pub both: u64,
    /// Said by the extraction, if the folders could not all be set.
    pub warning: Option<String>,
}

pub enum RestoreOutcome {
    Finished(Restored),
    /// The extraction back was stopped; the same command goes on.
    Paused,
}

/// The places of the pack `archive` names: the archive itself, the file
/// that is there while it is packed, or its journal.
fn named(archive: &Path) -> Result<Places> {
    let given = std::path::absolute(archive)
        .with_context(|| format!("resolving {}", platform::shown_path(archive)))?;
    let (Some(name), Some(folder)) = (given.file_name(), given.parent()) else {
        bail!("{} is not an archive's name", platform::shown_path(archive));
    };
    let name = name.to_string_lossy();
    let name = [WORK_SUFFIX, JOURNAL_SUFFIX]
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .unwrap_or(&name);
    let folder = fs::canonicalize(folder)
        .with_context(|| format!("the folder {} does not exist", platform::shown_path(folder)))?;
    Ok(Places::of(Path::new(""), &folder.join(name)))
}

/// Ends a pack that committed nothing. Nothing was removed then, and
/// whatever the archive holds is a batch that never finished, unless the
/// journal is older than the archive, which [`refuse_stale`] tells.
fn discard_empty(places: &Places, journal: &Journal, password: Option<&Password>) -> Result<()> {
    match platform::open_existing_no_follow(&places.work) {
        Ok(file) => {
            lock(&file, &places.work)?;
            let len = file
                .metadata()
                .with_context(|| format!("reading {}", platform::shown_path(&places.work)))?
                .len();
            refuse_stale(&file, places, journal, len, password)?;
            fs::remove_file(&places.work)
                .with_context(|| format!("removing {}", platform::shown_path(&places.work)))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("opening {}", platform::shown_path(&places.work)));
        }
    }
    forget(places)
}

/// Makes the archive a complete ZIP of what the journal has committed:
/// cuts off an unfinished batch, writes the folder entries and the index,
/// reads the index back and journals `done`. With `settle`, every
/// committed file still in the folder is compared with the archive before
/// that and removed if it is the same, as a resume does.
#[allow(clippy::too_many_arguments)]
fn finish_as_it_is(
    places: &Places,
    journal: Journal,
    settle: bool,
    password: Option<&Password>,
    keep_free: u64,
    stop: &AtomicBool,
    point: &str,
) -> Result<Journal> {
    let file = open_work(places, &journal, password)?;
    let records = journal.entries.iter().map(record).collect();
    let writer = Writer::resume(file, journal.committed_len, records, journal.zip64)
        .with_context(|| format!("opening {}", platform::shown_path(&places.work)))?;
    let mut run = Run {
        places,
        method: journal.method(),
        journal,
        writer,
        password: password.cloned(),
        keep_free,
        reserve: 0,
        stop,
        left: Vec::new(),
        unsure: false,
    };
    if settle {
        run.settle_committed()?;
        crash_point(&format!("{point}-settled"));
    }
    run.finish_archive(point)?;
    Ok(run.journal)
}

/// The archive an interrupted pack of `source` was going into, as this
/// computer recorded starting it, while its journal is still there. A front
/// end that lets the person name the archive finds it here when they come
/// back to the folder, instead of planning a second pack beside it.
pub fn interrupted(source: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(source).ok()?;
    chosen::packing_into(&canonical)
        .into_iter()
        .find(|a| packs_from(a, source))
}

/// Whether the journal next to `archive` is a pack of the folder `source`
/// names now: the same path and the same folder, not one put at its path
/// since. What a front end checks before it acts on a journal it found
/// earlier.
pub fn packs_from(archive: &Path, source: &Path) -> bool {
    let (Ok(canonical), Ok(places)) = (fs::canonicalize(source), named(archive)) else {
        return false;
    };
    present(&places.journal).unwrap_or(false)
        && Journal::load(&places.journal).is_ok_and(|j| {
            fsutil::same_path(&j.source, &canonical) && j.source_id.is(&canonical, places.folder())
        })
}

/// Refuses a restore of a pack that encrypts without its password, or with
/// one that does not decrypt what it packed. One that encrypted nothing yet
/// needs none. Changes nothing.
/// Returns the password in the form the archive was encrypted with, which
/// the restore keeps to.
fn restore_password(
    places: &Places,
    journal: &Journal,
    password: Option<&Password>,
) -> Result<Option<Password>> {
    if !any_encrypted(journal) || journal.extracted {
        return Ok(password.cloned());
    }
    let Some(password) = password else {
        return Err(PasswordNeeded.into());
    };
    // Once its extraction began, the archive is shorter and its own journal
    // knows what is left; the extraction checks the password then.
    let at_work = !journal.done || present(&places.work)?;
    let named =
        !at_work && present(&places.archive)? && !present(&suffixed(&places.archive, ".hatchzip"))?;
    if !at_work && !named {
        return Ok(Some(password.clone()));
    }
    let file = if at_work {
        &places.work
    } else {
        &places.archive
    };
    check_password_in(file, &journal.entries, password).map(Some)
}

/// Checks `password` decrypts what the pack into `archive` packed, as
/// [`restore`] does before it changes anything, so a front end can ask
/// again before it starts.
pub fn check_restore_password(archive: &Path, password: &Password) -> Result<()> {
    let places = named(archive)?;
    let Some((journal, _)) = load_journal(&places)? else {
        return Ok(());
    };
    restore_password(&places, &journal, Some(password)).map(drop)
}

/// Whether the pack into `archive` holds encrypted files, so that putting
/// them back with [`restore`] needs the password.
pub fn protected(archive: &Path) -> bool {
    named(archive).ok().is_some_and(|places| {
        Journal::load(&places.journal)
            .is_ok_and(|j| needs_original_password(&j, &places.work) && !j.extracted)
    })
}

/// Whether a restore of the pack into `archive` was started and has not
/// completed: only finishing it, with [`restore`], goes on from there.
pub fn restoring(archive: &Path) -> bool {
    named(archive)
        .ok()
        .and_then(|places| Journal::load(&places.journal).ok())
        .is_some_and(|j| j.restoring)
}

/// What [`finish`] did.
pub struct Finished {
    pub archive: PathBuf,
    /// The archive's size.
    pub size: u64,
    /// Files and links in the archive.
    pub packed: u64,
    /// The folder the pack was taking them from, which was not touched.
    pub source: PathBuf,
}

/// Copy only verified, committed entries into a separate ZIP. The work
/// file, including any unreadable tail, and the journal stay intact.
pub fn salvage(archive: &Path, output: &Path, stop: &AtomicBool) -> Result<u64> {
    let places = named(archive)?;
    let output = in_real_folder(output).context("choose a new ZIP in an existing folder")?;
    if output == places.archive || output.try_exists()? {
        bail!("Choose a new ZIP name separate from the interrupted pack");
    }
    let mut input = platform::open_existing_no_follow(&places.work)
        .with_context(|| format!("opening {}", platform::shown_path(&places.work)))?;
    lock(&input, &places.work)?;
    let mut journal = Journal::load_with(&places.journal, Some(&input))?;
    if journal.restoring || journal.done || journal.entries.is_empty() {
        bail!("Salvage needs an unfinished pack with committed files");
    }
    if !journal.paired && any_encrypted(&journal) {
        bail!("This older encrypted pack cannot be verified without its password");
    }
    held::verify_prefix(&input, &journal)?;
    input.rewind()?;
    let folder = output.parent().context("missing destination folder")?;
    let temp = folder.join(format!(".{}.hatchzip-salvage", journal::new_id()));
    let mut copy = platform::create_new_no_follow(&temp)
        .with_context(|| format!("creating {}", platform::shown_path(&temp)))?;
    let created = platform::file_identity(&copy)?;
    let result = (|| -> Result<()> {
        let mut left = journal.committed_len;
        while left > 0 {
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            let n = io::copy(&mut (&mut input).take(left.min(1024 * 1024)), &mut copy)
                .context("copying committed ZIP entries")?;
            if n == 0 {
                bail!("The unfinished ZIP became shorter during salvage");
            }
            left -= n;
        }
        let records = journal.entries.iter().map(record).collect();
        let mut writer = Writer::resume(copy, journal.committed_len, records, journal.zip64)?;
        journal.work_inode = None;
        journal.final_len = Some(write_index(&mut writer, &mut journal)?);
        held::verify_file(writer.file(), &journal)?;
        check_work_name(writer.file(), &temp)?;
        drop(writer);
        platform::rename_no_replace(&temp, &output)
            .with_context(|| format!("publishing {}", platform::shown_path(&output)))?;
        Ok(())
    })();
    if result.is_err()
        && platform::path_identity(&temp)
            .is_ok_and(|id| (id.volume, id.file) == (created.volume, created.file))
    {
        let _ = fs::remove_file(&temp);
    }
    result?;
    fsutil::sync_dir(folder)?;
    Ok(journal.entries.len() as u64)
}

/// Stops a pack where it is and removes nothing: the archive becomes a
/// complete ZIP of the files packed so far, under its own name, and the
/// journal and the record go. Whatever is still in the folder stays there,
/// the files of the last batch included if they were not removed yet,
/// which are then in both places. It needs no record of the pack, so it is
/// the way on when that record is lost: nothing here follows the journal
/// to a file in any folder.
///
/// `into` names the folder the pack was taking files from, where it is now,
/// for a pack whose folder was moved: it is only looked at, to tell an
/// unfinished batch from files the journal does not record.
pub fn finish(archive: &Path, into: Option<&Path>, stop: &AtomicBool) -> Result<Finished> {
    finish_with_password(archive, into, None, stop)
}

/// Check an interrupted encrypted batch before discarding its uncommitted bytes.
pub fn finish_with_password(
    archive: &Path,
    into: Option<&Path>,
    password: Option<&Password>,
    stop: &AtomicBool,
) -> Result<Finished> {
    let mut places = named(archive)?;
    let Some((mut journal, recorded)) = load_journal(&places)? else {
        bail!(
            "{} is not being packed with --remove-sources (there is no {}), so there is nothing \
             to finish",
            platform::shown_path(&places.archive),
            platform::shown_path(&places.journal)
        );
    };
    if journal.restoring {
        return Err(being_restored(&places.archive));
    }
    places.source = match into {
        Some(into) => in_real_folder(into)
            .filter(|f| f.is_dir())
            .with_context(|| {
                format!(
                    "{} is not a folder. Nothing was modified",
                    platform::shown_path(into)
                )
            })?,
        None => journal.source.clone(),
    };
    let packed = journal.entries.len() as u64;
    if journal.entries.is_empty() && !journal.done {
        discard_empty(&places, &journal, password)?;
        return Ok(Finished {
            archive: places.archive,
            size: 0,
            packed: 0,
            source: places.source,
        });
    }
    if !journal.done {
        journal = finish_as_it_is(&places, journal, false, password, 0, stop, "pack-finish")?;
    }
    let size = journal
        .final_len
        .context("the journal holds no final length")?;
    held::verify_complete(&places, &journal)?;
    name_archive(&places, size)?;
    crash_point("pack-finish-named");
    if recorded {
        let names = journal.entries.iter().map(|e| e.name.as_str());
        convert::note_packed(&places.archive, &journal.source, names)?;
    }
    forget(&places)?;
    Ok(Finished {
        archive: places.archive,
        size,
        packed,
        source: places.source,
    })
}

/// Stops a pack for good and puts the files back: finishes the archive as
/// it is, with the entries committed so far, then extracts it in place into
/// the folder it was packed from, with the ordinary engine, its journal and
/// its resume. Run again after an interruption, it goes on where it was.
///
/// A pack this computer has no record of starting is only put back into a
/// folder the person names, `into`: the journal next to an archive proves
/// nothing about who put it there. Such a restore compares nothing with the
/// folder and removes nothing from it before the extraction, which itself
/// deletes and replaces nothing it finds (see `session::reconcile`).
///
/// A pack that encrypts needs its `password` until the files are back:
/// without it this is [`PasswordNeeded`], and with one that does not
/// decrypt the archive [`WrongPassword`], both before anything is changed.
/// [`protected`] says beforehand whether one is needed.
pub fn restore(
    archive: &Path,
    into: Option<&Path>,
    password: Option<&Password>,
    keep_free: u64,
    stop: &AtomicBool,
    progress: &mut dyn FnMut() -> crate::engine::Progress,
) -> Result<RestoreOutcome> {
    let mut places = named(archive)?;
    let archive = places.archive.clone();
    let Some((mut journal, recorded)) = load_journal(&places)? else {
        bail!(
            "{} is not being packed with --remove-sources (there is no {}), so there is nothing \
             to put back",
            platform::shown_path(&archive),
            platform::shown_path(&places.journal)
        );
    };
    match (recorded, into) {
        (true, None) => {}
        (true, Some(into)) => {
            let named = in_real_folder(into);
            if !named.is_some_and(|n| fsutil::same_path(&n, &journal.source)) {
                bail!(
                    "{} was packed from {}, and its files go back there. Leave --into out. \
                     Nothing was modified",
                    platform::shown_path(&archive),
                    platform::shown_path(&journal.source)
                );
            }
        }
        (false, None) => return Err(unrecorded(&places, &journal)),
        (false, Some(into)) => {
            let folder = in_real_folder(into).with_context(|| {
                format!(
                    "the folder {} is in does not exist. Nothing was modified",
                    platform::shown_path(into)
                )
            })?;
            // The person named both, so both are theirs to name: a drive
            // moved to another computer has other paths than the journal.
            journal.source = folder;
            journal.archive.clone_from(&archive);
            journal.adopted = true;
            if journal.id.is_empty() {
                journal.id = journal::new_id();
            }
        }
    }
    places.source = journal.source.clone();
    let password = restore_password(&places, &journal, password)?;
    let password = password.as_ref();
    // The files go back into the folder they were in. Whatever is at its
    // path must be that folder, reached the way it was: through a link the
    // files would land wherever it points, and the modes and times of the
    // folders there would be set.
    if !reached_as_before(&places.source) {
        bail!(
            "{} is not the folder that was packed any more: it, or a folder above it, is now a \
             link or a file. Nothing was put back through it and nothing was modified. Move \
             what is there away and run this command again; the folder is made again",
            platform::shown_path(&places.source)
        );
    }
    let entries = journal.entries.len() as u64;
    let mut both = 0;
    let mut warning = None;
    if !journal.extracted {
        let back;
        (journal, back) = put_back(
            journal, &places, recorded, password, keep_free, stop, progress,
        )?;
        match back {
            Back::Extracted { kept, said } => (both, warning) = (kept, said),
            Back::Empty => {
                return Ok(RestoreOutcome::Finished(Restored {
                    source: places.source,
                    entries: 0,
                    both: 0,
                    warning: None,
                }));
            }
            Back::Paused => return Ok(RestoreOutcome::Paused),
        }
        // Before the folders are set and the record goes: once the files
        // are back, the archive is gone and any of them may be moved or
        // deleted, so a run after this must not look for either.
        journal.extracted = true;
        journal.save(&places.journal)?;
    }
    crash_point("pack-restore-extracted");

    // Extraction sets the folders it creates. The ones that were still
    // there had files removed from them, which changed their times. The
    // folder that was packed is the one with no path of its own: it has no
    // entry in the archive, so the journal holds what it was. A folder the
    // person named for a pack with no record is theirs, and so is every
    // folder already in it: the journal that describes them proves nothing,
    // so only those the extraction created are set.
    let folders: Vec<crate::folders::Folder> = journal
        .folders
        .iter()
        .map(|f| crate::folders::Folder {
            path: name_path(&f.name),
            mode: Some(f.mode),
            mtime: f.mtime.map(|secs| (secs, 0)),
        })
        .chain(journal.own.map(|own| crate::folders::Folder {
            path: PathBuf::new(),
            mode: Some(own.mode),
            mtime: own.mtime.map(|secs| (secs, 0)),
        }))
        .collect();
    if !journal.adopted {
        match crate::folders::apply(&folders, &places.source) {
            Ok(kept) => {
                if let Some(w) = crate::folders::refused_warning(&kept, &places.source) {
                    warning.get_or_insert(w);
                }
            }
            Err(e) => {
                warning.get_or_insert(format!("{e:#}"));
            }
        }
    }
    forget(&places)?;
    crash_point("pack-restore-forgotten");
    Ok(RestoreOutcome::Finished(Restored {
        source: places.source,
        entries,
        both,
        warning,
    }))
}

/// How far [`put_back`] got.
enum Back {
    /// The files are back in the folder, `kept` of them next to a file of
    /// the person's, with what the extraction said if it could not set
    /// every folder.
    Extracted {
        kept: u64,
        said: Option<String>,
    },
    /// The pack had committed nothing, so there was nothing to put back.
    Empty,
    Paused,
}

/// Marks the pack as being restored, finishes its archive as it is and
/// extracts it back into the folder: everything [`restore`] does before
/// the folders' modes and times.
#[allow(clippy::too_many_arguments)]
fn put_back(
    mut journal: Journal,
    places: &Places,
    recorded: bool,
    password: Option<&Password>,
    keep_free: u64,
    stop: &AtomicBool,
    progress: &mut dyn FnMut() -> crate::engine::Progress,
) -> Result<(Journal, Back)> {
    use crate::session::{self, Output, State};

    // Looked at before the journal is marked, so a refusal changes nothing.
    if !journal.done
        && let Ok(file) = platform::open_existing_no_follow(&places.work)
        && let Ok(meta) = file.metadata()
    {
        refuse_stale(&file, places, &journal, meta.len(), password)?;
    }
    if !journal.restoring || !recorded {
        let path = if present(&places.work)? {
            &places.work
        } else {
            &places.archive
        };
        let file = if journal.paired
            && present(path)?
            && !present(&suffixed(&places.archive, ".hatchzip"))?
        {
            let f = platform::open_existing_no_follow(path)?;
            if journal.done {
                held::verify_file(&f, &journal)?;
            }
            Some(f)
        } else {
            None
        };
        journal.restoring = true;
        journal.save_with(&places.journal, file.as_ref())?;
    }
    crash_point("pack-restore-marked");

    if journal.entries.is_empty() && !journal.done {
        discard_empty(places, &journal, password)?;
        return Ok((journal, Back::Empty));
    }
    if recorded {
        convert::before_restore(&places.archive, &places.source)?;
    }
    if !journal.done {
        // With a record, the sources that are byte for byte in the archive
        // go here, since they are about to come back from it; the rest
        // collide and are kept. Without one, nothing in the folder is
        // looked at until the extraction, which removes nothing either
        // unless the archive holds it byte for byte.
        journal = finish_as_it_is(
            places,
            journal,
            recorded,
            password,
            keep_free,
            stop,
            "pack-restore",
        )?;
    }
    if !recorded {
        // From here on this computer vouches for the pack: the person
        // named its archive and its folder, and the archive is complete.
        chosen::remember_pack(&places.archive, &places.source, &journal.id)?;
        crash_point("pack-restore-recorded");
    }
    let len = journal
        .final_len
        .context("the journal holds no final length")?;
    let extracting = !present(&places.work)?
        && (present(&suffixed(&places.archive, ".hatchzip"))? || !present(&places.archive)?);
    // Once the extraction has begun, the archive is shorter than it was, or
    // gone, and its own journal says where it is.
    if !extracting {
        // Marking a restore does not start extraction. The original ZIP
        // must still be intact until the extraction journal takes over.
        held::verify_complete(places, &journal)?;
        name_archive(places, len)?;
    }
    crash_point("pack-restore-named");

    let (primary, paths) = session::locate(&places.archive)?;
    // The extraction takes a password as text, as it was typed, and tries
    // every form the check before this one tried, so it finds the form the
    // archive was encrypted with.
    let password_text = password.map(Password::text);
    let mut both = 0;
    let mut warning = None;
    if !present(&primary)? && !paths.exists() {
        // An extraction that completed removes the archive and its own
        // journal. So does someone moving the archive away, and then the
        // files are not back.
        let missing = journal
            .entries
            .iter()
            .filter(|e| !present(&places.source.join(name_path(&e.name))).unwrap_or(true))
            .count();
        if missing > 0 {
            bail!(
                "{} is missing, and {missing} of the {} files packed into it are not in {}. If \
                 it was moved, put it back and run this command again. Nothing was modified",
                platform::shown_path(&places.archive),
                journal.entries.len(),
                platform::shown_path(&places.source)
            );
        }
        // The journal may have been unlinked just before a kill. Finish
        // removing its side files only for the extraction recorded here.
        if recorded && chosen::chose(&primary, &places.source) {
            warning = paths.remove_shared(true)?;
        }
    } else {
        let reads = Arc::default();
        let fits = |plan: &session::SpacePlan| -> Result<()> {
            if plan.fits {
                return Ok(());
            }
            Err(NoSpace(anyhow!(
                "putting the files back needs {} free besides {} kept free, and {} is free. \
                 {} is a complete ZIP of the files packed; free up space and run the same \
                 command again",
                human(plan.needed),
                human(plan.keep_free),
                human(plan.free),
                platform::shown_path(&places.archive)
            ))
            .into())
        };
        // The folder is the person's, and they may be using it: the
        // extraction is a shared one, which deletes and replaces nothing it
        // finds there (see `session::reconcile`). A file that turns up at
        // an entry's path while its batch is written stops that batch, and
        // the next round finds it and keeps it.
        let mut rounds = 0;
        loop {
            let out = Output::Named(places.source.clone());
            let paths = crate::journal::Paths::for_archive(&primary);
            let opened = session::open_shared(&primary, &paths, out, password_text, &reads)?;
            let (job, mut j, fresh) = match opened {
                State::Orphan(mut j) => {
                    both = j.replace.as_ref().map_or(0, |r| r.both.len() as u64);
                    warning = crate::engine::finish_orphaned(&mut j, &paths)?.warning;
                    break;
                }
                State::Resume(job, j) => {
                    if !j.shared {
                        bail!(
                            "{} is being extracted by `hatchzip extract`, not put back by this \
                             command. Run that extraction again to complete it. Nothing was \
                             modified",
                            platform::shown_path(&places.archive)
                        );
                    }
                    // Its own part files, before the space is counted.
                    session::clear_uncommitted(&job, &j.output, None)?;
                    (job, j, false)
                }
                State::Fresh(mut job, out) => {
                    if job.storage.original_len() != len {
                        bail!(
                            "{} is not the {len} bytes this pack finished, so nothing was \
                             extracted from it",
                            platform::shown_path(&places.archive)
                        );
                    }
                    job.share();
                    fits(&session::plan(&job, &out, false, keep_free, false)?)?;
                    let j = session::begin_shared(&job, &paths, out)?;
                    crash_point("pack-restore-begun");
                    (job, j, true)
                }
            };
            // What is in the folder at the path of an entry: a file the
            // pack kept, or one that was put there since. Each is compared
            // with the archive, and none is deleted or written over unless
            // it holds the entry's bytes.
            both = session::reconcile(&job, &mut j, &paths, !journal.adopted)?;
            if !fresh {
                fits(&session::plan(&job, &j.output, true, keep_free, false)?)?;
            }
            let run = crate::engine::Run {
                job,
                journal: j,
                paths,
                stop,
                progress: progress(),
                keep_free,
            };
            match run.execute() {
                // A shared run never saves damaged entries, so its
                // warning is all there is to tell.
                Ok(crate::engine::Outcome::Finished(done)) => {
                    warning = done.warning;
                    break;
                }
                Ok(crate::engine::Outcome::Paused) => return Ok((journal, Back::Paused)),
                Err(e) if e.is::<crate::engine::InTheWay>() && rounds < 16 => rounds += 1,
                Err(e) => return Err(e),
            }
        }
    }
    let back = Back::Extracted {
        kept: both,
        said: warning,
    };
    Ok((journal, back))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip64_local(name: &[u8], compressed: u64, size: u64) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        h.extend_from_slice(&45u16.to_le_bytes());
        h.extend_from_slice(&writer::FLAGS.to_le_bytes());
        h.extend_from_slice(&[0u8; 10]);
        h.extend_from_slice(&u32::MAX.to_le_bytes());
        h.extend_from_slice(&u32::MAX.to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h.extend_from_slice(&20u16.to_le_bytes());
        h.extend_from_slice(name);
        h.extend_from_slice(&0x0001u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(&size.to_le_bytes());
        h.extend_from_slice(&compressed.to_le_bytes());
        h
    }

    #[test]
    fn refuse_stale_stops_at_unpatched_zip64_entry_and_handles_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("src");
        fs::create_dir(&source).unwrap();
        let nested = zip64_local(b"inner/only-inside.txt", 4, 4);
        fs::write(source.join("nested.zip"), &nested).unwrap();
        let archive = tmp.path().join("out.zip");
        let places = Places {
            source: source.clone(),
            archive: archive.clone(),
            work: tmp.path().join("out.zip.hatchzip-packing"),
            journal: tmp.path().join("out.zip.hatchzip-pack"),
        };
        let journal = Journal::new(
            "id".into(),
            (
                &source,
                FolderId::of(&source).unwrap().saved(&source, tmp.path()),
            ),
            &archive,
            crate::pack::Method::Store,
            true,
            false,
            Vec::new(),
            None,
        );

        let mut journal = journal;
        journal.paired = true;
        journal.save(&places.journal).unwrap();
        let first = |compressed, size| {
            let mut h = zip64_local(b"nested.zip", compressed, size);
            let start = h.len();
            super::super::continuity::extra(&mut h, journal.checkpoint().unwrap());
            let extra = (20 + h.len() - start) as u16;
            h[28..30].copy_from_slice(&extra.to_le_bytes());
            h
        };
        let mut work = first(0, nested.len() as u64);
        work[14..18].copy_from_slice(&writer::WRITING.to_le_bytes());
        work.extend_from_slice(&nested);
        fs::write(&places.work, &work).unwrap();
        let file = File::open(&places.work).unwrap();
        refuse_stale(&file, &places, &journal, work.len() as u64, None).unwrap();

        let overflow = first(u64::MAX, 1);
        fs::write(&places.work, &overflow).unwrap();
        let file = File::open(&places.work).unwrap();
        let err = refuse_stale(&file, &places, &journal, overflow.len() as u64, None).unwrap_err();
        assert!(
            err.to_string().contains("Invalid ZIP entry size"),
            "{err:#}"
        );

        // A journal with no record can say any length was committed. There is
        // nothing past one no file has.
        journal.committed_len = u64::MAX;
        check_tail(
            &file,
            &places,
            &journal,
            overflow.len() as u64,
            Tail::Folder(None),
        )
        .unwrap();
        assert!(refuse_stale(&file, &places, &journal, overflow.len() as u64, None).is_err());
    }
}
