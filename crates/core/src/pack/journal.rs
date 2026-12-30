//! The journal of a pack that removes its sources, `<archive>.hatchzip-pack`.
//!
//! It lists every entry the archive holds up to `committed_len`, which is
//! all a resume needs: the central directory is written from it at the end,
//! and whatever a crash left past `committed_len` is cut off. It is a
//! different file under a different name from the extraction journal, so no
//! build takes one for the other.
//!
//! Since version 2 the file is a JSON snapshot on its first line, replaced
//! atomically as the extraction journal is, followed by a log of records
//! appended as batches commit, each one framed by its length and a CRC-32
//! of its bytes. Rewriting the whole journal at every commit wrote bytes
//! that grew with the square of the number of files. A record that does not
//! check out was torn by a crash in the middle of its append, and it and
//! everything after it are ignored: nothing an append adds is acted on
//! until the append is flushed whole. Version 1 is the snapshot alone and is
//! still read.
//!
//! The journal of a pack that encrypts is version 3, so a build that can't
//! encrypt refuses it instead of packing the rest of the folder in the
//! clear. It says only that the entries are encrypted: nothing of the
//! password, nor anything derived from it, nor the CRC-32 of a file's
//! content, which AE-2 leaves out of the archive too. A resume asks for the
//! password again and checks it against the archive itself.

use std::cell::Cell;
use std::collections::HashSet;
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::writer::LOCAL_FIXED;
use super::{Method, continuity};
use crate::engine::crash_due;
use crate::platform::Identity;
use crate::{fsutil, platform};
use sha2::{Digest, Sha256};
use std::fs::File;

const KIND: &str = "hatchzip-pack";
const VERSION: u32 = 2;
/// The version of a journal whose entries are encrypted.
const ENCRYPTED_VERSION: u32 = 3;
/// The version of a journal that packs only some items of its folder,
/// encrypted or not. A build that does not know it would take the whole
/// folder for the pack's and remove what was never asked for.
const ITEMS_VERSION: u32 = 4;

fn version_of(encrypted: bool, items: bool) -> u32 {
    match (items, encrypted) {
        (true, _) => ITEMS_VERSION,
        (false, true) => ENCRYPTED_VERSION,
        (false, false) => VERSION,
    }
}

/// A record's length and its CRC-32, each 4 bytes, little endian.
const FRAME: usize = 8;

fn is_false(b: &bool) -> bool {
    !*b
}

/// A file or link whose bytes are in the archive below `committed_len`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Entry {
    /// The path in the archive, `/` between components.
    pub name: String,
    /// A symbolic link, its target the entry's data.
    #[serde(default, skip_serializing_if = "is_false")]
    pub link: bool,
    /// Where its local header starts.
    pub offset: u64,
    pub method: u16,
    pub compressed: u64,
    pub size: u64,
    pub crc: u32,
    pub mode: u32,
    /// Whole seconds from 1970, which is all a ZIP keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    /// The local header carries ZIP64 sizes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub zip64: bool,
    /// The data is encrypted (AE-2), and `crc` is zero, as in the archive.
    #[serde(default, skip_serializing_if = "is_false")]
    pub encrypted: bool,
    /// The source as it was when it was read. A record only: a resume
    /// compares bytes, never this.
    pub source: Identity,
    /// Paired packs bind each contiguous region of the committed prefix to
    /// its record, including the local header as well as compressed bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_hash: Option<[u8; 32]>,
}

/// A folder as it was before the run removed anything from it. Its entry is
/// written at the end, since removing files changes a folder's time.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Folder {
    pub name: String,
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
}

/// A committed entry whose source was left in the folder, and why.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Kept {
    pub name: String,
    pub why: String,
    /// When it was last compared, the source held exactly the entry's
    /// bytes, and it stayed for another reason, such as a second hard link.
    #[serde(default, skip_serializing_if = "is_false")]
    pub same: bool,
}

/// The packed folder's own permissions and time, which no entry of the
/// archive can hold: its entries are named from inside that folder.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Own {
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
}

/// Which folder a path names, whatever it is called: the file and the
/// volume, never the times, which change as files leave it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FolderId {
    pub file: u64,
    /// On Unix the device number, which a drive mounted again may have
    /// changed. Good for as long as a program runs; a journal keeps a
    /// [`SavedId`].
    pub volume: u64,
}

impl FolderId {
    /// The folder `path` names now, through every link on the way to it
    /// but not a link at the end.
    pub fn of(path: &Path) -> Result<Self> {
        let id =
            platform::path_identity(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(Self {
            file: id.file,
            volume: id.volume,
        })
    }

    /// This id, which is of the folder at `path`, for a journal in the
    /// folder `near`.
    pub(crate) fn saved(self, path: &Path, near: &Path) -> SavedId {
        SavedId {
            id: self,
            beside: self.beside(near),
            made: platform::made_at(path),
        }
    }

    /// The file number of `near`, if it is on this folder's volume.
    fn beside(self, near: &Path) -> Option<u64> {
        Self::of(near)
            .ok()
            .filter(|n| n.volume == self.volume)
            .map(|n| n.file)
    }
}

/// A [`FolderId`] in a journal, which may be read again after the drive was
/// mounted again under another device number.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub(crate) struct SavedId {
    #[serde(flatten)]
    pub id: FolderId,
    /// The file number of the folder the journal is in, if that is on the
    /// same volume. When both folders are found on one volume again, each
    /// with its own number, that volume is the same one under another
    /// number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    beside: Option<u64>,
    /// When the folder was made, where another one can get its file number
    /// once it is gone; see [`platform::made_at`]. Journals written before
    /// this hold none, and are followed by the numbers alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    made: Option<u64>,
}

impl SavedId {
    /// Whether `path` names this folder now, with its journal in `near`.
    pub fn is(&self, path: &Path, near: &Path) -> bool {
        let numbers = FolderId::of(path).is_ok_and(|now| {
            now == self.id
                || (now.file == self.id.file
                    && self.beside.is_some()
                    && now.beside(near) == self.beside)
        });
        let times = || self.made.zip(platform::made_at(path));
        numbers && times().is_none_or(|(then, now)| then == now)
    }
}

/// What a commit appends to the journal after its snapshot.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Record {
    /// One more entry is committed, and the archive is committed up to
    /// `committed_len`.
    Commit {
        committed_len: u64,
        entry: Entry,
    },
    Kept(Kept),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    kind: String,
    version: u32,
    /// Made up when the pack began and kept in this computer's record of it
    /// too, so the record vouches for this journal and for no other one
    /// that names the same archive and folder.
    #[serde(default)]
    pub id: String,
    /// The folder being packed, canonical.
    pub source: PathBuf,
    /// Which folder that was when the pack began. A resume goes on only in
    /// the same one: a path can come to name another folder, through a
    /// link put where a parent was.
    pub source_id: SavedId,
    /// The only items of the folder this pack takes, each a name directly
    /// in it, when it was given several: the folder itself stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<String>>,
    /// The folder itself as it was before anything was removed from it,
    /// for a restore to give back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<Own>,
    /// The archive's name once it is complete.
    pub archive: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_inode: Option<u64>,
    /// The first local header holds a journal checkpoint.
    #[serde(default, skip_serializing_if = "is_false")]
    pub paired: bool,
    #[serde(skip)]
    head: Cell<continuity::Head>,
    #[serde(skip)]
    hash: std::cell::RefCell<Sha256>,
    #[serde(skip)]
    continuity: Cell<Option<(Identity, u32)>>,
    method: String,
    level: u32,
    /// Every ZIP64 field is written, for the tests.
    #[serde(default, skip_serializing_if = "is_false")]
    pub zip64: bool,
    /// Every file is encrypted with a password, which a resume asks for.
    #[serde(default, skip_serializing_if = "is_false")]
    pub encrypted: bool,
    /// The archive's length after the last commit. Everything past it is an
    /// uncommitted batch, whose sources were never touched.
    pub committed_len: u64,
    pub entries: Vec<Entry>,
    pub folders: Vec<Folder>,
    #[serde(default)]
    pub kept: Vec<Kept>,
    /// The folder entries and the central directory are written and
    /// flushed, and the archive is `final_len` bytes. Only its name, the
    /// emptied folders and this journal are left.
    #[serde(default, skip_serializing_if = "is_false")]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_len: Option<u64>,
    /// Paired packs also bind the folder headers, directory and end records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_hash: Option<[u8; 32]>,
    /// `pack --restore` was started: the run only ends by putting the files
    /// back, never by packing more.
    #[serde(default, skip_serializing_if = "is_false")]
    pub restoring: bool,
    /// The restore puts the files back into a folder the person named,
    /// because this computer had no record of the pack. Nothing in that
    /// folder is the pack's to change, so the restore only adds to it:
    /// a file there that holds an entry's bytes stays as it is, and only
    /// folders the extraction creates get a mode and a time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub adopted: bool,
    /// The extraction back into the folder completed. From here on the
    /// archive is gone and the files are the folder's, so nothing is looked
    /// for any more: only the folders' modes and times and the record are
    /// left.
    #[serde(default, skip_serializing_if = "is_false")]
    pub extracted: bool,
    /// How long the file on disk is, snapshot and whole records, when this
    /// process last read or wrote it as version 2. Unknown after a write
    /// that failed, and for a version 1 file, which is never appended to:
    /// the next write replaces the file whole.
    #[serde(skip)]
    log_end: Cell<Option<u64>>,
    /// The load applied records from the log, which may not have reached
    /// the disk: a run killed before an append's flush returned, or one
    /// whose flush failed, leaves records a read finds and a power cut
    /// loses. See [`Journal::make_durable`].
    #[serde(skip)]
    replayed: Cell<bool>,
}

pub(super) fn secs(t: Option<SystemTime>) -> Option<i64> {
    t.and_then(fsutil::epoch_secs)
}

pub(super) fn time(secs: Option<i64>) -> Option<SystemTime> {
    secs.and_then(fsutil::from_epoch_secs)
}

/// Adds `record` to `out`, framed by its length and its CRC-32.
fn frame(out: &mut Vec<u8>, record: &Record) -> Result<()> {
    let start = out.len();
    out.extend_from_slice(&[0; FRAME]);
    serde_json::to_writer(&mut *out, record)?;
    let body = &out[start + FRAME..];
    let len = u32::try_from(body.len()).context("a journal record too large")?;
    let crc = crc32fast::hash(body);
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
    out[start + 4..start + FRAME].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// Where the body of a record whose frame starts at `at` lies, if that can
/// be said at all. A length so large the sum overflows is a torn frame, as
/// one that reaches past the end of the file is.
fn body_range(at: usize, len: usize) -> Option<std::ops::Range<usize>> {
    let start = at.checked_add(FRAME)?;
    Some(start..start.checked_add(len)?)
}

/// Lets the test suite have a save fail once the new journal is in place,
/// as it does when the flush of its folder fails after the rename:
/// `HATCHZIP_PACK_FAIL_SAVE=<n>` fails the save after `n` others. Debug
/// builds only.
fn fail_after_save(path: &Path) -> Result<()> {
    static SAVES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(nth) = super::knob("HATCHZIP_PACK_FAIL_SAVE").and_then(|n| n.parse::<u32>().ok())
    else {
        return Ok(());
    };
    if SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == nth {
        bail!(
            "saving {}: the test asked for this save to fail after it was written",
            path.display()
        );
    }
    Ok(())
}

fn snapshot_suffix(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    let tag = u128::from_le_bytes(digest[..16].try_into().unwrap());
    format!(".{tag:032x}.tmp")
}

/// The private run record survives a kill even before the first journal
/// rename. Only reclaim the exact temporary name that run reserved.
pub(super) fn reclaim_snapshot(path: &Path, id: &str) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(snapshot_suffix(id));
    let tmp = PathBuf::from(tmp);
    let mut file = match platform::open_read_no_follow(&tmp) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("checking {}", tmp.display())),
    };
    let encoded = serde_json::to_string(id)?;
    let mut prefix = Vec::new();
    Read::by_ref(&mut file)
        .take(128 + encoded.len() as u64)
        .read_to_end(&mut prefix)?;
    drop(file);
    let ours = [VERSION, ENCRYPTED_VERSION, ITEMS_VERSION]
        .into_iter()
        .any(|version| {
            let head = format!(r#"{{"kind":"{KIND}","version":{version},"id":{encoded},"#);
            prefix.starts_with(head.as_bytes()) || head.as_bytes().starts_with(&prefix)
        });
    if ours {
        std::fs::remove_file(&tmp).with_context(|| format!("removing {}", tmp.display()))?;
    }
    Ok(())
}

/// A new id for a pack: 128 bits from the system's random source, by way of
/// the keys the standard library seeds its hashers with.
pub(crate) fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let part = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

/// Whether `name` is a path a journal may name: components below the source
/// folder and nothing else, as the walk writes them.
pub(super) fn inside(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

const TAIL: usize = 4096;

fn journal_stamp(file: &mut std::fs::File) -> io::Result<(Identity, u32)> {
    let id = platform::settled_identity(file, platform::file_identity(file)?);
    let mut buf = [0; TAIL];
    let n = id.size.min(TAIL as u64) as usize;
    file.seek(SeekFrom::Start(id.size - n as u64))?;
    file.read_exact(&mut buf[..n])?;
    Ok((id, crc32fast::hash(&buf[..n])))
}

impl Journal {
    pub fn check_continuity(&self, path: &Path) -> Result<Identity> {
        let id = platform::path_identity(path)?;
        if self.continuity.get().map(|s| s.0) != Some(id) {
            bail!("The pack journal changed. Put the original back before continuing");
        }
        Ok(id)
    }

    /// The pack takes only `items` of its folder, each a name directly in
    /// it, and leaves the folder itself.
    pub fn with_items(mut self, items: Vec<String>) -> Self {
        self.version = version_of(self.encrypted, true);
        self.items = Some(items);
        self
    }

    /// `source` is the folder's canonical path and which folder it is.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        (source, source_id): (&Path, SavedId),
        archive: &Path,
        method: Method,
        zip64: bool,
        encrypted: bool,
        folders: Vec<Folder>,
        own: Option<Own>,
    ) -> Self {
        let (method, level) = match method {
            Method::Store => ("store", 0),
            Method::Deflate(level) => ("deflate", level),
        };
        Self {
            kind: KIND.into(),
            version: version_of(encrypted, false),
            id,
            items: None,
            own,
            source: source.to_path_buf(),
            source_id,
            archive: archive.to_path_buf(),
            work_inode: None,
            paired: false,
            head: Cell::default(),
            hash: Default::default(),
            continuity: Cell::new(None),
            method: method.into(),
            level,
            zip64,
            encrypted,
            committed_len: 0,
            entries: Vec::new(),
            folders,
            kept: Vec::new(),
            done: false,
            final_len: None,
            index_hash: None,
            restoring: false,
            adopted: false,
            extracted: false,
            log_end: Cell::new(None),
            replayed: Cell::new(false),
        }
    }

    /// The method the run started with, which a resume goes on with.
    pub fn method(&self) -> Method {
        match self.method.as_str() {
            "store" => Method::Store,
            _ => Method::Deflate(self.level),
        }
    }

    /// Replaces the journal whole with a snapshot of this one, which drops
    /// the records appended to the old one.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_with(path, None)
    }

    pub fn checkpoint(&self) -> Option<continuity::Head> {
        self.paired.then(|| self.head.get())
    }

    pub fn verify(&self, file: &File) -> Result<()> {
        if self.paired && continuity::has_header(file)? {
            continuity::check(file, self.head.get())?;
        }
        Ok(())
    }

    fn prepare<'a>(
        &self,
        file: Option<&'a File>,
        hash: &Sha256,
        len: u64,
    ) -> Result<(continuity::Head, Option<continuity::Pending<'a>>)> {
        let old = self.head.get();
        let next = continuity::Head {
            generation: old
                .generation
                .checked_add(1)
                .context("journal generation overflow")?,
            len,
            hash: hash.clone().finalize().into(),
        };
        let pending = if self.paired
            && let Some(file) = file
            && continuity::has_header(file)?
        {
            Some(continuity::Pending::prepare(file, old, next)?)
        } else {
            None
        };
        Ok((next, pending))
    }

    pub fn save_with(&self, path: &Path, file: Option<&File>) -> Result<()> {
        if self.paired && self.continuity.get().is_some() {
            self.check_continuity(path)?;
        }
        self.log_end.set(None);
        self.replayed.set(false);
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        let hash = Sha256::new().chain_update(&bytes);
        let (next, pending) = self.prepare(file, &hash, bytes.len() as u64)?;
        if self.paired || self.work_inode.is_some() {
            // Reuse a private name for this run. The id can come from an
            // external journal, so never put its text in a path.
            let suffix = snapshot_suffix(&self.id);
            reclaim_snapshot(path, &self.id)?;
            fsutil::write_atomic_with_suffix(path, &bytes, &suffix)?;
            let mut file = platform::open_read_no_follow(path)?;
            let stamp = journal_stamp(&mut file)?;
            if stamp.0.size != bytes.len() as u64
                || stamp.1 != crc32fast::hash(&bytes[bytes.len().saturating_sub(TAIL)..])
            {
                bail!("The pack journal changed while saving. Nothing more was removed");
            }
            self.continuity.set(Some(stamp));
        } else {
            fsutil::write_atomic(path, &bytes)
                .with_context(|| format!("saving {}", path.display()))?;
        }
        if let Some(pending) = pending {
            pending.commit()?;
        }
        self.head.set(next);
        self.hash.replace(hash);
        self.log_end.set(Some(bytes.len() as u64));
        fail_after_save(path)
    }

    /// Saves the journal whole if its load took anything from the log, so
    /// that what it commits is on the disk before anything is removed on
    /// its word. A record found by a read was not necessarily flushed.
    pub fn make_durable(&self, path: &Path, file: &File) -> Result<()> {
        if self.replayed.get() {
            self.save_with(path, Some(file))?;
        }
        Ok(())
    }

    /// Writes to the journal on disk what this one holds past what it held
    /// when it was last read or written: the entries from `entries[from.0]`
    /// on and the kept sources from `kept[from.1]` on. Every other change is
    /// a [`Journal::save`]. Returns once the records are flushed, and
    /// replaces the file whole instead when it does not know where the
    /// file's records end.
    #[cfg(test)]
    pub fn append(&self, path: &Path, from: (usize, usize)) -> Result<()> {
        self.append_with(path, from, None)
    }

    pub fn append_with(
        &self,
        path: &Path,
        from: (usize, usize),
        file: Option<&File>,
    ) -> Result<()> {
        let Some(end) = self.log_end.take() else {
            if self.work_inode.is_some() {
                bail!("Reopen the unfinished pack before committing another batch");
            }
            return self.save_with(path, file);
        };
        let mut bytes = Vec::new();
        let new = &self.entries[from.0..];
        for (i, e) in new.iter().enumerate() {
            // Each record commits the archive up to where the next entry
            // begins, so a resume that finds only the first records of a
            // batch cuts the archive after the last one it found.
            let committed_len = new
                .get(i + 1)
                .map_or(self.committed_len, |next| next.offset);
            frame(
                &mut bytes,
                &Record::Commit {
                    committed_len,
                    entry: e.clone(),
                },
            )?;
        }
        for k in &self.kept[from.1..] {
            frame(&mut bytes, &Record::Kept(k.clone()))?;
        }
        if self.paired {
            self.check_continuity(path)?;
        }
        let hash = self.hash.borrow().clone().chain_update(&bytes);
        let (next, pending) = self.prepare(file, &hash, end + bytes.len() as u64)?;
        let write = || -> io::Result<()> {
            let mut f = platform::open_existing_no_follow(path)?;
            if self.paired || self.work_inode.is_some() {
                let stamp = journal_stamp(&mut f)?;
                if Some(stamp) != self.continuity.get() || stamp.0.size != end {
                    return Err(io::Error::other(
                        "the pack journal was replaced or changed. Put the original back before continuing",
                    ));
                }
            }
            // A record torn by an earlier crash, which no load acted on,
            // is not left between the records that are and these.
            f.set_len(end)?;
            f.seek(SeekFrom::Start(end))?;
            if crash_due("pack-torn-record") {
                // Half of the append reaches the disk, as at a power cut
                // in the middle of it.
                f.write_all(&bytes[..bytes.len() / 2])?;
                f.sync_all()?;
                std::process::abort();
            }
            f.write_all(&bytes)?;
            f.sync_all()?;
            if self.paired || self.work_inode.is_some() {
                let stamp = journal_stamp(&mut f)?;
                if stamp.0.size != end + bytes.len() as u64
                    || platform::path_identity(path)? != stamp.0
                {
                    return Err(io::Error::other("the pack journal changed during commit"));
                }
                self.continuity.set(Some(stamp));
            }
            Ok(())
        };
        write().with_context(|| format!("saving {}", path.display()))?;
        if let Some(pending) = pending {
            pending.commit()?;
        }
        self.head.set(next);
        self.hash.replace(hash);
        self.log_end.set(Some(end + bytes.len() as u64));
        fail_after_save(path)
    }

    /// Reads a journal, never through a link, and refuses one that does not
    /// describe an archive pack wrote. Whether this computer started the
    /// pack is the caller's to check.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with(path, None)
    }

    // A caller holding the work file locked must read the checkpoint
    // through that handle. On Windows even our own second open cannot
    // read the locked bytes.
    pub fn load_with(path: &Path, locked: Option<&File>) -> Result<Self> {
        let mut bytes = Vec::new();
        let mut file = platform::open_read_no_follow(path)
            .with_context(|| format!("opening {}", path.display()))?;
        let before = platform::settled_identity(&file, platform::file_identity(&file)?);
        file.read_to_end(&mut bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        let unreadable = || {
            anyhow!(
                "{} is not a journal of a pack this version can read. Nothing was modified",
                path.display()
            )
        };
        // The snapshot ends at the first newline, which JSON written whole
        // never holds. Version 1 has no newline and nothing after it.
        let line = bytes.iter().position(|&b| b == b'\n');
        let snapshot = &bytes[..line.unwrap_or(bytes.len())];
        let head: serde_json::Value = serde_json::from_slice(snapshot).map_err(|_| unreadable())?;
        if head["kind"] != KIND {
            return Err(unreadable());
        }
        let version = head["version"].as_u64();
        if version.is_none_or(|v| v > ITEMS_VERSION.into()) {
            bail!(
                "{} was written by a newer version of HatchZip. Update HatchZip to go on with \
                 this pack. Nothing was modified",
                path.display()
            );
        }
        let mut journal: Self = serde_json::from_slice(snapshot).map_err(|_| unreadable())?;
        let disk_len = bytes.len();
        let opened;
        let archive = if let Some(file) = locked {
            continuity::has_header(file)?.then_some(file)
        } else if journal.paired || path.extension().is_some_and(|s| s == "hatchzip-pack") {
            opened = continuity::archive(path)?;
            opened.as_ref()
        } else {
            None
        };
        if journal.paired {
            let stamp = journal_stamp(&mut file)?;
            if before != stamp.0 {
                bail!("The journal changed while reading it. Reopen the pack");
            }
            journal.continuity.set(Some(stamp));
            journal.check_continuity(path)?;
            let generation = if let Some(file) = archive {
                continuity::recover(file, &mut bytes)?
            } else {
                1
            };
            let hash = Sha256::new().chain_update(&bytes);
            journal.head.set(continuity::Head {
                generation,
                len: bytes.len() as u64,
                hash: hash.clone().finalize().into(),
            });
            journal.hash.replace(hash);
        } else if let Some(file) = archive
            && continuity::position(file).is_ok()
        {
            bail!("The journal has no matching checkpoint. Nothing was cut");
        }
        let unlike = |why: String| {
            anyhow!(
                "{} does not describe an archive pack wrote ({why}). Nothing was modified",
                path.display()
            )
        };
        match (version, line) {
            (Some(1), Some(at)) if bytes[at..].iter().any(|b| !b.is_ascii_whitespace()) => {
                return Err(unreadable());
            }
            (Some(1), _) => {}
            (_, None) => {}
            (_, Some(at)) => {
                let end = journal.replay(&bytes, at + 1).map_err(unlike)?;
                journal.log_end.set(Some(end as u64));
                journal
                    .replayed
                    .set(end > at + 1 || disk_len != bytes.len());
                if disk_len != bytes.len() {
                    journal.log_end.set(None);
                }
            }
        }
        // The version says what the journal holds: version 1 is read as 2.
        journal.version = version_of(journal.encrypted, journal.items.is_some());
        let read_as = if version == Some(1) {
            Some(VERSION.into())
        } else {
            version
        };
        if read_as != Some(journal.version.into()) {
            return Err(unreadable());
        }
        journal.check().map_err(|why| {
            anyhow!(
                "{} does not describe an archive pack wrote ({why}). Nothing was modified",
                path.display()
            )
        })?;
        Ok(journal)
    }

    /// Applies the records from `at` on, up to the first that is torn.
    /// Returns where the whole records end.
    fn replay(&mut self, bytes: &[u8], mut at: usize) -> Result<usize, String> {
        while let Some(head) = at.checked_add(FRAME).and_then(|end| bytes.get(at..end)) {
            let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(head[4..].try_into().unwrap());
            let Some(range) = body_range(at, len) else {
                break;
            };
            let Some(body) = bytes.get(range.clone()) else {
                break;
            };
            // A torn append can leave zeros, which a length of 0 and the
            // CRC-32 of nothing would take for a record.
            if len == 0 || crc32fast::hash(body) != crc {
                break;
            }
            match serde_json::from_slice(body).map_err(|_| "a record it cannot read")? {
                Record::Commit {
                    committed_len,
                    entry,
                } => {
                    if committed_len < self.committed_len {
                        return Err("a commit that goes back".into());
                    }
                    self.committed_len = committed_len;
                    self.entries.push(entry);
                }
                Record::Kept(k) => self.kept.push(k),
            }
            at = range.end;
        }
        Ok(at)
    }

    fn check(&self) -> Result<(), String> {
        if !matches!(
            (self.method.as_str(), self.level),
            ("store", 0) | ("deflate", 1..=9)
        ) {
            return Err("an unknown method".into());
        }
        let mut names = HashSet::new();
        let mut end = 0u64;
        for e in &self.entries {
            if !inside(&e.name) {
                return Err(format!("the name '{}'", e.name));
            }
            if !names.insert(e.name.as_str()) {
                return Err(format!("'{}' listed twice", e.name));
            }
            // Every file of an encrypted pack is encrypted, and no link.
            if e.encrypted != (self.encrypted && !e.link) || (e.encrypted && e.crc != 0) {
                return Err(format!("the encryption of '{}'", e.name));
            }
            if e.offset < end {
                return Err(format!("'{}' overlaps the entry before it", e.name));
            }
            end = e
                .offset
                .checked_add(LOCAL_FIXED + e.name.len() as u64)
                .and_then(|n| n.checked_add(e.compressed))
                .ok_or_else(|| format!("the size of '{}'", e.name))?;
        }
        if end > self.committed_len {
            return Err("entries past the committed length".into());
        }
        if let Some(k) = self.kept.iter().find(|k| !names.contains(k.name.as_str())) {
            return Err(format!("'{}' kept but not packed", k.name));
        }
        let mut kept = HashSet::new();
        if let Some(k) = self.kept.iter().find(|k| !kept.insert(k.name.as_str())) {
            return Err(format!("'{}' kept twice", k.name));
        }
        for f in &self.folders {
            if !inside(&f.name) {
                return Err(format!("the folder name '{}'", f.name));
            }
            // A file and a folder cannot share a name, and a restore that
            // read one name twice would put back two things at one path.
            if !names.insert(f.name.as_str()) {
                return Err(format!("'{}' listed twice", f.name));
            }
        }
        if let Some(items) = &self.items {
            let mut seen = HashSet::new();
            if items.is_empty() {
                return Err("an empty list of items".into());
            }
            for item in items {
                if !inside(item) || item.contains('/') || !seen.insert(item.as_str()) {
                    return Err(format!("the item '{item}'"));
                }
            }
            // Every name the pack holds is inside one of its items.
            let top = |name: &str| name.split('/').next().map(str::to_owned);
            if let Some(n) = names
                .iter()
                .find(|n| top(n).is_none_or(|t| !seen.contains(t.as_str())))
            {
                return Err(format!("'{n}' is in none of the items"));
            }
        }
        if self.extracted && !(self.done && self.restoring) {
            return Err("an extraction back that was never started".into());
        }
        match (self.done, self.final_len) {
            (true, Some(len)) if len >= self.committed_len => Ok(()),
            (false, None) => Ok(()),
            _ => Err("a final length that does not fit".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, offset: u64, compressed: u64) -> Entry {
        Entry {
            name: name.into(),
            link: false,
            offset,
            method: 0,
            compressed,
            size: compressed,
            crc: 0,
            mode: 0o100644,
            mtime: Some(1_700_000_000),
            zip64: false,
            encrypted: false,
            stored_hash: None,
            source: Identity {
                size: compressed,
                mtime: (0, 0),
                ctime: (0, 0),
                file: 1,
                volume: 1,
            },
        }
    }

    fn journal() -> Journal {
        let mut j = Journal::new(
            new_id(),
            (
                Path::new("/data/site"),
                SavedId {
                    id: FolderId { file: 1, volume: 1 },
                    beside: None,
                    made: None,
                },
            ),
            Path::new("/data/site.zip"),
            Method::Deflate(6),
            false,
            false,
            vec![Folder {
                name: "docs".into(),
                mode: 0o40755,
                mtime: None,
            }],
            Some(Own {
                mode: 0o40700,
                mtime: Some(1_000_000_000),
            }),
        );
        j.entries.push(entry("a.txt", 0, 10));
        j.entries.push(entry("docs/b.txt", 100, 20));
        j.committed_len = 200;
        j
    }

    #[test]
    fn a_retried_snapshot_reuses_only_its_own_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip.hatchzip-pack");
        let mut j = journal();
        j.paired = true;
        j.save(&path).unwrap();
        let tmp = dir
            .path()
            .join(format!("a.zip.hatchzip-pack{}", snapshot_suffix(&j.id)));
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&tmp, &bytes[..bytes.len() / 2]).unwrap();
        j.save(&path).unwrap();
        assert!(!tmp.exists());
        std::fs::write(&tmp, b"unrelated").unwrap();
        assert!(j.save(&path).is_err());
        assert_eq!(std::fs::read(tmp).unwrap(), b"unrelated");
    }

    #[test]
    fn a_journal_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let j = journal();
        j.save(&path).unwrap();
        let back = Journal::load(&path).unwrap();
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.committed_len, 200);
        assert_eq!(back.method(), Method::Deflate(6));
        assert_eq!(back.folders, j.folders);
        // The folder's own permissions and time, and the id its record
        // holds too.
        assert_eq!(back.own, j.own);
        assert_eq!(back.id.len(), 32);
        assert_eq!(back.id, j.id);
        assert_ne!(new_id(), new_id());
    }

    #[test]
    fn a_folder_is_known_on_another_volume_only_beside_the_same_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (near, elsewhere) = (tmp.path().join("near"), tmp.path().join("elsewhere"));
        let (ours, other) = (near.join("ours"), near.join("other"));
        for d in [&near, &elsewhere, &ours, &other] {
            std::fs::create_dir(d).unwrap();
        }
        let id = FolderId::of(&ours).unwrap().saved(&ours, &near);
        assert!(id.is(&ours, &near));
        assert!(!id.is(&other, &near));
        let moved = SavedId {
            id: FolderId {
                volume: id.id.volume ^ 1,
                ..id.id
            },
            ..id
        };
        assert!(moved.is(&ours, &near));
        assert!(!moved.is(&other, &near));
        assert!(!moved.is(&ours, &elsewhere));
        // Journals written before this hold no second folder.
        let old = SavedId {
            beside: None,
            ..moved
        };
        assert!(!old.is(&ours, &near));
    }

    /// An encrypted pack's journal is version 3, which a build that can't
    /// encrypt refuses, and every file in it is encrypted with no CRC.
    #[test]
    fn an_encrypted_journal_is_version_3_and_holds_no_crc() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let mut j = journal();
        j.encrypted = true;
        j.version = ENCRYPTED_VERSION;
        for e in &mut j.entries {
            e.encrypted = true;
        }
        j.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\":3"), "{text}");
        assert!(Journal::load(&path).unwrap().encrypted);

        // A file left in the clear, or one with a CRC, is refused.
        j.entries[0].encrypted = false;
        j.save(&path).unwrap();
        let err = format!("{:#}", Journal::load(&path).err().unwrap());
        assert!(err.contains("the encryption of 'a.txt'"), "{err}");
        j.entries[0].encrypted = true;
        j.entries[1].crc = 7;
        j.save(&path).unwrap();
        let err = format!("{:#}", Journal::load(&path).err().unwrap());
        assert!(err.contains("the encryption of 'docs/b.txt'"), "{err}");

        // Version 2 that claims encryption was not written by pack.
        j.entries[1].crc = 0;
        j.version = VERSION;
        j.save(&path).unwrap();
        assert!(Journal::load(&path).is_err());
    }

    /// A journal can only name paths below the folder, entries that do not
    /// overlap, and nothing past the committed length.
    #[test]
    fn journals_that_describe_no_pack_are_refused() {
        type Change = Box<dyn Fn(&mut Journal)>;
        let cases: Vec<(&str, Change)> = vec![
            ("the name", Box::new(|j| j.entries[0].name = "../a".into())),
            (
                "the name",
                Box::new(|j| j.entries[0].name = "/etc/passwd".into()),
            ),
            ("the name", Box::new(|j| j.entries[0].name = "a//b".into())),
            ("the name", Box::new(|j| j.entries[0].name = "C:\\x".into())),
            (
                "listed twice",
                Box::new(|j| j.entries[1].name = "a.txt".into()),
            ),
            (
                "listed twice",
                Box::new(|j| {
                    let docs = j.folders[0].clone();
                    j.folders.push(docs);
                }),
            ),
            (
                "listed twice",
                Box::new(|j| j.folders[0].name = "a.txt".into()),
            ),
            ("overlaps", Box::new(|j| j.entries[1].offset = 20)),
            ("past the committed", Box::new(|j| j.committed_len = 120)),
            (
                "the folder name",
                Box::new(|j| j.folders[0].name = "..".into()),
            ),
            (
                "kept but not packed",
                Box::new(|j| {
                    j.kept.push(Kept {
                        name: "c.txt".into(),
                        why: String::new(),
                        same: false,
                    })
                }),
            ),
            (
                "kept twice",
                Box::new(|j| {
                    for _ in 0..2 {
                        j.kept.push(Kept {
                            name: "a.txt".into(),
                            why: String::new(),
                            same: false,
                        })
                    }
                }),
            ),
            ("final length", Box::new(|j| j.done = true)),
            ("unknown method", Box::new(|j| j.level = 12)),
        ];
        for (says, change) in cases {
            let mut j = journal();
            change(&mut j);
            let why = j.check().unwrap_err();
            assert!(why.contains(says), "expected '{says}' in '{why}'");
        }
        assert!(journal().check().is_ok());
    }

    /// Extraction's journal and anything from a newer build are not read.
    #[test]
    fn other_journals_are_not_taken_for_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.zip.hatchzip-pack");
        std::fs::write(&path, br#"{"version":3,"format":"zip","committed_len":0}"#).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("not a journal of a pack"));

        let mut newer = serde_json::to_value(journal()).unwrap();
        newer["version"] = (ITEMS_VERSION + 1).into();
        std::fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("newer version"));
    }

    /// A journal of some items is version 4 and reads back with them; one
    /// whose version and items disagree, or whose entries are in none of
    /// its items, is refused rather than read as a pack of the whole folder.
    #[test]
    fn a_journal_of_some_items_is_version_4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.zip.hatchzip-pack");
        let items = vec!["a.txt".to_string(), "docs".to_string()];
        let j = journal().with_items(items.clone());
        j.save(&path).unwrap();
        let back = Journal::load(&path).unwrap();
        assert_eq!(back.version, ITEMS_VERSION);
        assert_eq!(back.items.as_ref(), Some(&items));

        let unread = |value: serde_json::Value| {
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            Journal::load(&path).err().map(|e| format!("{e:#}"))
        };
        let mut plain = serde_json::to_value(journal().with_items(items.clone())).unwrap();
        plain["version"] = VERSION.into();
        assert!(unread(plain).is_some_and(|e| e.contains("not a journal of a pack")));
        let mut whole = serde_json::to_value(journal()).unwrap();
        whole["version"] = ITEMS_VERSION.into();
        assert!(unread(whole).is_some_and(|e| e.contains("not a journal of a pack")));
        let stray = serde_json::to_value(journal().with_items(vec!["docs".into()])).unwrap();
        assert!(unread(stray).is_some_and(|e| e.contains("in none of the items")));
        for bad in [
            vec![],
            vec!["a.txt".into(), "a.txt".into()],
            vec!["docs/a".into()],
        ] {
            let mut j = journal().with_items(vec!["a.txt".into(), "docs".into()]);
            j.items = Some(bad.clone());
            assert!(j.check().is_err(), "{bad:?} was taken");
        }
    }

    /// A journal saved with two entries, then a batch of two more appended.
    fn appended(path: &Path) -> Journal {
        let mut j = journal();
        j.save(path).unwrap();
        j.entries.push(entry("c.txt", 200, 30));
        j.entries.push(entry("d.txt", 300, 40));
        j.committed_len = 400;
        j.append(path, (2, 0)).unwrap();
        j
    }

    fn names(j: &Journal) -> Vec<&str> {
        j.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn appended_records_are_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let mut j = appended(&path);
        let saved = std::fs::read(&path).unwrap().len();
        // Kept sources are appended too, and a load knows where the
        // records end, so what it appends goes on from there.
        j.kept.push(Kept {
            name: "c.txt".into(),
            why: "it has another hard link".into(),
            same: true,
        });
        j.append(&path, (4, 0)).unwrap();
        let back = Journal::load(&path).unwrap();
        assert_eq!(names(&back), ["a.txt", "docs/b.txt", "c.txt", "d.txt"]);
        assert_eq!(back.committed_len, 400);
        assert_eq!(back.kept.len(), 1);
        assert!(std::fs::read(&path).unwrap().len() > saved);
        assert_eq!(
            back.log_end.get(),
            Some(std::fs::read(&path).unwrap().len() as u64)
        );
        // A save replaces the records with a snapshot that holds them.
        back.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(names(&Journal::load(&path).unwrap()).len(), 4);
    }

    /// A record cut short, or one whose bytes do not match its checksum, was
    /// torn by a crash: it and every record after it are ignored, and the
    /// archive is committed up to the last whole one.
    #[test]
    fn a_torn_record_and_what_follows_it_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        appended(&path);
        let whole = std::fs::read(&path).unwrap();
        let snapshot = whole.iter().position(|&b| b == b'\n').unwrap() + 1;
        let first = snapshot
            + FRAME
            + u32::from_le_bytes(whole[snapshot..snapshot + 4].try_into().unwrap()) as usize;

        type Tear = Box<dyn Fn(&mut Vec<u8>)>;
        let tears: Vec<(&str, Tear, usize)> = vec![
            ("cut in its body", Box::new(|b| b.truncate(b.len() - 3)), 3),
            (
                "cut in its frame",
                Box::new(move |b| b.truncate(first + 5)),
                3,
            ),
            (
                "a byte changed",
                Box::new(|b| {
                    let last = b.len() - 2;
                    b[last] ^= 1
                }),
                3,
            ),
            (
                "zeros after it",
                Box::new(|b| b.extend_from_slice(&[0; 64])),
                4,
            ),
            (
                "the first of two torn",
                Box::new(move |b| b[first - 2] ^= 1),
                2,
            ),
        ];
        for (how, tear, left) in tears {
            let mut bytes = whole.clone();
            tear(&mut bytes);
            std::fs::write(&path, &bytes).unwrap();
            let j = Journal::load(&path).unwrap_or_else(|e| panic!("{how}: {e:#}"));
            assert_eq!(j.entries.len(), left, "{how}");
            // The snapshot commits 200, and each record up to where the
            // next entry begins.
            let want = [200, 300, 400][left - 2];
            assert_eq!(j.committed_len, want, "{how}");
            // The next append goes where the whole records end, not after
            // the torn bytes.
            let mut j = j;
            j.entries.push(entry("e.txt", 500, 50));
            j.committed_len = 600;
            j.append(&path, (left, 0)).unwrap();
            let back = Journal::load(&path).unwrap();
            assert_eq!(back.entries.len(), left + 1, "{how}");
            assert_eq!(back.entries[left].name, "e.txt", "{how}");
            assert_eq!(back.committed_len, 600, "{how}");
        }
    }

    /// A whole record that names a commit before the one it follows, or
    /// cannot be read, is not a torn one, and the journal is refused.
    #[test]
    fn whole_records_that_make_no_sense_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let j = journal();
        j.save(&path).unwrap();
        let mut back = Vec::new();
        frame(
            &mut back,
            &Record::Commit {
                committed_len: 150,
                entry: entry("c.txt", 120, 10),
            },
        )
        .unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&back);
        std::fs::write(&path, &bytes).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("goes back"), "{e:#}");

        let body = b"{\"nonsense\":1}";
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - back.len());
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&crc32fast::hash(body).to_le_bytes());
        bytes.extend_from_slice(body);
        std::fs::write(&path, &bytes).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("cannot read"), "{e:#}");
    }

    /// A journal from before the log, version 1, loads as it is. The first
    /// write replaces it whole as version 2, never appends to it.
    #[test]
    fn a_version_1_journal_is_read_and_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let mut old = serde_json::to_value(journal()).unwrap();
        old["version"] = 1.into();
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let mut j = Journal::load(&path).unwrap();
        assert_eq!(names(&j), ["a.txt", "docs/b.txt"]);
        assert_eq!(j.log_end.get(), None);
        j.entries.push(entry("c.txt", 200, 30));
        j.committed_len = 300;
        j.append(&path, (2, 0)).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let head: serde_json::Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(head["version"], 2);
        assert_eq!(names(&Journal::load(&path).unwrap()).len(), 3);

        // Anything after a version 1 journal is not something it wrote.
        let mut bytes = serde_json::to_vec(&old).unwrap();
        bytes.extend_from_slice(b"\nxyz");
        std::fs::write(&path, &bytes).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("not a journal of a pack"));
    }

    /// A length near `u32::MAX`, as a damaged frame can hold, is a torn
    /// record, and the sums that place a body never wrap, which on a 32-bit
    /// system they could.
    #[test]
    fn a_length_that_reaches_past_any_file_is_a_torn_record() {
        assert_eq!(body_range(usize::MAX - 4, 1), None);
        assert_eq!(body_range(usize::MAX - FRAME - 2, 3), None);
        assert_eq!(body_range(10, 5), Some(18..23));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        appended(&path);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&[0xab; 4 + 64]);
        std::fs::write(&path, &bytes).unwrap();
        let j = Journal::load(&path).unwrap();
        assert_eq!(names(&j), ["a.txt", "docs/b.txt", "c.txt", "d.txt"]);
        assert_eq!(j.log_end.get(), Some(bytes.len() as u64 - 72));
    }

    /// A whole record that keeps a source no entry packed describes no pack,
    /// as the same in a snapshot does.
    #[test]
    fn a_kept_record_for_no_entry_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let mut j = appended(&path);
        j.kept.push(Kept {
            name: "nowhere.txt".into(),
            why: "it has another hard link".into(),
            same: true,
        });
        j.append(&path, (4, 0)).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(
            format!("{e:#}").contains("'nowhere.txt' kept but not packed"),
            "{e:#}"
        );
    }
}
