//! The archive's bytes, whether one file or a split set (`.001`, `.002`, ...,
//! RAR volumes, or a native split ZIP's `.z01`, ..., `.zip`), and the only
//! code allowed to shrink them.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};

use super::bound_volume::VolumeBinding;
use crate::platform;

#[derive(Clone, Debug)]
pub struct Part {
    pub path: PathBuf,
    /// Where this part begins in the joined archive.
    pub start: u64,
    /// The part's length before extraction started.
    pub len: u64,
}

/// Bytes from the end of the archive saved to a side file, served back at
/// their original offsets once the real ones are truncated away.
pub struct Tail {
    pub start: u64,
    pub bytes: Vec<u8>,
}

/// Bytes of an archive that something else holds too, so that freeing them
/// gives no space back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Shared {
    /// Until someone deletes the copy or the snapshot that holds them.
    pub lasting: u64,
    /// Until the system deletes the snapshots that hold them, which it
    /// normally does by itself when space runs short.
    pub snapshot: u64,
}

impl Shared {
    /// What of `file` something else holds. A file the system can't answer
    /// for counts as not shared.
    pub fn of(file: &File) -> Shared {
        let (mut lasting, mut snapshot) = (0, 0);
        // Lets a test have a snapshot, which it can't make.
        if cfg!(debug_assertions) && std::env::var_os("HATCHZIP_SNAPSHOT_ONLY").is_some() {
            snapshot = file.metadata().map_or(0, |m| m.len());
        } else {
            match platform::held_elsewhere(file) {
                Ok(platform::Held::Bytes(n)) => lasting = n,
                Ok(platform::Held::Snapshot(n)) => snapshot = n,
                _ => {}
            }
        }
        Shared { lasting, snapshot }
    }

    pub fn and(self, other: Shared) -> Shared {
        Shared {
            lasting: self.lasting + other.lasting,
            snapshot: self.snapshot + other.snapshot,
        }
    }
}

pub struct Storage {
    parts: Arc<[Part]>,
    /// The first part stays open and locked for the whole run, so two runs
    /// can't eat the same archive. Its reads, writes, cuts and punches go
    /// through this handle rather than its path, because an archive handed
    /// over as an open file ([`Self::open_held`]) may have no path that opens
    /// it again. RAR is the exception: its volume checks still open the first
    /// volume by name.
    /// Readers share it; a change takes it alone, since cutting on Windows
    /// moves the handle's position and so do reads there.
    first: Arc<RwLock<platform::Exclusive>>,
    /// Set for an extraction that keeps the archive. Every method that
    /// changes the archive's bytes refuses from then on, so a bug elsewhere
    /// can't cost the user an archive they asked to keep.
    whole: AtomicBool,
    reads: Arc<Reads>,
    sfv_checked: AtomicBool,
    selected_volumes: bool,
    // A kept set skips identification. Missing bindings alone do not tell
    // us whether a separate attempt to extract in place would fail.
    identification_attempted: bool,
    volume_bindings: Option<Vec<VolumeBinding>>,
    /// The file as it was when this opened it, for an archive of one file.
    /// A scan made from it can be reused only by an open that finds the
    /// file exactly so.
    identity: Option<platform::Identity>,
    /// Handed over open ([`Self::open_held`]). Its name is only what to call
    /// it: nothing opens or deletes a file by that name, and the end of an
    /// extraction empties it through the handle instead of deleting it.
    held: bool,
    /// For an archive handed over open for writing: see [`HeldClaim`].
    _claim: Option<HeldClaim>,
    /// For a split set handed over open ([`Self::open_held_parts`]), a
    /// descriptor of each volume after the first, `None` for one already
    /// emptied and deleted. Empty for an archive opened by path, whose
    /// other volumes are opened by their paths.
    later: Arc<[Option<File>]>,
    /// The claims on those volumes, as `_claim` is on the first.
    _later_claims: Vec<HeldClaim>,
    /// The volumes after the first this storage has emptied: see
    /// [`EmptiedVolumes`].
    emptied: Arc<EmptiedVolumes>,
    /// The front end says the archive handed over open is on storage whose
    /// file numbers last, where the file system can't tell: see
    /// [`Self::vouch_file_numbers`].
    numbers_vouched: AtomicBool,
    /// For a fresh run on an archive handed over open, the lock on its
    /// progress folder (`Paths::lock_run`), held for as long as the run.
    run_lock: Mutex<Option<platform::Exclusive>>,
    /// Handed over open for a run through a descriptor that only reads, as
    /// another app shares a document. Such a run only ever keeps the
    /// archive: [`Self::release_held`] leaves it protected.
    read_only: bool,
}

/// The volumes after the first of a split set handed over open that a run
/// emptied through descriptors the journal's identity check accepted, by
/// index in the set and file number. Only these are the run's to delete:
/// a descriptor the check turned away is never emptied or listed. Shared,
/// so a front end can read it while the run owns the storage.
#[derive(Debug, Default)]
pub struct EmptiedVolumes(Mutex<Vec<(usize, u64)>>);

impl From<Vec<(usize, u64)>> for EmptiedVolumes {
    fn from(list: Vec<(usize, u64)>) -> Self {
        Self(Mutex::new(list))
    }
}

impl EmptiedVolumes {
    fn note(&self, index: usize, file: u64) {
        let mut list = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !list.contains(&(index, file)) {
            list.push((index, file));
        }
    }

    fn has(&self, index: usize) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|&(i, _)| i == index)
    }

    /// Each emptied volume's index in the set (1 for the second volume)
    /// and file number, in the order they were emptied.
    pub fn list(&self) -> Vec<(usize, u64)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The files this process holds open for writing as handed-over archives,
/// by volume and file number. `flock` belongs to an open file, which every
/// copy of its descriptor shares, so a second run handed a copy of the same
/// one would take the lock again; this refuses it instead.
struct HeldClaim(u64, u64);

static HELD: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

impl HeldClaim {
    fn take(file: &File) -> io::Result<Self> {
        let id = platform::file_identity(file)?;
        let key = (id.volume, id.file);
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        if held.contains(&key) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        held.push(key);
        Ok(Self(key.0, key.1))
    }
}

impl Drop for HeldClaim {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|k| *k != (self.0, self.1));
    }
}

/// A watch job is bound to the download that settled and, on restart,
/// to one extraction journal. Later volumes are opened on demand.
#[derive(Debug)]
pub struct Watch {
    pub id: String,
    pub resume: bool,
    pub parts: std::collections::BTreeMap<PathBuf, platform::Identity>,
}

#[derive(Debug)]
pub struct DownloadChanged;

impl std::fmt::Display for DownloadChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("download changed while opening it")
    }
}
impl std::error::Error for DownloadChanged {}

impl Watch {
    pub(crate) fn has_part(&self, path: &Path) -> bool {
        self.part(path).is_some()
    }

    fn part(&self, path: &Path) -> Option<&platform::Identity> {
        self.parts.get(path).or_else(|| {
            self.parts
                .iter()
                .find(|(p, _)| crate::fsutil::same_path(p, path))
                .map(|(_, id)| id)
        })
    }

    fn matches(&self, path: &Path, id: platform::Identity) -> bool {
        self.part(path).is_some_and(|old| {
            old.file != 0
                && old.file == id.file
                && old.volume == id.volume
                && old.size == id.size
                && old.mtime == id.mtime
        })
    }

    fn check_file(&self, path: &Path, file: &File) -> io::Result<()> {
        if !self.matches(path, platform::file_identity(file)?) {
            return Err(io::Error::other(DownloadChanged));
        }
        Ok(())
    }

    pub(crate) fn check_path(&self, path: &Path) -> Result<()> {
        match platform::path_identity(path) {
            Ok(id) if self.matches(path, id) => Ok(()),
            Err(e) => Err(e).with_context(|| format!("identifying {}", path.display())),
            _ => Err(DownloadChanged.into()),
        }
    }
}

/// How much of the archive its readers have read. Opening a compressed tar
/// decodes all of it before anything else, which takes minutes for a large
/// one, so front ends show this from another thread while an archive opens.
#[derive(Debug, Default)]
pub struct Reads {
    pub(crate) watch: Option<Arc<Watch>>,
    pub done: AtomicU64,
    /// How much the current pass reads in all: the archive's length, or
    /// less when a resumed compressed tar is read from its resume point.
    pub total: AtomicU64,
    /// Reads that did not return what the archive holds: one the system
    /// failed, or one answered with zeros because a volume could not be
    /// opened or ended early. Opening a half-extracted archive counts some,
    /// reading past where it was cut. While a unit is decoded none are
    /// expected, so a run that sees one takes no decoding failure for damage.
    pub gaps: AtomicU64,
    /// What the last whole pass over a compressed tar measured. A front end
    /// that lists an archive and extracts it later hands this to the open
    /// that follows, which then does not decode the stream again.
    scanned: Mutex<Option<Arc<super::Scanned>>>,
    /// Whether a whole pass is kept in `scanned`. Off unless a front end
    /// that opens the same archive twice asks, since keeping it holds the
    /// entry list a second time.
    remember: AtomicBool,
    /// While above zero, every read goes to the disk rather than the
    /// system's cache: see [`Self::from_disk`].
    from_disk: AtomicUsize,
    /// How many times [`Self::from_disk`] was called, so a reader starts
    /// each pass from the disk afresh.
    passes: AtomicU64,
    /// Reads made while [`Self::from_disk`] held that the cache may have
    /// answered all the same: see [`Self::cache_answered`].
    cache_answered: AtomicU64,
    /// What a whole pass over a compressed tar may list and decode: see
    /// [`Budget`]. None unless a front end sets one.
    budget: Mutex<Option<Budget>>,
}

/// How much one whole pass over a compressed tar may list and decode, and
/// until when, before the open stops with [`super::OverBudget`]. A front end
/// that only shows what an archive holds sets one, so that a small archive
/// that decodes to millions of entries, or to terabytes, is turned away
/// quickly; one that extracts sets none.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub entries: usize,
    pub decoded: u64,
    pub until: Option<std::time::Instant>,
}

impl Budget {
    pub(crate) fn check(&self, entries: usize, decoded: u64) -> Result<()> {
        let reason = if entries > self.entries {
            "archive entry limit reached"
        } else if decoded > self.decoded {
            "archive byte limit reached"
        } else if self.until.is_some_and(|t| std::time::Instant::now() >= t) {
            "archive time limit reached"
        } else {
            return Ok(());
        };
        Err(super::OverBudget).context(reason)
    }
}

/// Reads go to the disk until this drops: see [`Reads::from_disk`].
pub struct FromDisk(Arc<Reads>);

impl Drop for FromDisk {
    fn drop(&mut self) {
        self.0.from_disk.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Reads {
    pub fn watching(watch: Arc<Watch>) -> Self {
        Self {
            watch: Some(watch),
            ..Self::default()
        }
    }

    /// Makes the whole passes over a compressed tar that use these reads
    /// available to a later open (see [`Self::scanned`]).
    pub fn remember_scans(&self) {
        self.remember.store(true, Ordering::Relaxed);
    }

    /// Limits the whole passes over a compressed tar that use these reads
    /// (see [`Budget`]).
    pub fn set_budget(&self, budget: Budget) {
        *self.budget.lock().unwrap_or_else(PoisonError::into_inner) = Some(budget);
    }

    pub(super) fn budget(&self) -> Option<Budget> {
        *self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn remembers(&self) -> bool {
        self.remember.load(Ordering::Relaxed)
    }

    pub fn scanned(&self) -> Option<Arc<super::Scanned>> {
        self.scanned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replaces what a later open may reuse; `None` forgets it. It is only
    /// used if the archive is then found unchanged (see [`super::Scanned`]).
    pub fn keep_scan(&self, scan: Option<Arc<super::Scanned>>) {
        *self.scanned.lock().unwrap_or_else(|e| e.into_inner()) = scan;
    }

    /// Has every reader of the archive read from the disk, past the system's
    /// cache, until what this returns drops. It is for the second decoding
    /// of an entry that failed, which has to see what the disk holds, not
    /// what a bad read left in the cache. Readers share these counts, so a
    /// unit decoded beside it in the same batch reads from the disk too for
    /// that time, which is slower but the same bytes.
    pub fn from_disk(self: &Arc<Self>) -> FromDisk {
        self.from_disk.fetch_add(1, Ordering::Relaxed);
        self.passes.fetch_add(1, Ordering::Relaxed);
        FromDisk(self.clone())
    }

    /// How many reads asked to go to the disk could not be made past the
    /// cache, on a network share or a FUSE file system, say (see
    /// `platform::Uncached`). A decoding that made any of them is no
    /// proof that the failure before it was not a misread the cache kept.
    pub fn cache_answered(&self) -> u64 {
        self.cache_answered.load(Ordering::Relaxed)
    }

    /// Whether [`Self::from_disk`] holds now.
    #[cfg(feature = "rar")]
    pub(super) fn to_disk(&self) -> bool {
        self.from_disk.load(Ordering::Relaxed) > 0
    }

    /// Counts in [`Self::cache_answered`] a decoding that read the archive
    /// through its own handles, which may have been answered by the cache.
    #[cfg(feature = "rar")]
    pub(super) fn count_cache_answered(&self) {
        self.cache_answered.fetch_add(1, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
    }

    /// The share of the pass read so far, if a pass is under way.
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total.load(Ordering::Relaxed);
        let done = self.done.load(Ordering::Relaxed);
        (total > 0).then(|| (done as f64 / total as f64).min(1.0))
    }
}

/// The error for a volume whose start in the joined archive is past what a
/// 64-bit offset holds. No real set gets there, so the parts are most likely
/// from different sets, or a length is wrong.
fn too_large(volume: &Path) -> String {
    format!(
        "the volumes up to {} add up to more than 16 EiB, which no archive reaches. Nothing \
         was modified. Check that the parts belong to one set",
        platform::shown_path(volume)
    )
}

impl Storage {
    /// Opens `path`, plus its sibling volumes if it is part of a split set.
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        Self::open_paths(volume_set(path, true)?, writable)
    }

    /// Opens `path` and the volumes of its split set that are there, for
    /// reading only: a split ZIP whose `.zip` never arrived is read as far
    /// as its `.zNN` parts go, for salvage.
    pub(crate) fn open_present(path: &Path) -> Result<Self> {
        Self::open_paths(volume_set(path, false)?, false)
    }

    /// An archive of one file that the caller already opened, called `name`
    /// in messages and in the journal. Nothing is opened by that name, so
    /// the file may have been renamed or have no path at all. `writable`
    /// needs `file` opened for reading and writing, and takes the same lock a
    /// run by path takes; split sets are only opened by path.
    pub fn open_held(file: &File, name: &Path, writable: bool) -> Result<Self> {
        held_len(file, name)?;
        Self::held(file, &[name.to_path_buf()], Vec::new(), writable, None)
    }

    /// [`Self::open_held`] for a split set: `first` is its first volume and
    /// `later` the others in order, each called by its entry in `names`.
    /// The caller worked out the order from the names ([`held_volume_names`]);
    /// nothing is opened by them.
    pub fn open_held_parts(
        first: &File,
        names: &[PathBuf],
        later: Vec<File>,
        writable: bool,
    ) -> Result<Self> {
        if names.len() != later.len() + 1 {
            bail!("each volume handed over needs a name. Nothing was modified");
        }
        held_len(first, &names[0])?;
        for (file, name) in later.iter().zip(&names[1..]) {
            held_len(file, name)?;
        }
        Self::held(
            first,
            names,
            later.into_iter().map(Some).collect(),
            writable,
            None,
        )
    }

    /// [`Self::open_held`] for an extraction that already began on `file`,
    /// whose length was `original` then. The caller has checked that it is
    /// the same file ([`crate::journal::HeldIdentity`]).
    /// For a split set, `later` holds the volumes after the first as
    /// [`Self::open_held_parts`] does, `None` for one emptied and deleted
    /// already; `recorded` is every volume's name and original length.
    pub(crate) fn reopen_held(
        file: &File,
        recorded: &[(PathBuf, u64)],
        later: Vec<Option<File>>,
        writable: bool,
    ) -> Result<Self> {
        held_len(file, &recorded[0].0)?;
        let names: Vec<PathBuf> = recorded.iter().map(|(n, _)| n.clone()).collect();
        let lens = recorded.iter().map(|(_, l)| *l).collect();
        Self::held(file, &names, later, writable, Some(lens))
    }

    /// The file number and a binding of the first bytes of each volume
    /// after the first, as [`Self::held_identity`] gives the first's.
    pub(crate) fn held_later_identities(&self) -> Result<Vec<(platform::Identity, VolumeBinding)>> {
        self.later
            .iter()
            .zip(self.parts.iter().skip(1))
            .map(|(file, part)| {
                let file = file.as_ref().context("a volume is missing")?;
                platform::file_identity(file)
                    .and_then(|id| Ok((id, VolumeBinding::capture(file)?)))
                    .with_context(|| format!("identifying {}", part.path.display()))
            })
            .collect()
    }

    /// The file and volume numbers of every volume handed over open, which
    /// no entry may be extracted onto.
    pub(crate) fn held_identities(&self) -> Vec<platform::Identity> {
        let first = platform::file_identity(&self.first()).ok();
        first
            .into_iter()
            .chain(
                self.later
                    .iter()
                    .flatten()
                    .filter_map(|f| platform::file_identity(f).ok()),
            )
            .collect()
    }

    /// Copies of the descriptors of the volumes after the first, for a
    /// split set handed over open.
    pub(crate) fn held_later(&self) -> io::Result<Vec<Option<File>>> {
        self.later
            .iter()
            .map(|f| f.as_ref().map(File::try_clone).transpose())
            .collect()
    }

    /// The volumes after the first this storage empties, for a front end
    /// that deletes them ([`EmptiedVolumes`]).
    pub fn emptied_volumes(&self) -> Arc<EmptiedVolumes> {
        self.emptied.clone()
    }

    /// The descriptor of volume `i`, for a split set handed over open.
    /// `None` when volumes are opened by path, or for the first volume.
    fn later_file(&self, i: usize) -> Option<io::Result<File>> {
        let file = self.later.get(i.checked_sub(1)?)?;
        Some(match file {
            Some(f) => f.try_clone(),
            None => Err(io::ErrorKind::NotFound.into()),
        })
    }

    /// What tells this file from another later: its file and volume
    /// numbers and a binding of its first bytes. Taken before anything is
    /// cut.
    pub(crate) fn held_identity(&self) -> Result<(platform::Identity, VolumeBinding)> {
        let first = self.first();
        let id = platform::file_identity(&first)
            .and_then(|id| Ok((id, VolumeBinding::capture(&first)?)))
            .with_context(|| format!("identifying {}", self.primary().display()))?;
        Ok(id)
    }

    /// The first volume's length now.
    pub(crate) fn first_len(&self) -> Result<u64> {
        Ok(self
            .first()
            .metadata()
            .with_context(|| format!("reading {}", self.primary().display()))?
            .len())
    }

    /// When the first volume was last modified. Freeing its space changes
    /// that, so it is only the archive's own date before a run cuts it.
    pub(super) fn modified(&self) -> Option<SystemTime> {
        self.first().metadata().ok()?.modified().ok()
    }

    /// Reads `buf.len()` bytes of the first volume at `offset`, as they are
    /// on disk, with no saved tail in the way.
    pub(crate) fn read_first_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        platform::read_exact_at(&self.first(), buf, offset)
            .with_context(|| format!("reading {}", self.primary().display()))
    }

    /// Whether the file system holding the first volume keeps its file
    /// number for as long as the file lives (see
    /// `platform::keeps_file_numbers`), `None` where it can't tell and the
    /// front end did not vouch for it ([`Self::vouch_file_numbers`]).
    pub(crate) fn keeps_file_numbers(&self) -> Result<Option<bool>> {
        // The test suite stands in for the file systems it has no disk of:
        // `HATCHZIP_HELD_FILE_NUMBERS=lost|unknown`.
        let knob = cfg!(debug_assertions)
            .then(|| std::env::var("HATCHZIP_HELD_FILE_NUMBERS").ok())
            .flatten();
        let found = match knob.as_deref() {
            Some("lost") => Some(false),
            Some("unknown") => None,
            _ => platform::keeps_file_numbers(&self.first())
                .with_context(|| format!("reading {}", self.primary().display()))?,
        };
        Ok(match found {
            None if self.numbers_vouched.load(Ordering::Relaxed) => Some(true),
            found => found,
        })
    }

    /// Says that this archive, handed over open, is on storage that keeps a
    /// file's number for as long as the file lives, where the file system
    /// can't tell: Android's own shared storage, which is served through
    /// FUSE as SD cards are. Only the front end knows which a document is
    /// on (`StorageVolume.isPrimary`). Without it an extraction in place is
    /// refused there.
    pub fn vouch_file_numbers(&self) {
        self.numbers_vouched.store(true, Ordering::Relaxed);
    }

    /// Keeps the lock on a held run's progress folder for as long as this
    /// storage lives.
    pub(crate) fn keep_run_lock(&self, lock: platform::Exclusive) {
        *self.run_lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(lock);
    }

    /// Truncates the first volume to the length it has, which changes no
    /// byte. For an archive handed over open that is about to be cut: a
    /// handle opened for writing may still be refused a cut by what serves
    /// it, and this finds out before anything is recorded or written.
    pub(crate) fn check_cuttable(&self) -> Result<()> {
        let first = self.first_alone();
        // The test suite stands in for a provider that refuses the cut:
        // `HATCHZIP_HELD_CUT_FAILS`.
        let refused =
            cfg!(debug_assertions) && std::env::var_os("HATCHZIP_HELD_CUT_FAILS").is_some();
        let cut = |file: &File, name: &Path| {
            file.metadata()
                .and_then(|m| match refused {
                    true => Err(io::ErrorKind::PermissionDenied.into()),
                    false => platform::set_len_now(file, m.len()),
                })
                .with_context(|| {
                    format!(
                        "{} cannot be shortened through the file it was handed over as. Extract \
                         it while keeping it. Nothing was modified",
                        name.display()
                    )
                })
        };
        cut(&first, self.primary())?;
        for (file, part) in self.later.iter().zip(self.parts.iter().skip(1)) {
            if let Some(file) = file {
                cut(file, &part.path)?;
            }
        }
        Ok(())
    }

    fn held(
        file: &File,
        names: &[PathBuf],
        later: Vec<Option<File>>,
        writable: bool,
        original: Option<Vec<u64>>,
    ) -> Result<Self> {
        let name = &names[0];
        // The run gets its own descriptor of the same open file, so the
        // caller's stays theirs to close, and a lock taken on one is held
        // by both.
        let own = file
            .try_clone()
            .with_context(|| format!("opening {}", name.display()))?;
        let (first, claim, read_only) = if writable {
            // Another descriptor of one open file shares its `flock`, so two
            // runs handed the same file in this process are told apart here.
            let claim = HeldClaim::take(&own).map_err(|e| in_use(e, name))?;
            // Locked first: until then another run may be cutting it.
            let first = platform::hold_exclusive(own).map_err(|e| in_use(e, name))?;
            // Asked of the handle, never by writing: a write of nothing
            // still changes the file's times, and could cut back what a
            // program still downloading it wrote meanwhile.
            let rw = platform::opened_for_writing(&first)
                .with_context(|| format!("reading how {} was opened", name.display()))?;
            (first, Some(claim), !rw)
        } else {
            (own.into(), None, false)
        };
        let mut later_claims = Vec::new();
        if writable {
            for (file, name) in later.iter().zip(&names[1..]) {
                let Some(file) = file else { continue };
                later_claims.push(HeldClaim::take(file).map_err(|e| in_use(e, name))?);
                let rw = platform::opened_for_writing(file)
                    .with_context(|| format!("reading how {} was opened", name.display()))?;
                if !rw {
                    bail!(
                        "{} was not opened for reading and writing. Nothing was modified",
                        name.display()
                    );
                }
            }
        }
        // Read once locked: until then another run may have been cutting it.
        let now = held_len(&first, name)?;
        let mut lens = Vec::with_capacity(names.len());
        lens.push(now);
        for (file, name) in later.iter().zip(&names[1..]) {
            lens.push(match file {
                Some(f) => held_len(f, name)?,
                None => 0,
            });
        }
        let lens = original.unwrap_or(lens);
        let mut parts = Vec::with_capacity(names.len());
        let mut start = 0u64;
        for (name, len) in names.iter().zip(lens) {
            let next = start.checked_add(len).with_context(|| too_large(name))?;
            parts.push(Part {
                path: name.clone(),
                start,
                len,
            });
            start = next;
        }
        let mut storage = Self::assemble(parts, first, true);
        storage._claim = claim;
        storage.read_only = read_only;
        storage.later = later.into();
        storage._later_claims = later_claims;
        // Kept whole until a run can tell this file from another one later:
        // see [`Self::release_held`].
        storage.protect();
        Ok(storage)
    }

    /// Lets a run change an archive handed over open for writing, which
    /// [`Self::held`] protects. Only once a later run can tell it is the
    /// same file: after `session::begin` recorded its identity, or after
    /// [`crate::journal::HeldIdentity::check`] accepted it for a resume.
    pub(crate) fn release_held(&self) {
        if self.held_for_a_run() && !self.read_only {
            self.whole.store(false, Ordering::Relaxed);
        }
    }

    /// Opens a split set whose volumes need not all be next to the first
    /// one: each file in `selected` stands for the volume whose name it has.
    /// A volume not given is looked for next to the first volume, then next
    /// to the last one given before it. A volume found nowhere before one
    /// that was given is a [`super::MissingVolume`], and nothing is opened.
    pub(crate) fn open_selected_volumes(
        primary: &Path,
        selected: &[PathBuf],
        writable: bool,
    ) -> Result<Self> {
        use std::collections::HashMap;

        if selected.is_empty() {
            return Self::open(primary, writable);
        }
        let primary = std::path::absolute(primary)?;
        let naming = VolumeNaming::of_first(&primary).with_context(|| {
            format!(
                "{} is not the first part of a split archive",
                primary.display()
            )
        })?;
        let mut choices = HashMap::with_capacity(selected.len());
        for path in selected {
            let path = std::path::absolute(path)?;
            path.file_name().context("Select a volume file")?;
            // Keyed by the name the volume has in the set, which a file
            // given in another case stands for where names ignore case.
            let name = naming
                .continuation(&path)
                .and_then(|i| match i {
                    usize::MAX => naming.last(),
                    i => naming.volume(i),
                })
                .and_then(|v| v.file_name().map(std::ffi::OsStr::to_os_string));
            let Some(name) = name else {
                bail!(
                    "{} is not a later volume of {}",
                    path.display(),
                    primary.display()
                );
            };
            if !path.is_file() {
                bail!("{} is not an available volume file", path.display());
            }
            // Recorded under the set's own spelling in case-insensitive
            // folders, as the journal keeps it. On case-sensitive folders,
            // keep the real on-disk filename (e.g. `Game.Zip` for `Game.Z01`).
            let path = if path.parent().is_some_and(crate::platform::ignores_case) {
                path.with_file_name(&name)
            } else {
                path
            };
            if let Some(earlier) = choices.insert(name, path.clone())
                && !crate::fsutil::same_path(&earlier, &path)
            {
                bail!(
                    "{} and {} are both given for the same volume. Give only one",
                    earlier.display(),
                    path.display()
                );
            }
        }

        // A volume not given is looked for in these folders.
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in std::iter::once(&primary)
            .chain(choices.values())
            .filter_map(|p| p.parent())
        {
            if !dirs.iter().any(|d| crate::fsutil::same_path(d, dir)) {
                dirs.push(dir.to_path_buf());
            }
        }
        // Where the volume named like `next` is: the file given for it, else
        // the one file of that name in those folders. Two files for one
        // volume would leave it to chance which one is extracted and deleted.
        fn find(
            next: &Path,
            choices: &mut HashMap<std::ffi::OsString, PathBuf>,
            dirs: &[PathBuf],
        ) -> Result<Option<PathBuf>> {
            let name = next.file_name().expect("a volume has a name");
            let mut found = choices.remove(name);
            for candidate in dirs.iter().map(|d| d.join(name)) {
                if !candidate.is_file() {
                    continue;
                }
                match &found {
                    None => found = Some(candidate),
                    Some(f) if crate::fsutil::same_path(f, &candidate) => {}
                    Some(f) => bail!(
                        "{} and {} are both named as one volume of this archive. Move one of \
                         them away. Nothing was modified",
                        f.display(),
                        candidate.display()
                    ),
                }
            }
            Ok(found)
        }

        let last = naming.last();
        let last_name = last
            .as_deref()
            .and_then(Path::file_name)
            .map(std::ffi::OsStr::to_os_string);
        let dir_listings: Vec<DirListing<'_>> = dirs.iter().map(|d| DirListing::read(d)).collect();
        let mut paths = vec![primary.clone()];
        while let Some(next) = naming.volume(paths.len()) {
            if let Some(path) = find(&next, &mut choices, &dirs)? {
                check_selected_rollover(&naming, &primary, &path, paths.len() + 1, &dir_listings)?;
                paths.push(path);
                continue;
            }
            let given_later = choices.keys().any(|name| last_name.as_ref() != Some(name));
            if given_later {
                return Err(super::MissingVolume::new(next).into());
            }
            break;
        }
        // A split ZIP ends with its `.zip`, which holds the index.
        if let Some(last) = last {
            let mut found = last_name.as_deref().and_then(|n| choices.remove(n));
            for cand_name in naming.last_candidates() {
                for candidate in dirs.iter().map(|d| d.join(&cand_name)) {
                    if !candidate.is_file() {
                        continue;
                    }
                    match &found {
                        None => found = Some(candidate),
                        Some(f) if crate::fsutil::same_path(f, &candidate) => {}
                        Some(f) => bail!(
                            "{} and {} are both named as one volume of this archive. Move one of \
                             them away. Nothing was modified",
                            f.display(),
                            candidate.display()
                        ),
                    }
                }
            }
            match found {
                Some(path) => paths.push(path),
                None => return Err(super::MissingVolume::new(last).into()),
            }
        }
        if !choices.is_empty() {
            bail!(
                "The volumes given do not all belong to {}",
                primary.display()
            );
        }
        Ok(Self::open_paths(paths, writable)?.with_volume_selection())
    }

    pub(crate) fn selected_volumes(&self) -> bool {
        self.selected_volumes
    }

    /// Refuses a split set holding a part that starts at or past `end`,
    /// where the format's own data says the archive ends. Such a file only
    /// has the set's name, like a leftover part of another download, and
    /// extracting would delete it with the rest.
    pub(crate) fn refuse_parts_past(&self, end: u64) -> Result<()> {
        if let Some(stray) = self.parts.iter().skip(1).find(|p| p.start >= end) {
            return Err(super::StrayVolume {
                path: stray.path.clone(),
                first: self.primary().to_path_buf(),
                data_after_end: false,
            }
            .into());
        }
        Ok(())
    }

    /// The name the volume after the last one would have, next to the first
    /// one, for a set whose names say nothing about how many there are. A
    /// split ZIP's names do: it ends with its `.zip`.
    pub(crate) fn volume_after_last(&self) -> Option<PathBuf> {
        let naming = VolumeNaming::of_first(self.primary())?;
        match naming.last() {
            Some(_) => None,
            None => naming.volume(self.parts.len()),
        }
    }

    pub(crate) fn with_volume_selection(mut self) -> Self {
        self.selected_volumes = true;
        self
    }

    pub(crate) fn identification_failed(&self) -> bool {
        self.identification_attempted && self.volume_bindings.is_none()
    }

    pub(crate) fn identify_volumes(&mut self) -> Result<()> {
        self.identification_attempted = true;
        let ids = self
            .parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                let id = if i == 0 {
                    VolumeBinding::capture(&self.first())
                } else {
                    platform::open_read_no_follow(&part.path)
                        .and_then(|f| VolumeBinding::capture(&f))
                };
                id.with_context(|| format!("identifying {}", part.path.display()))
            })
            .collect::<Result<_>>()?;
        self.volume_bindings = Some(ids);
        if let Err(error) = self.check_volume_prefix(self.original_len()) {
            self.volume_bindings = None;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn sample_kept_volumes(&self) -> Result<Vec<[u8; 32]>> {
        self.parts
            .iter()
            .map(|part| {
                File::open(&part.path)
                    .and_then(|file| super::bound_volume::kept_sample(&file, part.len))
                    .with_context(|| format!("checking the kept volume {}", part.path.display()))
            })
            .collect()
    }

    pub(crate) fn with_volume_bindings(mut self, ids: Vec<VolumeBinding>) -> Self {
        self.volume_bindings = Some(ids);
        self
    }

    pub(crate) fn volume_bindings(&self) -> Option<&[VolumeBinding]> {
        self.volume_bindings.as_deref()
    }

    /// Tells the volume bindings which bytes a restore writes over, with
    /// what was there, so each volume is still known as the original.
    pub(crate) fn note_overwritten(&self, undo: &[(u64, Vec<u8>)]) {
        for (part, binding) in self.parts.iter().zip(self.volume_bindings().unwrap_or(&[])) {
            binding.note_overwritten(part.start, part.len, undo);
        }
    }

    /// Volumes beyond the committed prefix may already have been removed.
    pub(crate) fn check_volume_prefix(&self, committed: u64) -> Result<()> {
        self.check_volume_lengths(committed, false)
    }

    fn check_volume_lengths(&self, committed: u64, restoring: bool) -> Result<()> {
        if let Some(bindings) = self.volume_bindings() {
            if bindings.len() != self.parts.len() || committed > self.original_len() {
                bail!("The recorded volumes do not match this extraction");
            }
            let last = self.parts.iter().rposition(|part| part.start < committed);
            for (i, (part, binding)) in self.parts.iter().zip(bindings).enumerate() {
                let needed = committed.saturating_sub(part.start).min(part.len);
                let appended = restoring && last == Some(i);
                let stable = if appended { needed } else { u64::MAX };
                let retired = (needed == 0 && i > 0).then_some(part.len);
                let length = original_volume_len(&part.path, binding, stable, retired);
                if needed > 0
                    && i > 0
                    && (matches!(length, Ok(None))
                        || length.as_ref().err().is_some_and(|error| {
                            error
                                .downcast_ref::<io::Error>()
                                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound)
                        }))
                {
                    return Err(super::MovedVolume {
                        expected: part.path.clone(),
                    }
                    .into());
                }
                let have = length?.unwrap_or_default();
                if have > part.len && !appended {
                    bail!("{} has grown since extraction started", part.path.display());
                }
                if have < needed {
                    bail!(
                        "{} is missing or shorter than the remaining archive data. Put the original volume back to continue",
                        part.path.display()
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn open_paths(paths: Vec<PathBuf>, writable: bool) -> Result<Self> {
        let mut parts = Vec::with_capacity(paths.len());
        let mut start = 0u64;
        for p in paths {
            let len = fs::metadata(&p)
                .with_context(|| format!("reading {}", p.display()))?
                .len();
            let next = start.checked_add(len).with_context(|| too_large(&p))?;
            parts.push(Part {
                path: p,
                start,
                len,
            });
            start = next;
        }
        Self::with_parts(parts, writable)
    }

    /// Reopens a set whose original layout was recorded in the journal.
    pub fn from_parts(recorded: &[(PathBuf, u64)], writable: bool) -> Result<Self> {
        let mut parts = Vec::with_capacity(recorded.len());
        let mut start = 0u64;
        for (path, len) in recorded {
            let next = start.checked_add(*len).with_context(|| too_large(path))?;
            parts.push(Part {
                path: path.clone(),
                start,
                len: *len,
            });
            start = next;
        }
        Self::with_parts(parts, writable)
    }

    fn with_parts(parts: Vec<Part>, writable: bool) -> Result<Self> {
        // Extracting in place shrinks and deletes the volumes. Through a
        // link, that would happen to whatever file it points to, which need
        // not be an archive at all.
        if writable {
            for p in &parts {
                if fs::symlink_metadata(&p.path).is_ok_and(|m| m.is_symlink()) {
                    bail!(
                        "{} is a link. HatchZip changes the archive file itself, so open the file \
                         the link points to instead. Nothing was modified",
                        p.path.display()
                    );
                }
            }
        }
        let path = &parts[0].path;
        let first = if writable {
            platform::open_exclusive(path).map_err(|e| in_use(e, path))?
        } else {
            File::open(path)
                .with_context(|| format!("opening {}", path.display()))?
                .into()
        };
        Ok(Self::assemble(parts, first, false))
    }

    /// From here on an archive opened by path and one handed over open are
    /// the same: everything on the first volume goes through `first`.
    fn assemble(parts: Vec<Part>, first: platform::Exclusive, held: bool) -> Self {
        let identity = if parts.len() == 1 {
            platform::file_identity(&first).ok()
        } else {
            None
        };
        Self {
            parts: parts.into(),
            first: Arc::new(RwLock::new(first)),
            whole: AtomicBool::new(false),
            reads: Arc::default(),
            sfv_checked: AtomicBool::new(false),
            selected_volumes: false,
            identification_attempted: false,
            volume_bindings: None,
            identity,
            held,
            _claim: None,
            later: Arc::new([]),
            _later_claims: Vec::new(),
            emptied: Arc::default(),
            numbers_vouched: AtomicBool::new(false),
            run_lock: Mutex::new(None),
            read_only: false,
        }
    }

    /// Whether an archive handed over open for a run may only be read, and
    /// so is only ever kept.
    pub fn held_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether the archive was handed over open ([`Self::open_held`]).
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// Whether an archive handed over open was opened for a run: writable,
    /// locked and claimed, with its progress files checked.
    pub(crate) fn held_for_a_run(&self) -> bool {
        self.held && self._claim.is_some()
    }

    /// Whether the first volume is on the file system that holds `path`,
    /// asked of the open handle for an archive handed over open, which may
    /// have no path to ask about.
    pub fn on_filesystem_of(&self, path: &Path) -> bool {
        if self.held {
            platform::file_on_filesystem_of(&self.first(), &crate::fsutil::existing_ancestor(path))
        } else {
            crate::fsutil::same_filesystem(self.primary(), path)
        }
    }

    /// What of the volumes on the file system of `out` a copy or a snapshot
    /// shares. A volume the system can't answer for counts as not shared.
    pub(crate) fn shared_with_others(&self, out: &Path) -> Shared {
        let out = crate::fsutil::existing_ancestor(out);
        let mut shared = Shared::default();
        let mut add = |file: &File| {
            if platform::file_on_filesystem_of(file, &out) {
                shared = shared.and(Shared::of(file));
            }
        };
        add(&self.first());
        for i in 1..self.parts.len() {
            let file = self
                .later_file(i)
                .unwrap_or_else(|| File::open(&self.parts[i].path));
            if let Ok(file) = file {
                add(&file);
            }
        }
        shared
    }

    /// The file's identity from when it was opened, if it is one file.
    pub(crate) fn identity(&self) -> Option<platform::Identity> {
        self.identity
    }

    /// A copy of the descriptor of volume `i` (0 for the first) of an
    /// archive handed over open, for a decoder that reads it itself, as
    /// UnRAR does. `None` for an archive opened by path; an error for a
    /// volume that was not handed over, as when the app deleted it once an
    /// earlier run emptied it. One emptied during this run is still its
    /// descriptor, of an empty file, which no file still to extract reads.
    #[cfg(feature = "rar")]
    pub(super) fn held_volume(&self, i: usize) -> Option<io::Result<File>> {
        if !self.held {
            return None;
        }
        if i == 0 {
            return Some(self.first().try_clone());
        }
        self.later_file(i)
    }

    /// The identity of the first volume as the handle this run holds on it
    /// sees it, whatever its name names now.
    #[cfg(feature = "rar")]
    pub(super) fn first_identity(&self) -> io::Result<platform::Identity> {
        platform::file_identity(&self.first())
    }

    /// A second handle on the first volume, for reading its start through
    /// the same file the run holds.
    #[cfg(feature = "rar")]
    pub(super) fn first_file(&self) -> io::Result<File> {
        self.first().try_clone()
    }

    /// Whether `len` bytes at `at` read the same through the system's cache
    /// as past it, and every read meant to go past it did. A decoder that
    /// opens the volumes itself, as UnRAR does, reads through the cache, so
    /// after this its reads of those bytes return what the disk holds.
    /// Where the bytes differ, the cache held something else, and where a
    /// read could not go past it, nothing says it did not. A read that
    /// fails, or comes back short the second time, is an error: the volume
    /// changed or can't be read, which is not the cache's doing.
    #[cfg(feature = "rar")]
    pub(super) fn cache_agrees(&self, at: u64, len: u64) -> io::Result<bool> {
        let mut cached = self.reader(None);
        let mut disk = self.reader(None);
        let (mut a, mut b) = (vec![0; 1 << 20], vec![0; 1 << 20]);
        let end = at.saturating_add(len);
        cached.pos = at;
        disk.pos = at;
        while cached.pos < end {
            let from = cached.pos;
            let want = (end - from).min(a.len() as u64) as usize;
            let (n, through) = cached.read_at_pos(&mut a[..want], false)?;
            if through {
                misread_cached(from, &mut a[..n]);
            }
            // Second, so that on the systems where it drops the cached
            // pages first, what is cached after it was read from the disk.
            let (m, kept) = disk.read_at_pos(&mut b[..n], true)?;
            if n == 0 || m != n {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "a volume ended early",
                ));
            }
            if kept || a[..n] != b[..n] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn first(&self) -> RwLockReadGuard<'_, platform::Exclusive> {
        self.first.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn first_alone(&self) -> RwLockWriteGuard<'_, platform::Exclusive> {
        self.first.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this storage has already been verified against an .sfv file.
    pub fn sfv_checked(&self) -> bool {
        self.sfv_checked.load(Ordering::Relaxed)
    }

    pub fn mark_sfv_checked(&self) {
        self.sfv_checked.store(true, Ordering::Relaxed);
    }

    /// From now on nothing may shrink, punch, write to or delete the
    /// archive.
    pub fn protect(&self) {
        self.whole.store(true, Ordering::Relaxed);
    }

    pub fn protected(&self) -> bool {
        self.whole.load(Ordering::Relaxed)
    }

    fn may_change(&self) -> Result<()> {
        if self.protected() {
            bail!(
                "refusing to modify {}: this extraction keeps the archive",
                self.primary().display()
            );
        }
        Ok(())
    }

    /// Flushes the first volume through the handle this storage holds, for
    /// a front end that has no name to open it by again.
    pub(crate) fn sync_first(&self) -> Result<()> {
        self.first()
            .sync_all()
            .with_context(|| format!("flushing {}", self.primary().display()))
    }

    /// The first volume that has another name, if any. Shrinking a file
    /// shrinks it under every name it has, so extracting in place would
    /// empty a hard link that may be the only copy someone meant to keep.
    pub fn hard_linked(&self) -> Option<&Path> {
        self.parts
            .iter()
            .enumerate()
            .find(|(i, p)| {
                let count = match (i, self.later_file(*i)) {
                    (0, _) => platform::file_link_count(&self.first()),
                    (_, Some(Ok(f))) => platform::file_link_count(&f),
                    (_, Some(Err(_))) => return false,
                    (_, None) => platform::link_count(&p.path),
                };
                count.is_ok_and(|n| n > 1)
            })
            .map(|(_, p)| p.path.as_path())
    }

    pub fn primary(&self) -> &Path {
        &self.parts[0].path
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    pub fn record(&self) -> Vec<(PathBuf, u64)> {
        self.parts.iter().map(|p| (p.path.clone(), p.len)).collect()
    }

    /// The archive's original length.
    pub fn original_len(&self) -> u64 {
        self.parts.last().map_or(0, |p| p.start + p.len)
    }

    /// How much of the archive is still on disk, checking that what is left
    /// is an untouched prefix of the original.
    pub fn current_len(&self) -> Result<u64> {
        self.current_len_from(0)
    }

    /// [`Self::current_len`] with every volume before `needed` taken as
    /// there, whatever is at its name: a solid RAR is extracted from its
    /// front, and once the files in a volume are out nothing needs it.
    pub(crate) fn current_len_from(&self, needed: usize) -> Result<u64> {
        let mut end = 0;
        for (i, p) in self.parts.iter().enumerate() {
            if i < needed {
                end = p.start + p.len;
                continue;
            }
            let actual = if let Some(bindings) = self.volume_bindings().filter(|_| i > 0) {
                // The caller has checked that the committed prefix survives.
                // A different file at a retired part's name ends this set.
                original_volume_len(&p.path, &bindings[i], u64::MAX, Some(p.len))?
                    .unwrap_or_default()
            } else if i == 0 {
                self.first()
                    .metadata()
                    .with_context(|| format!("reading {}", p.path.display()))?
                    .len()
            } else {
                let meta = match self.later_file(i) {
                    Some(f) => f.and_then(|f| f.metadata()),
                    None => fs::metadata(&p.path),
                };
                match meta {
                    Ok(m) => m.len(),
                    Err(e) if e.kind() == io::ErrorKind::NotFound && i > 0 => 0,
                    Err(e) => {
                        return Err(e).with_context(|| format!("reading {}", p.path.display()));
                    }
                }
            };
            if actual > p.len {
                bail!(
                    "{} has grown since extraction started and will not be modified",
                    p.path.display()
                );
            }
            if actual == 0 && i > 0 {
                break;
            }
            if end != p.start {
                bail!(
                    "{} is missing a piece before {}",
                    self.primary().display(),
                    p.path.display()
                );
            }
            end = p.start + actual;
            if actual < p.len {
                break;
            }
        }
        Ok(end)
    }

    /// Shrinks the archive to its first `len` bytes: whole volumes past that
    /// point are deleted, the one it falls in is truncated.
    pub fn set_len(&self, len: u64) -> Result<()> {
        self.may_change()?;
        self.check_volume_prefix(len)?;
        for (i, p) in self.parts.iter().enumerate().rev() {
            if p.start + p.len <= len {
                break;
            }
            if i == 0 {
                let first = self.first_alone();
                self.check_first_volume(&first, u64::MAX)?;
                platform::set_len_now(&first, len)?;
                if self.volume_bindings().is_some() {
                    first.sync_all()?;
                }
            } else if p.start >= len {
                self.remove_part(i)?;
            } else {
                let f = self.open_part_for_write(i, u64::MAX)?;
                if f.metadata()?.len() > len - p.start {
                    platform::set_len_now(&f, len - p.start)?;
                    if self.volume_bindings().is_some() {
                        f.sync_all()?;
                    }
                }
            }
            if self.volume_bindings.is_some() {
                crate::engine::crash_point("rar-after-volume-update");
            }
        }
        Ok(())
    }

    /// Gives back the disk space of the bytes in `[from, to)` while every
    /// offset stays where it was; they read as zeros afterwards. Returns
    /// false if the filesystem can't. Filesystems free whole blocks only, so
    /// up to a block at each end may stay allocated until truncation.
    pub fn punch(&self, from: u64, to: u64) -> Result<bool> {
        self.may_change()?;
        for (i, p) in self.parts.iter().enumerate() {
            let (start, end) = (from.max(p.start), to.min(p.start + p.len));
            if start >= end {
                continue;
            }
            let (offset, len) = (start - p.start, end - start);
            let punched = if i == 0 {
                platform::punch_hole(&self.first_alone(), offset, len)
            } else {
                self.later_file(i)
                    .unwrap_or_else(|| OpenOptions::new().write(true).open(&p.path))
                    .and_then(|f| platform::punch_hole(&f, offset, len))
            };
            if !punched.with_context(|| format!("freeing space in {}", p.path.display()))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Volume `v` open for writing, to free space inside it through this one
    /// handle once the caller has checked which file it is. Never through a
    /// link.
    pub(crate) fn volume_for_punching(&self, v: usize) -> Result<File> {
        self.may_change()?;
        if v == 0 {
            // On Windows the locked handle is the only one allowed to write.
            return Ok(self.first().try_clone()?);
        }
        Ok(match self.later_file(v) {
            Some(file) => file?,
            None => platform::open_existing_no_follow(&self.parts[v].path)?,
        })
    }

    /// Volume `v` open for reading, never through a link.
    pub(crate) fn volume_for_reading(&self, v: usize) -> io::Result<File> {
        if v == 0 {
            return self.first().try_clone();
        }
        match self.later_file(v) {
            Some(file) => file,
            None => platform::open_read_no_follow(&self.parts[v].path),
        }
    }

    /// Like [`set_len`](Self::set_len), but also cuts volumes that grew past
    /// their original length. Only for undoing an interrupted restore, which
    /// is the one thing that appends to an archive: the volume it appended to
    /// may have been whole, and `set_len` never touches whole volumes.
    pub fn cut_to(&self, len: u64) -> Result<()> {
        self.may_change()?;
        self.check_volume_lengths(len, true)?;
        for (i, p) in self.parts.iter().enumerate().rev() {
            let keep = len.saturating_sub(p.start).min(p.len);
            if i > 0 && keep == 0 {
                self.remove_part(i)?;
                continue;
            }
            let shrink = |f: &File| -> io::Result<()> {
                if f.metadata()?.len() > keep {
                    platform::set_len_now(f, keep)?;
                    f.sync_all()?;
                }
                Ok(())
            };
            let done = if i == 0 {
                let first = self.first_alone();
                self.check_first_volume(&first, keep)
                    .and_then(|()| shrink(&first))
            } else {
                match self.open_part_for_write(i, keep) {
                    Ok(f) => shrink(&f),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                }
            };
            done.with_context(|| format!("shortening {}", p.path.display()))?;
        }
        Ok(())
    }

    /// Writes `bytes` at `offset` of the joined archive and flushes them to
    /// disk. Bytes inside the archive go to the volume that holds them; bytes
    /// past its current end go to the last volume still there, which grows.
    pub fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        self.may_change()?;
        let end = self.current_len()?;
        if offset > end {
            bail!(
                "{} is shorter than expected; refusing to write past its end",
                self.primary().display()
            );
        }
        let last = self.parts.partition_point(|p| p.start < end).max(1) - 1;
        let mut at = offset;
        let mut rest = bytes;
        while !rest.is_empty() {
            let i = if at >= end {
                last
            } else {
                self.parts.partition_point(|p| p.start <= at) - 1
            };
            let p = &self.parts[i];
            let room = if i == last {
                rest.len()
            } else {
                (p.start + p.len - at).min(rest.len() as u64) as usize
            };
            let (now, later) = rest.split_at(room);
            self.write_part(i, at - p.start, now)
                .with_context(|| format!("writing to {}", p.path.display()))?;
            at += room as u64;
            rest = later;
        }
        Ok(())
    }

    fn write_part(&self, i: usize, at: u64, bytes: &[u8]) -> io::Result<()> {
        let write = |f: &File| -> io::Result<()> {
            platform::write_all_at(f, bytes, at)?;
            f.sync_all()
        };
        if i == 0 {
            // On Windows the locked handle is the only one allowed to write.
            let first = self.first_alone();
            self.check_first_volume(&first, u64::MAX)?;
            write(&first)
        } else {
            write(&self.open_part_for_write(i, u64::MAX)?)
        }
    }

    fn check_first_volume(&self, first: &File, stable: u64) -> io::Result<()> {
        if let Some(bindings) = self.volume_bindings() {
            check_volume_binding(first, &bindings[0], stable)?;
        }
        Ok(())
    }

    fn open_part_for_write(&self, i: usize, stable: u64) -> io::Result<File> {
        if let Some(file) = self.later_file(i) {
            return file;
        }
        let path = &self.parts[i].path;
        if let Some(ids) = self.volume_bindings() {
            let file = platform::open_existing_no_follow(path)?;
            check_volume_binding(&file, &ids[i], stable)?;
            Ok(file)
        } else {
            OpenOptions::new().write(true).open(path)
        }
    }

    fn remove_part(&self, i: usize) -> Result<()> {
        let part = &self.parts[i];
        // A volume handed over open is emptied through its handle, never
        // deleted by a name, which may now be another file's. Whoever handed
        // it over deletes the document (see `docs/android.md`), so one
        // emptied already is left alone: Android's shared storage answers
        // EIO to a cut through the handle of a document deleted since.
        if self.held && self.emptied.has(i) {
            return Ok(());
        }
        if let Some(file) = self.later_file(i) {
            return match file {
                Ok(f) => {
                    platform::set_len_now(&f, 0)
                        .and_then(|()| f.sync_all())
                        .with_context(|| format!("emptying {}", part.path.display()))?;
                    let id = platform::file_identity(&f)
                        .with_context(|| format!("identifying {}", part.path.display()))?;
                    self.emptied.note(i, id.file);
                    Ok(())
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e).with_context(|| format!("emptying {}", part.path.display())),
            };
        }
        remove_part(
            &part.path,
            self.volume_bindings().map(|ids| (&ids[i], part.len)),
        )
    }

    /// Deletes whatever is left of every part. An archive handed over open
    /// is emptied through its handle instead: the name it was given may now
    /// be another file's, and whoever handed it over deletes it.
    pub fn remove(self) -> Result<()> {
        self.may_change()?;
        // Never by its name, which may now be another file's.
        if self.held {
            // Emptying through the handle empties every name the file has,
            // where deleting a name would leave the others. One made since
            // the run began is someone's copy.
            //
            // The check and the truncation below are two calls, so a link
            // made between them is still emptied. Nothing closes that: no
            // system truncates only while the link count is one. It takes
            // another program linking the archive in that instant, while
            // the run holds it locked, and what is left by then is at most
            // the stub in front of the first entry; every entry is already
            // out, and the cuts before this one shrank every name alike.
            if let Some(other) = self.hard_linked() {
                bail!(
                    "{} has another hard link now, which emptying it would empty as well, so it \
                     was left as it is. Delete it yourself if you no longer need it",
                    other.display()
                );
            }
            // As in a batch, the first volume last.
            for i in (1..self.parts.len()).rev() {
                self.remove_part(i)?;
            }
            let first = self.first_alone();
            platform::set_len_now(&first, 0)
                .and_then(|()| first.sync_all())
                .with_context(|| format!("emptying {}", self.primary().display()))?;
            return Ok(());
        }
        if let Some(ids) = self.volume_bindings.clone() {
            let recorded = self.record();
            drop(self);
            return remove_bound_volumes(&recorded, &ids);
        }
        let Self { parts, first, .. } = self;
        drop(first);
        for p in parts.iter() {
            match fs::remove_file(&p.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("deleting {}", p.path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Asks the system to start reading the joined archive's bytes `from`
    /// to `to` into its cache, for a batch about to be decoded; see
    /// [`platform::read_ahead`]. Reads nothing itself and changes nothing.
    pub(crate) fn read_ahead(&self, from: u64, to: u64) {
        for (i, p) in self.parts.iter().enumerate() {
            let (start, end) = (from.max(p.start), to.min(p.start + p.len));
            if start >= end {
                continue;
            }
            let (at, len) = (start - p.start, end - start);
            if i == 0 {
                platform::read_ahead(&self.first(), at, len);
            } else if let Ok(file) = self.later_file(i).unwrap_or_else(|| File::open(&p.path)) {
                platform::read_ahead(&file, at, len);
            }
        }
    }

    /// Checksums must see real EOF and read errors, even where the joined
    /// archive reader would fill a gap with zeros.
    pub(crate) fn checksum_reader(&self, index: usize) -> io::Result<impl Read + '_> {
        if index == 0 {
            Ok(VolumeReader::First {
                storage: self,
                offset: 0,
            })
        } else {
            self.later_file(index)
                .unwrap_or_else(|| File::open(&self.parts[index].path))
                .map(|file| VolumeReader::Later { file, offset: 0 })
        }
    }

    /// A reader of the joined archive. With a tail, the archive ends where
    /// the tail does: a split ZIP's index is served rewritten, and can be
    /// shorter or longer than the bytes it stands for. Every other tail ends
    /// exactly at the archive's original end.
    pub fn reader(&self, tail: Option<Arc<Tail>>) -> Reader {
        let len = tail
            .as_ref()
            .map_or(self.original_len(), |t| t.start + t.bytes.len() as u64);
        Reader {
            parts: self.parts.clone(),
            later: self.later.clone(),
            first: Arc::downgrade(&self.first),
            open: None,
            tail,
            len,
            pos: 0,
            reads: self.reads.clone(),
            uncached: None,
        }
    }

    /// A reader of the whole archive that counts into `reads` instead of
    /// the run's own counts: not in the progress, and not as
    /// [`Reads::gaps`]. For decoding ahead of a walk, which counts the bytes
    /// itself as the walk takes them, so that work thrown away or a read
    /// that failed ahead of the walk never shows.
    pub fn reader_apart(&self, reads: Arc<Reads>) -> Reader {
        Reader {
            reads,
            ..self.reader(None)
        }
    }

    pub(crate) fn check_download(&self) -> Result<()> {
        let Some(watch) = &self.reads.watch else {
            return Ok(());
        };
        if self.parts.len() != watch.parts.len() {
            return Err(DownloadChanged.into());
        }
        for (i, part) in self.parts.iter().enumerate() {
            let id = if i == 0 {
                platform::file_identity(&self.first())?
            } else {
                match platform::open_read_no_follow(&part.path) {
                    Ok(f) => platform::file_identity(&f)?,
                    Err(e) => {
                        return Err(e).with_context(|| format!("opening {}", part.path.display()));
                    }
                }
            };
            if !watch.matches(&part.path, id) {
                return Err(DownloadChanged.into());
            }
            watch.check_path(&part.path)?;
        }
        Ok(())
    }

    /// Counts what every reader made from now on reads into `reads`, a pass
    /// over the whole archive by default.
    pub fn count_reads(&mut self, reads: Arc<Reads>) {
        reads.done.store(0, Ordering::Relaxed);
        reads.total.store(self.original_len(), Ordering::Relaxed);
        self.reads = reads;
    }

    /// Shares the byte counter used by archive reads with another reader.
    pub fn reads(&self) -> Arc<Reads> {
        self.reads.clone()
    }

    /// Starts the count over for a pass that reads `total` bytes.
    pub fn expect_reads(&self, total: u64) {
        self.reads.done.store(0, Ordering::Relaxed);
        self.reads.total.store(total, Ordering::Relaxed);
    }
}

enum VolumeReader<'a> {
    First { storage: &'a Storage, offset: u64 },
    Later { file: File, offset: u64 },
}

impl Read for VolumeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (n, offset) = match self {
            Self::First { storage, offset } => {
                (platform::read_at(&storage.first(), buf, *offset)?, offset)
            }
            Self::Later { file, offset } => (platform::read_at(file, buf, *offset)?, offset),
        };
        *offset += n as u64;
        Ok(n)
    }
}

fn in_use(e: io::Error, path: &Path) -> anyhow::Error {
    match e.kind() {
        io::ErrorKind::WouldBlock => anyhow!(
            "{} is in use by another program or HatchZip process",
            path.display()
        ),
        _ => anyhow!(e).context(format!(
            "opening {} for reading and writing",
            path.display()
        )),
    }
}

/// The length of an archive handed over open, which must be a regular file:
/// a pipe or a socket can't be cut or read twice.
fn held_len(file: &File, name: &Path) -> Result<u64> {
    let meta = file
        .metadata()
        .with_context(|| format!("reading {}", name.display()))?;
    if !meta.is_file() {
        bail!(
            "{} is not a regular file. Copy the archive to this device first. Nothing was \
             modified",
            name.display()
        );
    }
    Ok(meta.len())
}

fn check_volume_binding(file: &File, binding: &VolumeBinding, stable: u64) -> io::Result<()> {
    if !binding.matches(file, stable)? {
        return Err(io::Error::other("it is no longer the original volume"));
    }
    Ok(())
}

fn require_volume_folder(path: &Path) -> io::Result<()> {
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    if !folder.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Its folder is unavailable. Reconnect the drive or return the folder to continue",
        ));
    }
    Ok(())
}

pub(crate) fn check_volume_folders(parts: &[(PathBuf, u64)]) -> Result<()> {
    for (path, _) in parts {
        require_volume_folder(path)
            .with_context(|| format!("checking the original volume {}", path.display()))?;
    }
    Ok(())
}

fn original_volume_len(
    path: &Path,
    binding: &VolumeBinding,
    stable: u64,
    retired: Option<u64>,
) -> Result<Option<u64>> {
    let check = || -> io::Result<Option<u64>> {
        match platform::open_read_no_follow(path) {
            Ok(file) => {
                let len = file.metadata()?.len();
                if let Some(original_len) = retired {
                    // Nothing remains to extract from this part. A file at
                    // its old name may belong to the user, so leave it alone.
                    if len > original_len || !binding.matches(&file, stable)? {
                        return Ok(None);
                    }
                } else {
                    check_volume_binding(&file, binding, stable)?;
                }
                Ok(Some(len))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                require_volume_folder(path)?;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    };
    check().with_context(|| format!("checking the original volume {}", path.display()))
}

fn remove_part(path: &Path, binding: Option<(&VolumeBinding, u64)>) -> Result<()> {
    if let Some((binding, original_len)) = binding
        && original_volume_len(path, binding, u64::MAX, Some(original_len))?.is_none()
    {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) if binding.is_some() => {
            crate::fsutil::sync_dir(path.parent().unwrap_or(Path::new(".")))
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("deleting {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(crate) fn remove_bound_volumes(
    parts: &[(PathBuf, u64)],
    bindings: &[VolumeBinding],
) -> Result<()> {
    if parts.len() != bindings.len() {
        bail!("The recorded volumes do not match this extraction");
    }
    for ((path, len), binding) in parts.iter().zip(bindings) {
        original_volume_len(path, binding, u64::MAX, Some(*len))?;
    }
    // As in a batch, remove the first volume last.
    for (i, ((path, len), binding)) in parts.iter().zip(bindings).enumerate().rev() {
        if i == 0 && first_emptied(path, binding)? {
            fs::remove_file(path).with_context(|| format!("deleting {}", path.display()))?;
            crate::fsutil::sync_dir(path.parent().unwrap_or(Path::new(".")))?;
            continue;
        }
        remove_part(path, Some((binding, *len)))?;
    }
    Ok(())
}

/// Whether the first volume is there, cut to nothing by the run: one whose
/// data starts at its first byte, like the first part of a `.zip.001` set,
/// is emptied before it is removed, and has no bytes left to compare. Only
/// the first volume: it is shortened and never removed before the end, so
/// no other file can have taken its identity, as a new file can take that
/// of a later volume the run removed.
fn first_emptied(path: &Path, binding: &VolumeBinding) -> Result<bool> {
    match platform::open_read_no_follow(path) {
        Ok(file) => binding
            .emptied(&file)
            .with_context(|| format!("checking the original volume {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => {
            Err(e).with_context(|| format!("checking the original volume {}", path.display()))
        }
    }
}

/// The path of the first volume, if `path` names any volume of a split set.
pub fn first_volume(path: &Path) -> PathBuf {
    let listing = DirListing::for_path(path);
    first_volume_with(path, &listing)
}

/// [`first_volume`] reusing `sorted_names`, the sorted UTF-8 filenames
/// already listed from `path`'s folder, so callers like `watch` avoid
/// re-reading the directory for every file.
pub fn first_volume_in_dir(path: &Path, ignores_case: bool, sorted_names: &[String]) -> PathBuf {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let listing = DirListing::borrowed(parent, ignores_case, sorted_names);
    first_volume_with(path, &listing)
}

fn first_volume_with(path: &Path, listing: &DirListing<'_>) -> PathBuf {
    if let Ok(resolved) = resolve_first_volume_in(path, listing) {
        return resolved;
    }
    // On width/case ambiguity, keep main's fixed-width naming instead of
    // guessing a narrower set; extraction paths call `resolve_first_volume`
    // and refuse before anything is opened.
    if let Some(rar) = rar_spelling(path)
        && !(matches!(rar.style, RarStyle::Old { .. }) && rar.index == 0)
    {
        return rar.first();
    }
    if let Some(zip) = zip_naming(path)
        && zip.disk.is_some()
    {
        return zip.segment(0);
    }
    match split_suffix_full(path) {
        Some((base, width, _, _)) => numbered(&base, width, 1),
        None => path.to_path_buf(),
    }
}

/// Resolves the first volume of `path`'s split set, refusing ambiguous
/// rollover widths or conflicting case variants before anything is opened.
pub(crate) fn resolve_first_volume(path: &Path) -> Result<PathBuf> {
    let listing = DirListing::for_path(path);
    resolve_first_volume_in(path, &listing)
}

fn resolve_first_volume_in(path: &Path, listing: &DirListing<'_>) -> Result<PathBuf> {
    if let Some(rar) = rar_volume_checked_in(path, listing)? {
        return Ok(rar.first());
    }
    if let Some(first) = zip_first_volume_checked_in(path, listing)? {
        return Ok(first);
    }
    match split_suffix_full(path) {
        Some((base, width, padded, _)) => {
            let w = resolve_numbered_width_checked(path, &base, width, padded, |p| {
                listing.has_or_journal(p)
            })?;
            Ok(numbered(&base, w, 1))
        }
        None => Ok(path.to_path_buf()),
    }
}

/// Whether `candidate` names a volume that shares a split-set stem/base with
/// `primary`, used as a conservative fallback when `resolve_first_volume`
/// itself refuses due to ambiguity.
pub(crate) fn shares_volume_stem(candidate: &Path, primary: &Path) -> bool {
    let same = |a: &Path, b: &Path| crate::platform::path_key(a) == crate::platform::path_key(b);
    if let (Some((cb, _, _)), Some((pb, _, _))) = (split_suffix(candidate), split_suffix(primary))
        && same(&cb, &pb)
    {
        return true;
    }
    if let (Some(cr), Some(pr)) = (rar_spelling(candidate), rar_spelling(primary))
        && same(&cr.stem, &pr.stem)
    {
        return true;
    }
    if let (Some(cz), Some(pz)) = (zip_naming(candidate), zip_naming(primary))
        && same(&cz.stem, &pz.stem)
    {
        return true;
    }
    false
}

pub(crate) fn outside_set(path: &Path, parts: &[PathBuf]) -> anyhow::Error {
    fn name(p: &Path) -> std::borrow::Cow<'_, str> {
        p.file_name().unwrap_or_default().to_string_lossy()
    }
    let mut set = name(&parts[0]).into_owned();
    if parts.len() > 1 {
        set.push_str(" through ");
        set.push_str(&name(parts.last().unwrap()));
    }
    anyhow::anyhow!(
        "{} is not part of {set}. Name the first part to extract that set",
        name(path)
    )
}

/// The path volume `index` of the archive whose first volume is `primary`
/// has, whether or not it exists. `None` past the only volume of an archive
/// that is not split.
pub fn volume_path(primary: &Path, index: usize) -> Option<PathBuf> {
    if index == 0 {
        return Some(primary.to_path_buf());
    }
    if let Some(rar) = rar_naming(primary) {
        return rar.volume(index);
    }
    match split_suffix(primary) {
        Some((base, width, _)) => Some(numbered(&base, width, index as u64 + 1)),
        None => (index == 0).then(|| primary.to_path_buf()),
    }
}

/// Pure spelling-derived path for volume `index` of `primary` without reading
/// disk: matches what external readers like UnRAR derive from `primary`'s own
/// extension casing.
#[cfg(feature = "rar")]
pub(crate) fn spelling_volume_path(primary: &Path, index: usize) -> Option<PathBuf> {
    if index == 0 {
        return Some(primary.to_path_buf());
    }
    if let Some(rar) = rar_spelling(primary) {
        return rar.volume(index);
    }
    split_suffix(primary).map(|(base, width, _)| numbered(&base, width, index as u64 + 1))
}

/// [`volume_path`] for a set of `count` volumes. Only a native split ZIP
/// needs the count: its last segment is `<stem>.zip`, not the next number.
/// A set of one is never split, whatever its name: an earlier build may have
/// extracted a lone `data.z01` as the one file it is.
pub fn volume_path_in(primary: &Path, index: usize, count: usize) -> Option<PathBuf> {
    if count > 1
        && let Some(zip) = split_zip_naming(primary)
    {
        return Some(if index + 1 == count {
            zip.last()
        } else {
            zip.segment(index)
        });
    }
    volume_path(primary, index)
}

/// [`volume_path_in`] checked against the `recorded` path in a journal: keeps
/// a valid `.zip`/`.Zip`/`.ZIP`, `.partN.rar`/`.PARTN.RAR` or old-style
/// `.rNN`/`.RNN` case variant even after in-place extraction deleted that
/// volume (or in a held run with no files on disk), while rebasing onto
/// `primary`'s folder.
pub(crate) fn recorded_volume_path_in(
    primary: &Path,
    index: usize,
    count: usize,
    recorded: &Path,
) -> Option<PathBuf> {
    recorded_volume_path_in_with(primary, index, count, recorded, crate::fsutil::same_path)
}

fn recorded_volume_path_in_with(
    primary: &Path,
    index: usize,
    count: usize,
    recorded: &Path,
    same_path: impl Fn(&Path, &Path) -> bool,
) -> Option<PathBuf> {
    if index == 0 {
        return same_path(primary, recorded).then(|| primary.to_path_buf());
    }
    let rebased = primary.with_file_name(recorded.file_name()?);
    if !same_path(&rebased, recorded) {
        return None;
    }
    if count > 1
        && index + 1 == count
        && let Some(zip) = split_zip_naming(primary)
    {
        let matched = zip_naming(&rebased).is_some_and(|z| {
            z.disk.is_none() && (z.stem == zip.stem || same_path(&z.stem, &zip.stem))
        });
        return matched.then_some(rebased);
    }
    if count > 1
        && let Some(mut rar) = rar_spelling(primary)
        && rar.index == 0
    {
        match rar.style {
            RarStyle::Old { .. } => {
                for seq in [false, true] {
                    if let RarStyle::Old { upper_seq, .. } = &mut rar.style {
                        *upper_seq = seq;
                    }
                    if rar
                        .volume(index)
                        .is_some_and(|v| v == rebased || same_path(&v, &rebased))
                    {
                        return Some(rebased);
                    }
                }
                return None;
            }
            RarStyle::Part { width, .. } => {
                let matched = rar_spelling(&rebased).is_some_and(|rec| {
                    rec.index == index
                        && (rec.stem == rar.stem || same_path(&rec.stem, &rar.stem))
                        && matches!(
                            rec.style,
                            RarStyle::Part {
                                width: rw,
                                padded: rp,
                                ..
                            } if rw == width || (rw > width && !rp)
                        )
                });
                return matched.then_some(rebased);
            }
        }
    }
    let v = volume_path_in(primary, index, count)?;
    same_path(&v, recorded).then_some(v)
}

/// Whether `path` is named as the first volume of a split set, wherever its
/// other volumes are: `.001`, `.z01`, `.part1.rar` or a `.rar`.
pub fn names_first_volume(path: &Path) -> bool {
    VolumeNaming::of_first(path).is_some()
}

/// Whether the file at `picked` stands for the part named `expected`, as
/// the engine matches the parts given to it: in any case in a folder that
/// ignores case, as written elsewhere.
pub fn same_part_name(picked: &Path, expected: &std::ffi::OsStr) -> bool {
    crate::fsutil::same_name(picked, expected)
}

/// The name of the part after the last one found next to `primary`, for a
/// split set whose names don't say how many parts it has (`.7z.001`). Such
/// a set that does not read whole may go on in a part kept somewhere else.
/// `None` for any other archive. RAR volumes say themselves whether more
/// follow, and name the next one as a [`super::MissingVolume`].
pub fn part_after_found(primary: &Path) -> Option<PathBuf> {
    if !matches!(
        VolumeNaming::of_first(primary)?,
        VolumeNaming::Numbered { .. }
    ) {
        return None;
    }
    Storage::open(primary, false).ok()?.volume_after_last()
}

/// Whether the name alone says `path` is a volume of a split set, any of
/// them: `.001`, `.002`, `.z01`, `.part2.rar`, `.r00`. Nothing on disk is
/// looked at, so it holds for a name that is all a caller has. A plain
/// `.rar` or `.zip`, which may be a set's first or last volume or a whole
/// archive, is not counted.
pub fn names_a_volume(path: &Path) -> bool {
    split_suffix(path).is_some()
        || zip_naming(path).is_some_and(|z| z.disk.is_some())
        || rar_spelling(path)
            .is_some_and(|r| !(matches!(r.style, RarStyle::Old { .. }) && r.index == 0))
}

/// The parts of the split set `picked` belongs to, first to last, found by
/// name among `names`, the names of every file in its folder. For a set
/// handed over open ([`Storage::open_held_parts`]), whose files have no
/// paths to look for: nothing on disk is looked at.
///
/// `Ok(None)` when `picked` is a whole archive: not a numbered volume
/// (`.7z.001`, `.zip.001`), a split ZIP segment or a RAR volume
/// (`.part1.rar`, `.r00`). A `.zip` counts only when its `.z01` is among
/// `names`, and a plain `.rar` only when its `.r00` is. A part missing before
/// the last one found, or a split ZIP's `.zip`, is refused with the
/// desktop's wording. A RAR set's last volume says itself that none follow,
/// so a set that ends early is found when its headers are read.
pub fn held_volume_names(picked: &str, names: &[String]) -> Result<Option<Vec<String>>> {
    let has = |n: &Path| names.iter().any(|x| Path::new(x) == n);
    let picked = Path::new(picked);
    let resolved = |parts: Vec<String>| {
        if !parts.iter().any(|p| Path::new(p) == picked) {
            let paths: Vec<PathBuf> = parts.into_iter().map(PathBuf::from).collect();
            return Err(outside_set(picked, &paths));
        }
        Ok(Some(parts))
    };
    let is_old_rar_z_continuation = rar_spelling(picked).is_some_and(|r| {
        matches!(r.style, RarStyle::Old { .. })
            && r.index >= 802
            && names.iter().any(|n| {
                rar_spelling(Path::new(n)).is_some_and(|o| {
                    o.stem == r.stem && matches!(o.style, RarStyle::Old { .. }) && o.index == 0
                })
            })
            && names.iter().any(|n| {
                rar_spelling(Path::new(n)).is_some_and(|o| {
                    o.stem == r.stem && matches!(o.style, RarStyle::Old { .. }) && o.index == 800
                })
            })
            && {
                let any_z00 = names.iter().any(|n| {
                    rar_spelling(Path::new(n)).is_some_and(|o| {
                        o.stem == r.stem
                            && matches!(o.style, RarStyle::Old { .. })
                            && o.index == 801
                    })
                });
                if any_z00 {
                    r.volume(801).is_some_and(|z00| has(&z00))
                } else {
                    r.volume(800).is_some_and(|y99| has(&y99))
                }
            }
    });
    if !is_old_rar_z_continuation && let Some(zip) = zip_naming(picked) {
        let mut first_matches: Vec<String> = names
            .iter()
            .filter(|n| {
                zip_naming(Path::new(n)).is_some_and(|z| z.stem == zip.stem && z.disk == Some(0))
            })
            .cloned()
            .collect();
        first_matches.sort();
        first_matches.dedup();
        if first_matches.len() > 1 {
            let cands: Vec<PathBuf> = first_matches.into_iter().map(PathBuf::from).collect();
            return Err(ambiguous_volume_error(&cands));
        }
        let Some(first) = first_matches.pop() else {
            if zip.disk.is_none() {
                return Ok(None);
            }
            return Err(super::MissingVolume::new(zip.segment(0)).into());
        };
        let mut zip = zip;
        zip.upper_z = zip_naming(Path::new(&first)).is_some_and(|z| z.upper_z);
        let mut parts = vec![first];
        loop {
            let disk = parts.len();
            let mut next_matches: Vec<String> = names
                .iter()
                .filter(|n| {
                    zip_naming(Path::new(n))
                        .is_some_and(|z| z.stem == zip.stem && z.disk == Some(disk))
                })
                .cloned()
                .collect();
            next_matches.sort();
            next_matches.dedup();
            if next_matches.len() > 1 {
                let cands: Vec<PathBuf> = next_matches.into_iter().map(PathBuf::from).collect();
                return Err(ambiguous_volume_error(&cands));
            }
            let expected = zip.segment(disk);
            if next_matches
                .first()
                .is_some_and(|m| Path::new(m) == expected)
            {
                parts.push(next_matches.pop().unwrap());
            } else {
                break;
            }
        }
        let beyond = names.iter().any(|n| {
            zip_naming(Path::new(n))
                .is_some_and(|z| z.stem == zip.stem && z.disk.is_some_and(|d| d >= parts.len()))
        });
        if beyond {
            let expected = zip.segment(parts.len());
            return Err(super::MissingVolume::new(expected).into());
        }
        let mut last_matches: Vec<String> = names
            .iter()
            .filter(|n| {
                zip_naming(Path::new(n)).is_some_and(|z| z.stem == zip.stem && z.disk.is_none())
            })
            .cloned()
            .collect();
        last_matches.sort();
        last_matches.dedup();
        if last_matches.len() > 1 {
            let cands: Vec<PathBuf> = last_matches.into_iter().map(PathBuf::from).collect();
            return Err(ambiguous_volume_error(&cands));
        }
        let Some(last) = last_matches.pop() else {
            let expected = zip.last_with(has);
            let why = format!(
                "{} is missing. It is the last part of this split ZIP and holds its index, so put \
                 it next to {} and try again. Nothing was modified",
                expected.display(),
                parts[0]
            );
            return Err(super::MissingVolume::because(expected, why).into());
        };
        parts.push(last);
        return resolved(parts);
    }
    if let Some(mut rar) = rar_spelling(picked) {
        match &mut rar.style {
            RarStyle::Part {
                width,
                padded: false,
                part,
                ext,
            } if rar.index > 0 && *width > 1 => {
                let max_w = *width;
                let mut matching_widths = Vec::new();
                for w in 1..=max_w {
                    let has_w = names.iter().any(|n| {
                        rar_spelling(Path::new(n)).is_some_and(|r| {
                            r.stem == rar.stem
                                && matches!(
                                    r.style,
                                    RarStyle::Part {
                                        width: rw,
                                        padded: rp,
                                        ..
                                    } if rw == w && (rp || w < max_w)
                                )
                        })
                    });
                    if has_w {
                        matching_widths.push(w);
                    }
                }
                match matching_widths.as_slice() {
                    [] => {}
                    [only] => *width = *only,
                    many => {
                        let cands: Vec<PathBuf> = many
                            .iter()
                            .map(|&w| {
                                let mut s = rar.stem.as_os_str().to_owned();
                                s.push(format!("{part}{:0w$}{ext}", 1usize));
                                PathBuf::from(s)
                            })
                            .collect();
                        return Err(ambiguous_width_error(picked, &cands));
                    }
                }
            }
            _ => {}
        }
        if matches!(rar.style, RarStyle::Old { .. }) {
            let old_matches = |idx: usize, z_upper: Option<bool>| -> Vec<String> {
                let mut found: Vec<String> = names
                    .iter()
                    .filter(|n| {
                        rar_spelling(Path::new(n)).is_some_and(|r| {
                            r.stem == rar.stem
                                && r.index == idx
                                && matches!(
                                    r.style,
                                    RarStyle::Old { upper_seq, .. }
                                        if z_upper.is_none_or(|want| upper_seq == want)
                                )
                        })
                    })
                    .cloned()
                    .collect();
                found.sort();
                found.dedup();
                found
            };
            let second_matches = old_matches(1, None);
            if second_matches.len() > 1 {
                let cands: Vec<PathBuf> = second_matches.into_iter().map(PathBuf::from).collect();
                return Err(ambiguous_volume_error(&cands));
            }
            if rar.index == 0 && second_matches.is_empty() {
                return Ok(None);
            }
            let mut first_matches = old_matches(0, None);
            if first_matches.len() > 1 {
                let cands: Vec<PathBuf> = first_matches.into_iter().map(PathBuf::from).collect();
                return Err(ambiguous_volume_error(&cands));
            }
            let Some(first) = first_matches.pop() else {
                return Err(super::MissingVolume::new(rar.first()).into());
            };
            let mut parts = vec![first];
            let mut z00_upper: Option<bool> = None;
            loop {
                let idx = parts.len();
                let z_filter = (idx >= 802).then_some(z00_upper).flatten();
                let mut next_matches = old_matches(idx, z_filter);
                if next_matches.len() > 1 {
                    let cands: Vec<PathBuf> = next_matches.into_iter().map(PathBuf::from).collect();
                    return Err(ambiguous_volume_error(&cands));
                }
                let Some(next) = next_matches.pop() else {
                    break;
                };
                if idx == 801
                    && let Some(RarSet {
                        style: RarStyle::Old { upper_seq, .. },
                        ..
                    }) = rar_spelling(Path::new(&next))
                {
                    z00_upper = Some(upper_seq);
                }
                parts.push(next);
            }
            let beyond = names.iter().any(|n| {
                rar_spelling(Path::new(n)).is_some_and(|r| {
                    if r.stem != rar.stem || r.index < parts.len() {
                        return false;
                    }
                    let RarStyle::Old { upper_seq, .. } = r.style else {
                        return false;
                    };
                    if r.index >= 802 {
                        // A `.Z01` beside a lowercase `.z00` (or when the RAR
                        // never even reached `.z00`) is a separate split ZIP.
                        z00_upper.is_some_and(|want| upper_seq == want)
                    } else {
                        true
                    }
                })
            });
            if beyond && let Some(expected) = rar.volume(parts.len()) {
                return Err(super::MissingVolume::new(expected).into());
            }
            return resolved(parts);
        }
        let part_width = match rar.style {
            RarStyle::Part { width, .. } => width,
            RarStyle::Old { .. } => unreachable!(),
        };
        let part_matches = |idx: usize| -> Vec<String> {
            let mut found: Vec<String> = names
                .iter()
                .filter(|n| {
                    rar_spelling(Path::new(n)).is_some_and(|r| {
                        r.stem == rar.stem
                            && r.index == idx
                            && matches!(
                                r.style,
                                RarStyle::Part {
                                    width: rw,
                                    padded: rp,
                                    ..
                                } if rw == part_width || (rw > part_width && !rp)
                            )
                    })
                })
                .cloned()
                .collect();
            found.sort();
            found.dedup();
            found
        };
        let mut first_matches = part_matches(0);
        if first_matches.len() > 1 {
            let cands: Vec<PathBuf> = first_matches.into_iter().map(PathBuf::from).collect();
            return Err(ambiguous_volume_error(&cands));
        }
        let Some(first) = first_matches.pop() else {
            return Err(super::MissingVolume::new(rar.first()).into());
        };
        let mut parts = vec![first];
        loop {
            let idx = parts.len();
            let mut next_matches = part_matches(idx);
            if next_matches.len() > 1 {
                let cands: Vec<PathBuf> = next_matches.into_iter().map(PathBuf::from).collect();
                return Err(ambiguous_volume_error(&cands));
            }
            let Some(next) = next_matches.pop() else {
                break;
            };
            let alt_widths = colliding_rollover_widths(1, part_width, idx + 1);
            if !alt_widths.is_empty() {
                let mut others: Vec<PathBuf> = Vec::new();
                for alt_w in alt_widths {
                    let mut alt_found: Vec<PathBuf> = names
                        .iter()
                        .filter(|n| {
                            rar_spelling(Path::new(n)).is_some_and(|r| {
                                r.stem == rar.stem
                                    && r.index == 0
                                    && matches!(r.style, RarStyle::Part { width: rw, .. } if rw == alt_w)
                            })
                        })
                        .map(PathBuf::from)
                        .collect();
                    alt_found.sort();
                    alt_found.dedup();
                    others.extend(alt_found);
                }
                if !others.is_empty() {
                    return Err(ambiguous_rollover_error(
                        Path::new(&next),
                        Path::new(&parts[0]),
                        &others,
                    ));
                }
            }
            parts.push(next);
        }
        let beyond = names.iter().any(|n| {
            rar_spelling(Path::new(n)).is_some_and(|r| {
                if r.stem != rar.stem || !rar.continues_with(&r) || r.index < parts.len() {
                    return false;
                }
                if let RarStyle::Part {
                    width: b,
                    padded: false,
                    ..
                } = r.style
                    && b > part_width
                {
                    let has_padded_set = names.iter().any(|m| {
                        rar_spelling(Path::new(m)).is_some_and(|other| {
                            other.stem == rar.stem
                                && matches!(
                                    other.style,
                                    RarStyle::Part {
                                        width: ow,
                                        padded: true,
                                        ..
                                    } if ow == b
                                )
                        })
                    });
                    if has_padded_set {
                        return false;
                    }
                }
                true
            })
        });
        if beyond && let Some(expected) = rar.volume(parts.len()) {
            return Err(super::MissingVolume::new(expected).into());
        }
        return resolved(parts);
    }
    let Some((base, raw_width, padded, _)) = split_suffix_full(picked) else {
        return Ok(None);
    };
    let width = if !padded && raw_width > 3 {
        let mut matching_widths = Vec::new();
        for w in 3..=raw_width {
            let has_w = names.iter().any(|n| {
                split_suffix_full(Path::new(n))
                    .is_some_and(|(b, wf, pf, _)| b == base && wf == w && (pf || w < raw_width))
            });
            if has_w {
                matching_widths.push(w);
            }
        }
        match matching_widths.as_slice() {
            [] => raw_width,
            [only] => *only,
            many => {
                let cands: Vec<PathBuf> = many.iter().map(|&w| numbered(&base, w, 1)).collect();
                return Err(ambiguous_width_error(picked, &cands));
            }
        }
    } else {
        raw_width
    };
    let first = numbered(&base, width, 1);
    if !has(&first) {
        return Err(super::MissingVolume::new(first).into());
    }
    let mut parts = vec![first.to_string_lossy().into_owned()];
    loop {
        let next_n = parts.len() as u64 + 1;
        let next = numbered(&base, width, next_n);
        if !has(&next) {
            break;
        }
        let alt_widths = colliding_rollover_widths(3, width, next_n as usize);
        if !alt_widths.is_empty() {
            let others: Vec<PathBuf> = alt_widths
                .into_iter()
                .map(|w| numbered(&base, w, 1))
                .filter(|alt| has(alt))
                .collect();
            if !others.is_empty() {
                return Err(ambiguous_rollover_error(&next, &first, &others));
            }
        }
        parts.push(next.to_string_lossy().into_owned());
    }
    let beyond = names.iter().any(|n| {
        split_suffix_full(Path::new(n)).is_some_and(|(b, w, p, i)| {
            if b != base || i <= parts.len() as u64 {
                return false;
            }
            if w == width {
                return true;
            }
            if w > width && !p {
                let has_padded_set = names.iter().any(|m| {
                    split_suffix_full(Path::new(m))
                        .is_some_and(|(ob, ow, op, _)| ob == base && ow == w && op)
                });
                return !has_padded_set;
            }
            false
        })
    });
    if beyond {
        let expected = numbered(&base, width, parts.len() as u64 + 1);
        return Err(super::MissingVolume::new(expected).into());
    }
    resolved(parts)
}

/// Whether `primary` is the first segment of a native split ZIP by its name,
/// `<stem>.z01`.
pub fn is_split_zip(primary: &Path) -> bool {
    split_zip_naming(primary).is_some()
}

/// Segment `disk` of the native split ZIP whose first segment is `primary`
/// (`.z01` is disk 0), counting from `.z01` up and never `.zip`.
pub fn split_zip_segment(primary: &Path, disk: usize) -> Option<PathBuf> {
    split_zip_naming(primary).map(|z| z.segment(disk))
}

/// The last segment, `<stem>.zip`, of the native split ZIP whose first
/// segment is `primary`.
pub fn split_zip_last(primary: &Path) -> Option<PathBuf> {
    split_zip_naming(primary).map(|z| z.last())
}

/// The volume a set whose `parts` volumes are here is missing: the next
/// numbered one, or for a native split ZIP, the segment after its numbered
/// parts, since its `.zip` is always the last one present once it opens.
pub(crate) fn missing_volume(primary: &Path, parts: usize) -> Option<PathBuf> {
    if is_split_zip(primary) && parts > 1 {
        return split_zip_segment(primary, parts - 1);
    }
    volume_path(primary, parts)
}

fn split_zip_naming(primary: &Path) -> Option<ZipSet> {
    if rar_naming(primary).is_some() {
        return None;
    }
    zip_naming(primary).filter(|z| z.disk == Some(0))
}

/// The volumes of the set `path` starts. `need_last` refuses a split ZIP
/// without its `.zip`, which holds the index.
pub(crate) fn volume_set(path: &Path, need_last: bool) -> Result<Vec<PathBuf>> {
    let listing = DirListing::for_path(path);
    volume_set_in(path, need_last, &listing)
}

fn volume_set_in(path: &Path, need_last: bool, listing: &DirListing<'_>) -> Result<Vec<PathBuf>> {
    if rar_volume_checked_in(path, listing)?.is_none()
        && let Some(zip) = zip_volume_checked_in(path, listing)?
    {
        if zip.disk != Some(0) {
            bail!(
                "{} is not the first part of a split ZIP. Open {} instead",
                path.display(),
                zip.segment(0).display()
            );
        }
        let z01 = listing.ext_matches(
            &zip.stem,
            &[".z01", ".Z01"],
            |e| e.eq_ignore_ascii_case(".z01"),
            false,
        );
        if z01.len() > 1 {
            return Err(ambiguous_volume_error(&z01));
        }
        let mut parts = vec![path.to_path_buf()];
        loop {
            let disk = parts.len();
            let lo = format!(".z{:02}", disk + 1);
            let hi = format!(".Z{:02}", disk + 1);
            let next = listing.ext_matches(
                &zip.stem,
                &[&lo, &hi],
                |e| e.eq_ignore_ascii_case(&lo),
                false,
            );
            if next.len() > 1 {
                return Err(ambiguous_volume_error(&next));
            }
            let expected = zip.segment(disk);
            if listing.has_file(&expected) {
                parts.push(expected);
            } else {
                break;
            }
        }
        let mut last_matches = listing.ext_matches(
            &zip.stem,
            &zip.last_exts(),
            |e| e.eq_ignore_ascii_case(".zip"),
            false,
        );
        if last_matches.len() > 1 {
            return Err(ambiguous_volume_error(&last_matches));
        }
        let Some(last) = last_matches.pop() else {
            if !need_last {
                return Ok(parts);
            }
            let expected = zip.last();
            let why = format!(
                "{} is missing. It is the last part of this split ZIP and holds its index, so put \
                 it next to {} and try again. Nothing was modified",
                expected.display(),
                path.display()
            );
            return Err(super::MissingVolume::because(expected, why).into());
        };
        parts.push(last);
        return Ok(parts);
    }
    if let Some(rar) = rar_volume_checked_in(path, listing)? {
        if rar.index != 0 {
            bail!(
                "{} is not the first volume. Open {} instead",
                path.display(),
                rar.first().display()
            );
        }
        let mut volumes = vec![path.to_path_buf()];
        let mut z00_upper = false;
        loop {
            let idx = volumes.len();
            let Some(expected) = rar.volume(idx) else {
                break;
            };
            let mut next = match &rar.style {
                RarStyle::Old { .. } => {
                    let ext = expected
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| format!(".{e}"))
                        .unwrap_or_default();
                    let lo = ext.to_ascii_lowercase();
                    let hi = ext.to_ascii_uppercase();
                    if idx >= 802 {
                        // `.z01`..`.z99` overlaps with native split ZIPs: keep
                        // `.z00`/`.Z00`'s exact case so a lowercase RAR ending
                        // at `.z00` never absorbs a separate `.Z01` + `.ZIP`.
                        let target = if z00_upper { &hi } else { &lo };
                        listing.ext_matches(
                            &rar.stem,
                            &[target],
                            |e| {
                                if listing.ignores_case {
                                    e.eq_ignore_ascii_case(target)
                                } else {
                                    e == target
                                }
                            },
                            false,
                        )
                    } else {
                        listing.ext_matches(
                            &rar.stem,
                            &[&lo, &hi],
                            |e| e.eq_ignore_ascii_case(&lo),
                            false,
                        )
                    }
                }
                RarStyle::Part {
                    width, part, ext, ..
                } => {
                    let target = format!("{part}{:0width$}{ext}", idx + 1);
                    listing.ext_matches(
                        &rar.stem,
                        &[&target],
                        |e| e.eq_ignore_ascii_case(&target),
                        false,
                    )
                }
            };
            if next.len() > 1 {
                return Err(ambiguous_volume_error(&next));
            }
            let Some(next_path) = next.pop() else {
                break;
            };
            if matches!(rar.style, RarStyle::Old { .. })
                && idx == 801
                && let Some(ext) = next_path.extension().and_then(|e| e.to_str())
            {
                z00_upper = ext.as_bytes()[0].is_ascii_uppercase();
            }
            if let RarStyle::Part {
                width, part, ext, ..
            } = &rar.style
            {
                let alt_widths = colliding_rollover_widths(1, *width, idx + 1);
                if !alt_widths.is_empty() {
                    let mut others = Vec::new();
                    for alt_w in alt_widths {
                        let alt_ext = format!("{part}{:0alt_w$}{ext}", 1usize);
                        others.extend(listing.ext_matches(
                            &rar.stem,
                            &[&alt_ext],
                            |e| e.eq_ignore_ascii_case(&alt_ext),
                            true,
                        ));
                    }
                    if !others.is_empty() {
                        return Err(ambiguous_rollover_error(&next_path, &volumes[0], &others));
                    }
                }
            }
            volumes.push(next_path);
        }
        return Ok(volumes);
    }
    let Some((base, width, padded, n)) = split_suffix_full(path) else {
        return Ok(vec![path.to_path_buf()]);
    };
    if n != 1 {
        let w = resolve_numbered_width_checked(path, &base, width, padded, |p| {
            listing.has_or_journal(p)
        })?;
        bail!(
            "{} is not the first part. Open {} instead",
            path.display(),
            numbered(&base, w, 1).display()
        );
    }
    let mut parts = vec![path.to_path_buf()];
    loop {
        let next_n = parts.len() as u64 + 1;
        let next = numbered(&base, width, next_n);
        if !listing.has_file(&next) {
            // A later part on disk means this one is missing from the middle
            // of the set, not that the set ends here. Without this the
            // archive reads as cut short, and the format's message points
            // at its later parts or at salvage instead of the gap.
            if need_last {
                let resumes = (1..=GAP_LOOKAHEAD)
                    .any(|k| listing.has_file(&numbered(&base, width, next_n + k)));
                if resumes {
                    return Err(super::MissingVolume::new(next).into());
                }
            }
            return Ok(parts);
        }
        let alt_widths = colliding_rollover_widths(3, width, next_n as usize);
        if !alt_widths.is_empty() {
            let others: Vec<PathBuf> = alt_widths
                .into_iter()
                .map(|w| numbered(&base, w, 1))
                .filter(|alt| listing.has_or_journal(alt))
                .collect();
            if !others.is_empty() {
                return Err(ambiguous_rollover_error(&next, &parts[0], &others));
            }
        }
        parts.push(next);
    }
}

/// Other minimum digit widths (`>= min_width`, `!= set_width`) that format
/// 1-based volume `next_n` identically to `set_width`, returned at the
/// power-of-10 rollover boundary where the sets collide.
fn colliding_rollover_widths(min_width: usize, set_width: usize, next_n: usize) -> Vec<usize> {
    if next_n < 2 {
        return Vec::new();
    }
    let next_w = next_n.to_string().len();
    let prev_w = (next_n - 1).to_string().len();
    if next_w <= prev_w || next_w < set_width {
        return Vec::new();
    }
    if next_w == set_width {
        (min_width..set_width).collect()
    } else {
        vec![next_w]
    }
}

fn check_selected_rollover(
    naming: &VolumeNaming,
    primary: &Path,
    path: &Path,
    next_n: usize,
    listings: &[DirListing<'_>],
) -> Result<()> {
    let mut others: Vec<PathBuf> = Vec::new();
    match naming {
        VolumeNaming::Numbered { base, width } => {
            let alt_widths = colliding_rollover_widths(3, *width, next_n);
            for alt_w in alt_widths {
                let Some(alt_name) = numbered(base, alt_w, 1)
                    .file_name()
                    .map(std::ffi::OsStr::to_os_string)
                else {
                    continue;
                };
                for listing in listings {
                    let cand = listing.parent.join(&alt_name);
                    if listing.has_or_journal(&cand)
                        && !others.iter().any(|o| crate::fsutil::same_path(o, &cand))
                    {
                        others.push(cand);
                    }
                }
            }
        }
        VolumeNaming::Rar(RarSet {
            stem,
            style: RarStyle::Part {
                width, part, ext, ..
            },
            ..
        }) => {
            let alt_widths = colliding_rollover_widths(1, *width, next_n);
            let Some(stem_name) = stem.file_name().map(std::ffi::OsStr::to_os_string) else {
                return Ok(());
            };
            for alt_w in alt_widths {
                let alt_ext = format!("{part}{:0alt_w$}{ext}", 1usize);
                for listing in listings {
                    let dir_stem = listing.parent.join(&stem_name);
                    for cand in listing.ext_matches(
                        &dir_stem,
                        &[&alt_ext],
                        |e| e.eq_ignore_ascii_case(&alt_ext),
                        true,
                    ) {
                        if !others.iter().any(|o| crate::fsutil::same_path(o, &cand)) {
                            others.push(cand);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    if !others.is_empty() {
        return Err(ambiguous_rollover_error(path, primary, &others));
    }
    Ok(())
}

/// How many numbers past a missing part to look for a later one. A few
/// covers a part or two lost from a set without listing the folder.
const GAP_LOOKAHEAD: u64 = 4;

/// `game.7z.001` is `("game.7z", 3, true, 1)`. Only names with a real
/// extension before the number count, so a file that just happens to end in
/// digits isn't mistaken for a volume.
fn split_suffix_full(path: &Path) -> Option<(PathBuf, usize, bool, u64)> {
    let name = path.file_name()?.to_str()?;
    let (stem, digits) = name.rsplit_once('.')?;
    if digits.len() < 3 || !digits.bytes().all(|b| b.is_ascii_digit()) || !stem.contains('.') {
        return None;
    }
    Some((
        path.with_file_name(stem),
        digits.len(),
        digits.starts_with('0'),
        digits.parse().ok()?,
    ))
}

/// `game.7z.001` is `("game.7z", 3, 1)`. Only names with a real extension
/// before the number count, so a file that just happens to end in digits
/// isn't mistaken for a volume.
pub(crate) fn split_suffix(path: &Path) -> Option<(PathBuf, usize, u64)> {
    let (base, width, _, n) = split_suffix_full(path)?;
    Some((base, width, n))
}

fn format_candidates(candidates: &[PathBuf]) -> String {
    match candidates {
        [] => String::new(),
        [only] => only.display().to_string(),
        [a, b] => format!("{} and {}", a.display(), b.display()),
        [head @ .., last] => {
            let prefix = head
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("{prefix} and {}", last.display())
        }
    }
}

fn ambiguous_width_error(path: &Path, candidates: &[PathBuf]) -> anyhow::Error {
    anyhow!(
        "{} could belong to more than one split set ({}). Move one of those sets away. Nothing \
         was modified",
        path.display(),
        format_candidates(candidates)
    )
}

fn ambiguous_rollover_error(shared: &Path, first: &Path, others: &[PathBuf]) -> anyhow::Error {
    let mut sets = Vec::with_capacity(1 + others.len());
    sets.push(first.to_path_buf());
    sets.extend_from_slice(others);
    let target = if others.len() == 1 {
        format!("{} and its set", others[0].display())
    } else {
        format!("{} and their sets", format_candidates(others))
    };
    anyhow!(
        "{} could belong to more than one split set ({}). Move {target} away. Nothing was \
         modified",
        shared.display(),
        format_candidates(&sets),
    )
}

fn ambiguous_volume_error(candidates: &[PathBuf]) -> anyhow::Error {
    if candidates.len() == 2 {
        anyhow!(
            "{} and {} are both named as one volume of this archive. Move one of them away. \
             Nothing was modified",
            candidates[0].display(),
            candidates[1].display()
        )
    } else {
        anyhow!(
            "{} are all named as one volume of this archive. Move the extra ones away. Nothing \
             was modified",
            format_candidates(candidates)
        )
    }
}

fn distinct_disk_matches(candidates: Vec<PathBuf>, with_journal: bool) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for cand in candidates {
        let present = if with_journal {
            exists_or_journal(&cand)
        } else {
            cand.exists()
        };
        if !present {
            continue;
        }
        if !found.iter().any(|f| crate::fsutil::same_path(f, &cand)) {
            found.push(cand);
        }
    }
    found
}

/// One folder's sorted UTF-8 filenames shared across a discovery pass so
/// probing every volume in a split set or scanning a watch folder never
/// repeats `fs::read_dir`.
struct DirListing<'a> {
    parent: PathBuf,
    ignores_case: bool,
    from_disk: bool,
    names: Option<std::borrow::Cow<'a, [String]>>,
}

impl<'a> DirListing<'a> {
    fn for_path(path: &Path) -> DirListing<'static> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        DirListing::read(parent)
    }

    fn read(parent: &Path) -> DirListing<'static> {
        let ignores_case = crate::platform::ignores_case(parent);
        let names = fs::read_dir(parent).ok().map(|entries| {
            let mut list: Vec<String> = entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            list.sort();
            std::borrow::Cow::Owned(list)
        });
        DirListing {
            parent: parent.to_path_buf(),
            ignores_case,
            from_disk: true,
            names,
        }
    }

    fn borrowed(parent: &Path, ignores_case: bool, sorted_names: &'a [String]) -> Self {
        Self {
            parent: parent.to_path_buf(),
            ignores_case,
            from_disk: true,
            names: Some(std::borrow::Cow::Borrowed(sorted_names)),
        }
    }

    #[cfg(test)]
    fn from_names(
        parent: &Path,
        ignores_case: bool,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> DirListing<'static> {
        let mut names: Vec<String> = names.into_iter().map(Into::into).collect();
        names.sort();
        DirListing {
            parent: parent.to_path_buf(),
            ignores_case,
            from_disk: false,
            names: Some(std::borrow::Cow::Owned(names)),
        }
    }

    fn has_file(&self, path: &Path) -> bool {
        if let (Some(name), Some(names)) = (path.file_name().and_then(|n| n.to_str()), &self.names)
        {
            let exact = names.binary_search_by(|n| n.as_str().cmp(name)).is_ok();
            if exact {
                return !self.from_disk || path.exists();
            }
            if !self.ignores_case {
                return false;
            }
            if !self.from_disk {
                return names.iter().any(|n| n.eq_ignore_ascii_case(name));
            }
            return path.exists();
        }
        self.from_disk && path.exists()
    }

    fn has_or_journal(&self, path: &Path) -> bool {
        if self.has_file(path) {
            return true;
        }
        let mut journal = path.as_os_str().to_owned();
        journal.push(".hatchzip");
        self.has_file(Path::new(&journal))
    }

    fn ext_matches(
        &self,
        stem: &Path,
        fallback_exts: &[&str],
        ext_matches: impl Fn(&str) -> bool,
        with_journal: bool,
    ) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = Vec::new();
        if let (Some(stem_name), Some(names)) =
            (stem.file_name().and_then(|n| n.to_str()), &self.names)
        {
            let mut matching: Vec<PathBuf> = Vec::new();
            let mut consider = |name: &str, rest: &str| {
                if !rest.starts_with('.') {
                    return;
                }
                if ext_matches(rest) {
                    let full = self.parent.join(name);
                    if !self.from_disk || full.exists() {
                        matching.push(full);
                    }
                } else if with_journal
                    && let Some(inner) = rest.strip_suffix(".hatchzip")
                    && ext_matches(inner)
                {
                    let journal = self.parent.join(name);
                    if !self.from_disk || journal.exists() {
                        matching.push(self.parent.join(&name[..name.len() - ".hatchzip".len()]));
                    }
                }
            };
            if !self.ignores_case {
                let start = names.partition_point(|n| n.as_str() < stem_name);
                for name in &names[start..] {
                    let Some(rest) = name.strip_prefix(stem_name) else {
                        break;
                    };
                    consider(name, rest);
                }
                matching.sort();
                matching.dedup();
                found = matching;
            } else {
                let stem_len = stem_name.len();
                for name in names.iter() {
                    if name.is_char_boundary(stem_len)
                        && name[..stem_len].eq_ignore_ascii_case(stem_name)
                    {
                        consider(name, &name[stem_len..]);
                    }
                }
                matching.sort();
                for cand in matching {
                    let dup = if self.from_disk {
                        found.iter().any(|f| crate::fsutil::same_path(f, &cand))
                    } else {
                        found.iter().any(|f| {
                            f.to_string_lossy()
                                .eq_ignore_ascii_case(&cand.to_string_lossy())
                        })
                    };
                    if !dup {
                        found.push(cand);
                    }
                }
            }
        }
        let covered_by_listing = self.names.is_some()
            && stem
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| !self.ignores_case || s.is_ascii());
        if found.is_empty() && self.from_disk && !covered_by_listing {
            let fallback: Vec<PathBuf> = fallback_exts
                .iter()
                .map(|ext| {
                    let mut s = stem.as_os_str().to_owned();
                    s.push(ext);
                    PathBuf::from(s)
                })
                .collect();
            found = distinct_disk_matches(fallback, with_journal);
        }
        found
    }
}

/// Resolves the set's padding width (`3..=width`) when `path` is an unpadded
/// rollover volume such as `game.7z.1000`, refusing when more than one width
/// has volumes in the folder.
fn resolve_numbered_width_checked(
    path: &Path,
    base: &Path,
    width: usize,
    padded: bool,
    exists: impl Fn(&Path) -> bool,
) -> Result<usize> {
    if padded || width <= 3 {
        return Ok(width);
    }
    let mut matches = Vec::new();
    for w in 3..=width {
        let edge = u32::try_from(w - 1)
            .ok()
            .and_then(|e| 10u64.checked_pow(e))
            .map(|p| p - 1);
        if [Some(1), Some(2), Some(999), edge]
            .into_iter()
            .flatten()
            .any(|k| exists(&numbered(base, w, k)))
        {
            matches.push(w);
        }
    }
    match matches.as_slice() {
        [] => Ok(width),
        [only] => Ok(*only),
        many => {
            let cands: Vec<PathBuf> = many.iter().map(|&w| numbered(base, w, 1)).collect();
            Err(ambiguous_width_error(path, &cands))
        }
    }
}

fn exists_or_journal(path: &Path) -> bool {
    if path.exists() {
        return true;
    }
    let mut journal = path.as_os_str().to_owned();
    journal.push(".hatchzip");
    Path::new(&journal).exists()
}

fn numbered(base: &Path, width: usize, n: u64) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(format!(".{n:0width$}"));
    PathBuf::from(s)
}

/// Reads the joined archive. Parts or regions that were already truncated
/// away read as zeros: format parsers scan backwards over them looking for
/// end records, and zeros never match a signature.
pub struct Reader {
    parts: Arc<[Part]>,
    /// Weak, so a reader left over never keeps the archive open or locked
    /// after its storage is gone.
    first: Weak<RwLock<platform::Exclusive>>,
    /// The other volumes of a split set handed over open: see
    /// [`Storage::later`].
    later: Arc<[Option<File>]>,
    /// The other volumes are still opened by path, one at a time, so a set
    /// of hundreds of volumes doesn't need hundreds of handles.
    open: Option<(usize, File)>,
    tail: Option<Arc<Tail>>,
    len: u64,
    pos: u64,
    reads: Arc<Reads>,
    /// The pass from the disk this reader is in ([`Reads::from_disk`]), the
    /// part it reads, and what that pass knows of it. Dropped with the pass,
    /// at the first read after it.
    uncached: Option<(u64, usize, platform::Uncached)>,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.pos;
        let disk = self.reads.from_disk.load(Ordering::Relaxed) > 0;
        let (n, cached) = self.read_at_pos(buf, disk).inspect_err(|_| {
            self.reads.gaps.fetch_add(1, Ordering::Relaxed);
        })?;
        misread_once(from, &mut buf[..n]);
        if cached {
            misread_cached(from, &mut buf[..n]);
            if disk {
                self.reads.cache_answered.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.reads.done.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Lets the test suite have one read return a wrong byte, as a failing drive
/// or cable might: the byte at the archive offset `HATCHZIP_MISREAD_ONCE`
/// names comes back changed the one time it is read in a process, and as
/// it is every time after. Release builds ignore it.
fn misread_once(from: u64, read: &mut [u8]) {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;
    static AT: OnceLock<Option<u64>> = OnceLock::new();
    static DONE: AtomicBool = AtomicBool::new(false);
    if !cfg!(debug_assertions) {
        return;
    }
    let at = *AT.get_or_init(|| std::env::var("HATCHZIP_MISREAD_ONCE").ok()?.parse().ok());
    if let Some(at) = at
        && at >= from
        && at - from < read.len() as u64
        && !DONE.swap(true, Ordering::Relaxed)
    {
        read[(at - from) as usize] ^= 0x55;
    }
}

/// Lets the test suite have the system's cache hold a wrong byte: the byte
/// at the archive offset `HATCHZIP_MISREAD_CACHED` names comes back changed
/// from every read but one that goes to the disk ([`Reads::from_disk`]).
/// With `HATCHZIP_CACHE_KEPT` set, no read can go past the cache, as on a
/// network share. Release builds ignore both.
fn misread_cached(from: u64, read: &mut [u8]) {
    if let Some(at) = misread_cached_at()
        && at >= from
        && at - from < read.len() as u64
    {
        read[(at - from) as usize] ^= 0x55;
    }
}

/// The archive offset `HATCHZIP_MISREAD_CACHED` names (see
/// [`misread_cached`]), in a debug build.
pub(super) fn misread_cached_at() -> Option<u64> {
    use std::sync::OnceLock;
    static AT: OnceLock<Option<u64>> = OnceLock::new();
    if !cfg!(debug_assertions) {
        return None;
    }
    *AT.get_or_init(|| std::env::var("HATCHZIP_MISREAD_CACHED").ok()?.parse().ok())
}

fn cache_kept() -> bool {
    cfg!(debug_assertions) && std::env::var_os("HATCHZIP_CACHE_KEPT").is_some()
}

impl Reader {
    /// `disk` reads past the system's cache: see [`Reads::from_disk`].
    /// Returns how much was read and whether the system's cache may have
    /// answered the read.
    fn read_at_pos(&mut self, buf: &mut [u8], disk: bool) -> io::Result<(usize, bool)> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok((0, false));
        }
        let live_end = match &self.tail {
            Some(t) if self.pos >= t.start => {
                let at = (self.pos - t.start) as usize;
                let src = t.bytes.get(at..).unwrap_or(&[]);
                let n = src.len().min(buf.len());
                buf[..n].copy_from_slice(&src[..n]);
                self.pos += n as u64;
                return Ok((n, false));
            }
            Some(t) => t.start,
            None => self.len,
        };
        let i = self.parts.partition_point(|p| p.start <= self.pos) - 1;
        let pass = self.reads.passes.load(Ordering::Relaxed);
        match &self.uncached {
            _ if !disk => self.uncached = None,
            Some((p, j, _)) if (*p, *j) == (pass, i) => {}
            _ => self.uncached = Some((pass, i, platform::Uncached::default())),
        }
        let mut read_at = |f: &File, buf: &mut [u8], at| match &mut self.uncached {
            Some((_, _, u)) => u
                .read_at(f, buf, at)
                .map(|(n, past)| (n, !past || cache_kept())),
            None => platform::read_at(f, buf, at).map(|n| (n, true)),
        };
        let part = &self.parts[i];
        let room = (part.start + part.len).min(live_end) - self.pos;
        let room = room.min(buf.len() as u64) as usize;
        let at = self.pos - part.start;
        let (n, cached) = if i == 0 {
            let first = self
                .first
                .upgrade()
                .ok_or_else(|| io::Error::other("the archive is no longer open"))?;
            let first = first.read().unwrap_or_else(PoisonError::into_inner);
            read_at(&first, &mut buf[..room], at)?
        } else {
            if self.open.as_ref().is_none_or(|(j, _)| *j != i) {
                let file = if let Some(watch) = &self.reads.watch {
                    let f = match self.later.get(i - 1) {
                        Some(Some(held)) => held.try_clone()?,
                        Some(None) => return Err(io::Error::other(DownloadChanged)),
                        None => platform::open_read_no_follow(&part.path)
                            .map_err(|_| io::Error::other(DownloadChanged))?,
                    };
                    watch.check_file(&part.path, &f)?;
                    Some(f)
                } else {
                    match self.later.get(i - 1) {
                        Some(held) => held.as_ref().and_then(|f| f.try_clone().ok()),
                        None => File::open(&part.path).ok(),
                    }
                };
                self.open = file.map(|f| (i, f));
            }
            match &self.open {
                Some((_, f)) => read_at(f, &mut buf[..room], at)?,
                None => (0, false),
            }
        };
        let n = if n == 0 {
            if self.reads.watch.is_some() {
                return Err(io::Error::other(DownloadChanged));
            }
            self.reads.gaps.fetch_add(1, Ordering::Relaxed);
            buf[..room].fill(0);
            room
        } else {
            n
        };
        self.pos += n as u64;
        Ok((n, cached))
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = pos.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad seek"))?;
        Ok(self.pos)
    }
}

/// How the volumes of a RAR set are named, and which one a path is.
struct RarSet {
    /// The path without the part of the name that changes.
    stem: PathBuf,
    style: RarStyle,
    /// 0 for the first volume.
    index: usize,
}

enum RarStyle {
    /// `name.part1.rar`, `name.Part01.RAR`: literal `.part` and `.rar`
    /// spellings and the minimum digit width are kept.
    Part {
        width: usize,
        padded: bool,
        part: String,
        ext: String,
    },
    /// `name.rar`, `name.r00`, `name.r01`, ..., `name.r99`, `name.s00`, ...
    Old { first_ext: String, upper_seq: bool },
}

impl RarSet {
    fn first(&self) -> PathBuf {
        self.volume(0).expect("the first volume always has a name")
    }

    /// `None` past `name.z99`, the last name the old style has.
    fn volume(&self, index: usize) -> Option<PathBuf> {
        let mut name = self.stem.as_os_str().to_owned();
        match &self.style {
            RarStyle::Part {
                width, part, ext, ..
            } => {
                name.push(format!("{part}{:0width$}{ext}", index.checked_add(1)?));
            }
            RarStyle::Old { first_ext, .. } if index == 0 => name.push(first_ext),
            RarStyle::Old { upper_seq, .. } => {
                let n = index - 1;
                let (base, max) = if *upper_seq {
                    (b'R', b'Z')
                } else {
                    (b'r', b'z')
                };
                let letter = u8::try_from(n / 100)
                    .ok()
                    .and_then(|l| base.checked_add(l))
                    .filter(|l| *l <= max)?;
                name.push(format!(".{}{:02}", letter as char, n % 100));
            }
        }
        Some(PathBuf::from(name))
    }

    /// Resolves ambiguous first-volume naming when constructed from a later
    /// volume, refusing when multiple rollover widths or case variants exist.
    fn resolve_disk_checked_in(&mut self, path: &Path, listing: &DirListing<'_>) -> Result<()> {
        match &mut self.style {
            RarStyle::Part {
                width,
                padded,
                part,
                ext,
            } => {
                if !*padded && self.index > 0 && *width > 1 {
                    let max_w = *width;
                    let mut matches = Vec::new();
                    for w in 1..=max_w {
                        let edge = (w >= 3)
                            .then(|| {
                                u32::try_from(w - 1)
                                    .ok()
                                    .and_then(|e| 10usize.checked_pow(e))
                                    .map(|p| p - 1)
                            })
                            .flatten();
                        let probes = (1usize..=9).chain((w >= 3).then_some(10)).chain(edge);
                        let found = probes.into_iter().any(|n| {
                            let probe_ext = format!("{part}{n:0w$}{ext}");
                            !listing
                                .ext_matches(
                                    &self.stem,
                                    &[&probe_ext],
                                    |e| e.eq_ignore_ascii_case(&probe_ext),
                                    n == 1,
                                )
                                .is_empty()
                        });
                        if found {
                            matches.push(w);
                        }
                    }
                    match matches.as_slice() {
                        [] => {}
                        [only] => *width = *only,
                        many => {
                            let cands: Vec<PathBuf> = many
                                .iter()
                                .map(|&w| {
                                    let first_ext = format!("{part}{:0w$}{ext}", 1usize);
                                    listing
                                        .ext_matches(
                                            &self.stem,
                                            &[&first_ext],
                                            |e| e.eq_ignore_ascii_case(&first_ext),
                                            true,
                                        )
                                        .into_iter()
                                        .next()
                                        .unwrap_or_else(|| {
                                            let mut s = self.stem.as_os_str().to_owned();
                                            s.push(&first_ext);
                                            PathBuf::from(s)
                                        })
                                })
                                .collect();
                            return Err(ambiguous_width_error(path, &cands));
                        }
                    }
                }
                let first_ext = format!("{part}{:0width$}{ext}", 1usize);
                let first_matches = listing.ext_matches(
                    &self.stem,
                    &[&first_ext],
                    |e| e.eq_ignore_ascii_case(&first_ext),
                    true,
                );
                if first_matches.len() > 1 {
                    return Err(ambiguous_volume_error(&first_matches));
                }
                if let Some(only) = first_matches.first()
                    && let Some(found) = rar_spelling(only)
                    && let RarStyle::Part {
                        part: fp, ext: fe, ..
                    } = found.style
                {
                    *part = fp;
                    *ext = fe;
                }
            }
            RarStyle::Old {
                first_ext,
                upper_seq,
            } => {
                let r00 = listing.ext_matches(
                    &self.stem,
                    &[".r00", ".R00"],
                    |e| e.eq_ignore_ascii_case(".r00"),
                    false,
                );
                if r00.len() > 1 {
                    return Err(ambiguous_volume_error(&r00));
                }
                if self.index == 0 {
                    if let Some(only) = r00.first()
                        && let Some(ext) = only.extension().and_then(|e| e.to_str())
                    {
                        *upper_seq = ext.as_bytes()[0].is_ascii_uppercase();
                    }
                    if !r00.is_empty() {
                        let rar_first = listing.ext_matches(
                            &self.stem,
                            &[".rar", ".Rar", ".RAR"],
                            |e| e.eq_ignore_ascii_case(".rar"),
                            true,
                        );
                        if rar_first.len() > 1 {
                            return Err(ambiguous_volume_error(&rar_first));
                        }
                    }
                } else {
                    if self.index > 800 {
                        let y99 = listing.ext_matches(
                            &self.stem,
                            &[".y99", ".Y99"],
                            |e| e.eq_ignore_ascii_case(".y99"),
                            false,
                        );
                        if y99.is_empty() {
                            return Ok(());
                        }
                        if y99.len() > 1 {
                            return Err(ambiguous_volume_error(&y99));
                        }
                        if self.index >= 802 {
                            let z00 = listing.ext_matches(
                                &self.stem,
                                &[".z00", ".Z00"],
                                |e| e.eq_ignore_ascii_case(".z00"),
                                false,
                            );
                            if z00.len() > 1 {
                                return Err(ambiguous_volume_error(&z00));
                            }
                            let mut expected = self.stem.as_os_str().to_owned();
                            if !z00.is_empty() {
                                expected.push(if *upper_seq { ".Z00" } else { ".z00" });
                            } else {
                                expected.push(if *upper_seq { ".Y99" } else { ".y99" });
                            }
                            if !listing.has_file(Path::new(&expected)) {
                                return Ok(());
                            }
                        }
                    }
                    let rar_first = listing.ext_matches(
                        &self.stem,
                        &[".rar", ".Rar", ".RAR"],
                        |e| e.eq_ignore_ascii_case(".rar"),
                        true,
                    );
                    if rar_first.len() > 1 {
                        return Err(ambiguous_volume_error(&rar_first));
                    }
                    if let Some(only) = rar_first.first()
                        && let Some(ext) = only.extension().and_then(|e| e.to_str())
                    {
                        *first_ext = format!(".{ext}");
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether `other` can follow `self` in the same set (including unpadded
    /// digit-width rollovers such as `part9.rar` to `part10.rar`).
    fn continues_with(&self, other: &RarSet) -> bool {
        match (&self.style, &other.style) {
            (
                RarStyle::Part { width: a, .. },
                RarStyle::Part {
                    width: b,
                    padded: b_padded,
                    ..
                },
            ) => *b == *a || (*b > *a && !b_padded),
            (RarStyle::Old { .. }, RarStyle::Old { .. }) => true,
            _ => false,
        }
    }

    fn has_volume_in(&self, index: usize, listing: &DirListing<'_>) -> bool {
        self.volume(index).is_some_and(|p| listing.has_file(&p))
    }

    fn has_first_in(&self, listing: &DirListing<'_>) -> bool {
        self.volume(0).is_some_and(|p| listing.has_or_journal(&p))
    }
}

/// Recognises a volume of a RAR set by its name, refusing width or case
/// ambiguities before anything is opened.
fn rar_volume_checked_in(path: &Path, listing: &DirListing<'_>) -> Result<Option<RarSet>> {
    let Some(set) = rar_naming_checked_in(path, listing)? else {
        return Ok(None);
    };
    if matches!(set.style, RarStyle::Old { .. }) && set.index == 0 && !set.has_volume_in(1, listing)
    {
        return Ok(None);
    }
    Ok(Some(set))
}

/// A bare `name.rar` can be the first volume even with `name.r00` gone.
fn rar_naming_checked_in(path: &Path, listing: &DirListing<'_>) -> Result<Option<RarSet>> {
    let Some(mut set) = rar_spelling(path) else {
        return Ok(None);
    };
    set.resolve_disk_checked_in(path, listing)?;
    // A .zNN can also be a ZIP volume. Old RAR names are used for normal
    // discovery only where the first volume and, for .zNN, .y99 (and for
    // .z01..z99, a same-case .z00) exist.
    if matches!(set.style, RarStyle::Old { .. })
        && set.index > 0
        && (!set.has_first_in(listing)
            || (set.index > 800
                && listing
                    .ext_matches(
                        &set.stem,
                        &[".y99", ".Y99"],
                        |e| e.eq_ignore_ascii_case(".y99"),
                        false,
                    )
                    .is_empty())
            || (set.index >= 802 && {
                let any_z00 = !listing
                    .ext_matches(
                        &set.stem,
                        &[".z00", ".Z00"],
                        |e| e.eq_ignore_ascii_case(".z00"),
                        false,
                    )
                    .is_empty();
                if any_z00 {
                    !set.has_volume_in(801, listing)
                } else {
                    !set.has_volume_in(800, listing)
                }
            }))
    {
        return Ok(None);
    }
    Ok(Some(set))
}

fn rar_naming(path: &Path) -> Option<RarSet> {
    let listing = DirListing::for_path(path);
    rar_naming_checked_in(path, &listing).ok().flatten()
}

fn rar_spelling(path: &Path) -> Option<RarSet> {
    let name = path.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    if ext.eq_ignore_ascii_case("rar") {
        let digit_start = stem
            .as_bytes()
            .iter()
            .rposition(|b| !b.is_ascii_digit())
            .map_or(0, |i| i + 1);
        let digits = &stem[digit_start..];
        if !digits.is_empty()
            && digit_start > 5
            && stem.as_bytes()[digit_start - 5..digit_start].eq_ignore_ascii_case(b".part")
        {
            let n: usize = digits.parse().ok()?;
            return Some(RarSet {
                stem: path.with_file_name(&stem[..digit_start - 5]),
                style: RarStyle::Part {
                    width: digits.len(),
                    padded: digits.starts_with('0'),
                    part: stem[digit_start - 5..digit_start].to_owned(),
                    ext: name[stem.len()..].to_owned(),
                },
                index: n.checked_sub(1)?,
            });
        }
        return Some(RarSet {
            stem: path.with_file_name(stem),
            style: RarStyle::Old {
                first_ext: name[stem.len()..].to_owned(),
                upper_seq: ext.as_bytes()[0].is_ascii_uppercase(),
            },
            index: 0,
        });
    }
    let bytes = ext.as_bytes();
    if bytes.len() == 3
        && (b'r'..=b'z').contains(&bytes[0].to_ascii_lowercase())
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
    {
        let n = usize::from(bytes[0].to_ascii_lowercase() - b'r') * 100
            + usize::from(bytes[1] - b'0') * 10
            + usize::from(bytes[2] - b'0');
        let upper_seq = bytes[0].is_ascii_uppercase();
        return Some(RarSet {
            stem: path.with_file_name(stem),
            style: RarStyle::Old {
                first_ext: if upper_seq { ".RAR" } else { ".rar" }.into(),
                upper_seq,
            },
            index: n + 1,
        });
    }
    None
}

/// How the volumes of a set are named when some were picked from other
/// folders: a picked file stands for the volume whose name it has.
enum VolumeNaming {
    Rar(RarSet),
    /// `name.001`, `name.002`, ...: the number's width is kept.
    Numbered {
        base: PathBuf,
        width: usize,
    },
    /// `name.z01`, `name.z02`, ..., and last `name.zip`.
    Zip(ZipSet),
}

impl VolumeNaming {
    /// The naming of the set whose first volume is `primary`.
    fn of_first(primary: &Path) -> Option<Self> {
        if let Some(zip) = split_zip_naming(primary) {
            return Some(Self::Zip(zip));
        }
        if let Some(rar) = rar_naming(primary) {
            return (rar.index == 0).then_some(Self::Rar(rar));
        }
        let (base, width, n) = split_suffix(primary)?;
        (n == 1).then_some(Self::Numbered { base, width })
    }

    /// The volume `index` of the numbered run, next to the first volume. A
    /// split ZIP's `.zip` is not one of them: see [`Self::last`].
    fn volume(&self, index: usize) -> Option<PathBuf> {
        match self {
            Self::Rar(rar) => rar.volume(index),
            Self::Numbered { base, width } => Some(numbered(base, *width, index as u64 + 1)),
            Self::Zip(zip) => Some(zip.segment(index)),
        }
    }

    /// The volume that ends the set whatever its count, next to the first.
    fn last(&self) -> Option<PathBuf> {
        match self {
            Self::Zip(zip) => Some(zip.last()),
            _ => None,
        }
    }

    /// Candidate filenames for the ending volume (`.zip`, `.Zip`, `.ZIP`), in
    /// preference order, so a picked folder on a case-sensitive filesystem
    /// finds `Game.Zip` beside `Game.Z02`.
    fn last_candidates(&self) -> Vec<std::ffi::OsString> {
        match self {
            Self::Zip(zip) => zip
                .last_exts()
                .into_iter()
                .filter_map(|ext| {
                    zip.named(ext)
                        .file_name()
                        .map(std::ffi::OsStr::to_os_string)
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The index of the volume after the first that `path` is named as, in
    /// whatever folder it is. A split ZIP's `.zip` counts as one too.
    fn continuation(&self, path: &Path) -> Option<usize> {
        path.file_name()?;
        let index = match self {
            Self::Rar(_) => rar_spelling(path)?.index,
            Self::Numbered { .. } => usize::try_from(split_suffix(path)?.2.checked_sub(1)?).ok()?,
            Self::Zip(zip) => match zip_naming(path)? {
                ZipSet {
                    disk: Some(disk), ..
                } => disk,
                ZipSet {
                    stem, disk: None, ..
                } => {
                    let same = zip
                        .stem
                        .file_name()
                        .is_some_and(|s| crate::fsutil::same_name(&stem, s));
                    return same.then_some(usize::MAX);
                }
            },
        };
        let same = self
            .volume(index)
            .as_deref()
            .and_then(Path::file_name)
            .is_some_and(|v| crate::fsutil::same_name(path, v));
        (index > 0 && same).then_some(index)
    }
}

/// How the segments of a native split ZIP are named: `game.z01`, `game.z02`,
/// ..., `game.z99`, `game.z100`, ..., and last `game.zip`, which holds the
/// index. Info-ZIP `zip -s`, WinZip and WinRAR write them so.
struct ZipSet {
    /// The path without its extension.
    stem: PathBuf,
    /// The disk a `.zNN` segment is (`.z01` is 0), `None` for the `.zip`.
    disk: Option<usize>,
    /// Whether numbered segments use uppercase `.ZNN`.
    upper_z: bool,
    /// Exact `.zip` / `.Zip` / `.ZIP` spelling when parsed from the last segment.
    zip_ext: Option<String>,
}

impl ZipSet {
    fn named(&self, ext: &str) -> PathBuf {
        let mut name = self.stem.as_os_str().to_owned();
        name.push(ext);
        PathBuf::from(name)
    }

    fn segment(&self, disk: usize) -> PathBuf {
        let z = if self.upper_z { 'Z' } else { 'z' };
        self.named(&format!(".{z}{:02}", disk + 1))
    }

    fn last_exts(&self) -> [&'static str; 3] {
        if self.upper_z {
            [".ZIP", ".Zip", ".zip"]
        } else {
            [".zip", ".Zip", ".ZIP"]
        }
    }

    fn last_with(&self, exists: impl Fn(&Path) -> bool) -> PathBuf {
        if let Some(ext) = &self.zip_ext {
            return self.named(ext);
        }
        for ext in self.last_exts() {
            let p = self.named(ext);
            if exists(&p) {
                return p;
            }
        }
        self.named(if self.upper_z { ".ZIP" } else { ".zip" })
    }

    fn last(&self) -> PathBuf {
        self.last_with(exists_or_journal)
    }
}

/// A native split ZIP segment by its name alone: any `.zNN`, and any `.zip`.
fn zip_naming(path: &Path) -> Option<ZipSet> {
    let name = path.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    let upper_z = ext.as_bytes()[0].is_ascii_uppercase();
    let lower = ext.to_ascii_lowercase();
    let (disk, zip_ext) = if lower == "zip" {
        (None, Some(name[stem.len()..].to_owned()))
    } else {
        let digits = lower.strip_prefix('z')?;
        // `.z01` to `.z99`, then `.z100` with no padding.
        if digits.len() < 2
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || (digits.len() > 2 && digits.starts_with('0'))
        {
            return None;
        }
        let n: usize = digits.parse().ok()?;
        (Some(n.checked_sub(1)?), None)
    };
    Some(ZipSet {
        stem: path.with_file_name(stem),
        disk,
        upper_z,
        zip_ext,
    })
}

/// The native split ZIP `path` is a segment of, refusing conflicting case
/// variants of `.z01` or `.zip` in the same folder.
fn zip_volume_checked_in(path: &Path, listing: &DirListing<'_>) -> Result<Option<ZipSet>> {
    let Some(mut set) = zip_naming(path) else {
        return Ok(None);
    };
    let z01 = listing.ext_matches(
        &set.stem,
        &[".z01", ".Z01"],
        |e| e.eq_ignore_ascii_case(".z01"),
        true,
    );
    if z01.len() > 1 {
        return Err(ambiguous_volume_error(&z01));
    }
    if set.disk.is_none() && z01.is_empty() {
        return Ok(None);
    }
    if let Some(first) = z01.first()
        && let Some(ext) = first.extension().and_then(|e| e.to_str())
    {
        set.upper_z = ext.as_bytes()[0].is_ascii_uppercase();
    }
    let zips = listing.ext_matches(
        &set.stem,
        &set.last_exts(),
        |e| e.eq_ignore_ascii_case(".zip"),
        true,
    );
    if zips.len() > 1 {
        return Err(ambiguous_volume_error(&zips));
    }
    Ok(Some(set))
}

fn zip_first_volume_checked_in(path: &Path, listing: &DirListing<'_>) -> Result<Option<PathBuf>> {
    Ok(zip_volume_checked_in(path, listing)?.map(|zip| zip.segment(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_checks_the_open_handle_even_when_the_original_name_is_restored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("game.zip");
        let original = dir.path().join("original");
        fs::write(&path, b"first")?;
        let expected = platform::path_identity(&path)?;
        fs::rename(&path, &original)?;
        fs::write(&path, b"other")?;
        let mut storage = Storage::open(&path, false)?;
        fs::rename(&path, dir.path().join("replacement"))?;
        fs::rename(original, &path)?;
        storage.count_reads(Arc::new(Reads::watching(Arc::new(Watch {
            id: "job".into(),
            resume: false,
            parts: [(path, expected)].into(),
        }))));
        assert!(
            storage
                .check_download()
                .unwrap_err()
                .is::<DownloadChanged>()
        );
        Ok(())
    }

    #[test]
    fn recorded_split_offsets_must_fit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("example.zip.001");
        let second = dir.path().join("example.zip.002");
        fs::write(&first, b"a")?;
        let storage =
            Storage::from_parts(&[(first.clone(), u64::MAX - 1), (second.clone(), 1)], false)?;
        assert_eq!(storage.parts()[1].start, u64::MAX - 1);
        assert_eq!(storage.original_len(), u64::MAX);
        drop(storage);

        let error = Storage::from_parts(&[(first, u64::MAX - 1), (second.clone(), 2)], false)
            .err()
            .expect("a joined length above u64::MAX must fail");
        assert_eq!(
            format!("{error:#}"),
            format!(
                "the volumes up to {} add up to more than 16 EiB, which no archive reaches. \
                 Nothing was modified. Check that the parts belong to one set",
                second.display()
            )
        );
        Ok(())
    }

    /// A read answered with zeros because a volume is gone is counted, so
    /// nothing decoded from it is ever taken for the archive's own bytes.
    #[test]
    fn reads_that_miss_the_archive_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("a.zip.001"), dir.path().join("a.zip.002"));
        fs::write(&first, [1u8; 100]).unwrap();
        fs::write(&second, [2u8; 100]).unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let mut all = Vec::new();
        storage.reader(None).read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), 200);
        assert_eq!(storage.reads().gaps.load(Ordering::Relaxed), 0);

        fs::remove_file(&second).unwrap();
        let mut all = Vec::new();
        storage.reader(None).read_to_end(&mut all).unwrap();
        assert_eq!(&all[..100], &[1u8; 100]);
        assert_eq!(&all[100..], &[0u8; 100]);
        assert!(storage.reads().gaps.load(Ordering::Relaxed) > 0);
    }

    /// Reading ahead is a hint: across volumes, past the end and over a
    /// volume that is gone, it fails nothing and changes no byte.
    #[test]
    fn reading_ahead_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("a.zip.001"), dir.path().join("a.zip.002"));
        fs::write(&first, [1u8; 100]).unwrap();
        fs::write(&second, [2u8; 100]).unwrap();
        let storage = Storage::open(&first, false).unwrap();
        storage.read_ahead(50, 150);
        storage.read_ahead(0, u64::MAX);
        storage.read_ahead(150, 50);
        fs::remove_file(&second).unwrap();
        storage.read_ahead(0, 200);
        assert_eq!(fs::read(&first).unwrap(), [1u8; 100]);
        let mut all = Vec::new();
        storage.reader(None).read_to_end(&mut all).unwrap();
        assert_eq!(&all[..100], &[1u8; 100]);
    }

    /// The first volume is read through the handle opened at the start, not
    /// its path, so it still reads after it is renamed away: a picked
    /// document on Android has no path to open again.
    #[test]
    fn the_first_volume_reads_after_its_path_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        fs::write(&path, [5u8; 100]).unwrap();
        let storage = Storage::open(&path, false).unwrap();
        // Windows refuses to rename a file open without FILE_SHARE_DELETE.
        if fs::rename(&path, dir.path().join("moved.bin")).is_err() {
            return;
        }
        assert_eq!(storage.current_len().unwrap(), 100);
        let mut all = Vec::new();
        storage.reader(None).read_to_end(&mut all).unwrap();
        assert_eq!(all, [5u8; 100]);
        assert_eq!(storage.reads().gaps.load(Ordering::Relaxed), 0);
    }

    /// `.z01` up to `.z99`, then `.z100`; upper case stays; the `.zip` and
    /// every segment find the first one, and only with it next to the
    /// `.zip`.
    #[test]
    fn split_zip_segments_are_named_and_found() {
        let dir = std::env::temp_dir().join(format!("hatchzip-zipset-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("game.z01");
        assert_eq!(split_zip_segment(&first, 98), Some(dir.join("game.z99")));
        assert_eq!(split_zip_segment(&first, 99), Some(dir.join("game.z100")));
        assert_eq!(split_zip_last(&first), Some(dir.join("game.zip")));
        assert_eq!(
            split_zip_segment(&dir.join("GAME.Z01"), 1),
            Some(dir.join("GAME.Z02"))
        );
        assert_eq!(
            volume_path_in(&first, 2, 3),
            Some(dir.join("game.zip")),
            "the last of three is the .zip"
        );
        assert_eq!(volume_path_in(&first, 1, 3), Some(dir.join("game.z02")));
        assert_eq!(
            volume_path_in(&first, 0, 1),
            Some(first.clone()),
            "a set of one is the file itself"
        );
        assert!(zip_naming(&dir.join("game.z1")).is_none());
        assert!(zip_naming(&dir.join("game.z001")).is_none());
        assert!(zip_naming(&dir.join("game.z00")).is_none());

        // A lone .zip is not a set.
        fs::write(dir.join("game.zip"), b"x").unwrap();
        assert_eq!(first_volume(&dir.join("game.zip")), dir.join("game.zip"));
        // With the first segment next to it, or its journal, it is.
        fs::write(&first, b"x").unwrap();
        assert_eq!(first_volume(&dir.join("game.zip")), first);
        assert_eq!(first_volume(&dir.join("game.z07")), first);
        fs::remove_file(&first).unwrap();
        fs::write(dir.join("game.z01.hatchzip"), b"{}").unwrap();
        assert_eq!(first_volume(&dir.join("game.zip")), first);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A `.zNN` is a RAR volume only next to its `.rar` and `.y99`, which
    /// RAR writes before it reaches `.z00`.
    #[test]
    fn a_z_volume_is_rar_only_past_y99() {
        let dir = std::env::temp_dir().join(format!("hatchzip-rarz-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("game.rar"), b"x").unwrap();
        fs::write(dir.join("game.r00"), b"x").unwrap();
        fs::write(dir.join("game.z01"), b"x").unwrap();
        assert_eq!(first_volume(&dir.join("game.z01")), dir.join("game.z01"));
        assert!(is_split_zip(&dir.join("game.z01")));
        fs::write(dir.join("game.y99"), b"x").unwrap();
        assert_eq!(first_volume(&dir.join("game.z01")), dir.join("game.rar"));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A tail longer or shorter than the bytes it stands for moves the end
    /// the reader reports, so a search for end records from the end finds
    /// them.
    #[test]
    fn a_reader_ends_where_its_tail_does() {
        let dir = std::env::temp_dir().join(format!("hatchzip-tailend-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("game.bin");
        fs::write(&path, vec![7u8; 100]).unwrap();
        let storage = Storage::open(&path, false).unwrap();
        for len in [10usize, 60] {
            let tail = Arc::new(Tail {
                start: 80,
                bytes: vec![1; len],
            });
            let mut r = storage.reader(Some(tail));
            assert_eq!(r.seek(SeekFrom::End(0)).unwrap(), 80 + len as u64);
            let mut all = Vec::new();
            r.seek(SeekFrom::Start(0)).unwrap();
            r.read_to_end(&mut all).unwrap();
            assert_eq!(all.len(), 80 + len);
            assert!(all[80..].iter().all(|&b| b == 1));
        }
        drop(storage);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The letter of `.r00` counts up to `z`; a set that needs more names is
    /// not followed past `.z99`, where the letter would leave the alphabet.
    #[test]
    fn old_style_rar_volume_names_end_at_z99() {
        let set = rar_spelling(Path::new("set.rar")).unwrap();
        let name = |i| set.volume(i).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(name(0).as_deref(), Some("set.rar"));
        assert_eq!(name(1).as_deref(), Some("set.r00"));
        assert_eq!(name(101).as_deref(), Some("set.s00"));
        assert_eq!(name(900).as_deref(), Some("set.z99"));
        assert_eq!(name(901), None);
        assert_eq!(name(14_301), None);
    }

    /// A picked file stands for a later volume of the set by its name alone,
    /// in any folder, and never for the first one or another set's volume.
    #[test]
    fn picked_volumes_are_matched_by_name() {
        let here = Path::new("/here");
        let there = Path::new("/there");

        let rar = VolumeNaming::of_first(&here.join("game.part01.rar")).unwrap();
        assert!(matches!(rar, VolumeNaming::Rar(_)));
        assert_eq!(rar.volume(2), Some(here.join("game.part03.rar")));
        assert_eq!(rar.continuation(&there.join("game.part03.rar")), Some(2));
        assert_eq!(rar.continuation(&there.join("game.part3.rar")), None);
        assert_eq!(rar.continuation(&there.join("game.part01.rar")), None);
        assert_eq!(rar.continuation(&there.join("other.part02.rar")), None);
        assert_eq!(rar.continuation(&there.join("game.7z.002")), None);
        assert!(VolumeNaming::of_first(&here.join("game.part02.rar")).is_none());

        let split = VolumeNaming::of_first(&here.join("game.7z.001")).unwrap();
        assert!(matches!(split, VolumeNaming::Numbered { .. }));
        assert_eq!(split.volume(1), Some(here.join("game.7z.002")));
        assert_eq!(split.continuation(&there.join("game.7z.002")), Some(1));
        assert_eq!(split.continuation(&there.join("game.7z.0002")), None);
        assert_eq!(split.continuation(&there.join("game.7z.001")), None);
        assert_eq!(split.continuation(&there.join("game.zip.002")), None);
        assert_eq!(split.continuation(&there.join("game.part02.rar")), None);
        assert!(VolumeNaming::of_first(&here.join("game.7z.002")).is_none());
        assert!(VolumeNaming::of_first(&here.join("game.7z")).is_none());

        let zip = VolumeNaming::of_first(&here.join("game.z01")).unwrap();
        assert!(matches!(zip, VolumeNaming::Zip(_)));
        assert_eq!(zip.volume(1), Some(here.join("game.z02")));
        assert_eq!(zip.last(), Some(here.join("game.zip")));
        assert_eq!(zip.continuation(&there.join("game.z02")), Some(1));
        assert_eq!(zip.continuation(&there.join("game.zip")), Some(usize::MAX));
        assert_eq!(zip.continuation(&there.join("game.z01")), None);
        assert_eq!(zip.continuation(&there.join("other.z02")), None);
        assert_eq!(zip.continuation(&there.join("other.zip")), None);
        assert_eq!(zip.continuation(&there.join("game.7z.002")), None);
        assert!(VolumeNaming::of_first(&here.join("game.z02")).is_none());
        assert!(split.last().is_none() && rar.last().is_none());
    }

    /// The part after the last one found is named for RAR and `.001` sets,
    /// for the advice that goes with a set that does not read whole, and not
    /// for a split ZIP, which ends with its `.zip`. The app's guess at a part
    /// kept elsewhere is for `.001` sets alone: RAR volumes say themselves
    /// whether more follow.
    #[test]
    fn the_part_after_the_last_one_found() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for name in [
            "set.part1.rar",
            "set.part2.rar",
            "game.7z.001",
            "game.7z.002",
        ] {
            fs::write(d.join(name), b"x").unwrap();
        }
        for name in ["pack.z01", "pack.zip"] {
            fs::write(d.join(name), b"x").unwrap();
        }
        let after = |first: &str| {
            Storage::open(&d.join(first), false)
                .unwrap()
                .volume_after_last()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        };
        assert_eq!(after("set.part1.rar").as_deref(), Some("set.part3.rar"));
        assert_eq!(after("game.7z.001").as_deref(), Some("game.7z.003"));
        assert_eq!(after("pack.z01"), None);
        assert_eq!(
            part_after_found(&d.join("game.7z.001")),
            Some(d.join("game.7z.003"))
        );
        assert_eq!(part_after_found(&d.join("set.part1.rar")), None);
        assert_eq!(part_after_found(&d.join("pack.z01")), None);
    }

    /// Volumes given from other folders are found by name, the ones not
    /// given next to the first volume or the last one given, and a gap
    /// before a volume that was given is refused before anything is opened.
    #[test]
    fn selected_volumes_are_gathered_from_their_folders() {
        let root = std::env::temp_dir().join(format!("hatchzip-picked-{}", std::process::id()));
        let (a, b) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        for (dir, name) in [
            (&a, "game.7z.001"),
            (&a, "game.7z.002"),
            (&b, "game.7z.003"),
            (&b, "game.7z.004"),
            (&a, "set.z01"),
            (&b, "set.z02"),
            (&b, "set.zip"),
        ] {
            fs::write(dir.join(name), name).unwrap();
        }
        let names =
            |s: &Storage| -> Vec<PathBuf> { s.parts().iter().map(|p| p.path.clone()).collect() };

        let first = a.join("game.7z.001");
        let s = Storage::open_selected_volumes(&first, &[b.join("game.7z.003")], false).unwrap();
        assert!(s.selected_volumes());
        let expected = [
            a.join("game.7z.001"),
            a.join("game.7z.002"),
            b.join("game.7z.003"),
            b.join("game.7z.004"),
        ];
        assert_eq!(names(&s), expected);
        // Every part given, in any order, the first one's neighbours too.
        let all = [
            expected[3].clone(),
            expected[1].clone(),
            expected[2].clone(),
        ];
        let s = Storage::open_selected_volumes(&first, &all, false).unwrap();
        assert_eq!(names(&s), expected);

        let zip = Storage::open_selected_volumes(&a.join("set.z01"), &[b.join("set.z02")], false)
            .unwrap();
        assert_eq!(
            names(&zip),
            [a.join("set.z01"), b.join("set.z02"), b.join("set.zip")]
        );
        // A segment not given is found next to any part that was.
        let zip = Storage::open_selected_volumes(&a.join("set.z01"), &[b.join("set.zip")], false)
            .unwrap();
        assert_eq!(names(&zip).len(), 3);
        fs::rename(b.join("set.zip"), root.join("set.zip")).unwrap();
        let no_index =
            Storage::open_selected_volumes(&a.join("set.z01"), &[b.join("set.z02")], false);
        let missing = no_index.err().unwrap();
        assert_eq!(
            missing
                .downcast_ref::<super::super::MissingVolume>()
                .unwrap()
                .expected,
            a.join("set.zip")
        );

        // Two files for one volume are never left to chance.
        fs::write(b.join("game.7z.002"), "another").unwrap();
        let twice = Storage::open_selected_volumes(&first, &[b.join("game.7z.003")], false);
        assert!(format!("{:#}", twice.err().unwrap()).contains("both named as one volume"));
        fs::remove_file(b.join("game.7z.002")).unwrap();

        fs::rename(b.join("game.7z.003"), root.join("game.7z.003")).unwrap();
        let gap = Storage::open_selected_volumes(&first, &[b.join("game.7z.004")], false);
        let missing = gap.err().unwrap();
        assert_eq!(
            missing
                .downcast_ref::<super::super::MissingVolume>()
                .unwrap()
                .expected,
            a.join("game.7z.003")
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// What front ends show while an archive opens: every reader counts, a
    /// split set is one pass, and a pass can start part way in.
    #[test]
    fn reads_are_counted_across_volumes() {
        let dir = std::env::temp_dir().join(format!("hatchzip-reads-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("game.7z.001"), vec![1u8; 3000]).unwrap();
        fs::write(dir.join("game.7z.002"), vec![2u8; 1000]).unwrap();

        let mut storage = Storage::open(&dir.join("game.7z.001"), false).unwrap();
        let reads = Arc::new(Reads::default());
        storage.count_reads(reads.clone());
        assert_eq!(reads.fraction(), Some(0.0));

        let mut half = vec![0; 2000];
        storage.reader(None).read_exact(&mut half).unwrap();
        assert_eq!(reads.fraction(), Some(0.5));
        let mut rest = Vec::new();
        let mut r = storage.reader(None);
        r.seek(SeekFrom::Start(2000)).unwrap();
        r.read_to_end(&mut rest).unwrap();
        assert_eq!(reads.fraction(), Some(1.0));

        // A resumed pass that starts at byte 3000 has 1000 bytes to read.
        storage.expect_reads(1000);
        let mut last = vec![0; 500];
        r.seek(SeekFrom::Start(3000)).unwrap();
        r.read_exact(&mut last).unwrap();
        assert_eq!(reads.fraction(), Some(0.5));

        reads.reset();
        assert_eq!(reads.fraction(), None);
        drop(storage);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checksum_reader_reads_held_later_volumes_from_start() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("game.7z.001");
        let p2 = dir.path().join("game.7z.002");
        fs::write(&p1, b"first").unwrap();
        fs::write(&p2, b"second").unwrap();

        let first = File::open(&p1).unwrap();
        let mut second = File::open(&p2).unwrap();
        second.seek(SeekFrom::End(0)).unwrap();
        let storage = Storage::open_held_parts(&first, &[p1, p2], vec![second], false).unwrap();

        let mut whole = Vec::new();
        storage.reader(None).read_to_end(&mut whole).unwrap();
        assert_eq!(whole, b"firstsecond");

        for _ in 0..2 {
            let mut got = Vec::new();
            storage
                .checksum_reader(1)
                .unwrap()
                .read_to_end(&mut got)
                .unwrap();
            assert_eq!(got, b"second");
        }

        let hex: String = Sha256::digest(b"firstsecond")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let expected: crate::sha256::Sha256Sum = hex.parse().unwrap();
        crate::sha256::check_sha256(&storage, &expected, &|| false).unwrap();
        crate::sha256::check_sha256(&storage, &expected, &|| false).unwrap();
    }

    #[test]
    fn open_present_opens_contiguous_prefix_past_a_missing_part() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("set.zip.001");
        let p2 = dir.path().join("set.zip.002");
        let p3 = dir.path().join("set.zip.003");
        fs::write(&p1, b"part1").unwrap();
        fs::write(&p3, b"part3").unwrap();

        let err = match Storage::open(&p1, false) {
            Ok(_) => panic!("normal open must refuse a missing middle volume"),
            Err(e) => e,
        };
        assert_eq!(
            err.downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(p2.as_path())
        );

        let present = Storage::open_present(&p1).unwrap();
        assert_eq!(present.parts.len(), 1);
        assert_eq!(present.original_len(), 5);
    }

    #[test]
    fn held_volume_names_reports_missing_zip_segment_with_different_case() {
        let names = ["game.z01", "game.Z02", "game.zip"].map(String::from);
        let err = held_volume_names("game.z01", &names).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(Path::new("game.z02"))
        );
    }

    #[test]
    fn watched_reader_rejects_vanished_later_volume_instead_of_zero_filling() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("set.zip.001");
        let p2 = dir.path().join("set.zip.002");
        fs::write(&p1, b"first").unwrap();
        fs::write(&p2, b"second").unwrap();

        let mut parts = std::collections::BTreeMap::new();
        parts.insert(p1.clone(), platform::path_identity(&p1).unwrap());
        parts.insert(p2.clone(), platform::path_identity(&p2).unwrap());
        let watch = Arc::new(Watch {
            id: "test".into(),
            resume: false,
            parts,
        });

        let mut storage = Storage::open(&p1, false).unwrap();
        storage.reads = Arc::new(Reads::watching(watch));
        storage.check_download().unwrap();
        fs::remove_file(&p2).unwrap();

        let mut reader = storage.reader(None);
        reader.seek(SeekFrom::Start(5)).unwrap();
        let mut buf = [0u8; 6];
        let err = reader.read(&mut buf).unwrap_err();
        assert!(
            err.get_ref().is_some_and(|e| e.is::<DownloadChanged>()),
            "expected DownloadChanged, got {err:?}"
        );
    }

    #[test]
    fn unpadded_and_padded_rar_rollover_volumes_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let names: Vec<String> = (1..=10).map(|i| format!("game.part{i}.rar")).collect();
        for name in &names {
            fs::write(d.join(name), name).unwrap();
        }
        let first = d.join("game.part1.rar");
        assert_eq!(first_volume(&d.join("game.part10.rar")), first);
        let storage = Storage::open(&first, false).unwrap();
        let opened: Vec<String> = storage
            .parts()
            .iter()
            .map(|p| p.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(opened, names);
        assert_eq!(
            held_volume_names("game.part1.rar", &names).unwrap(),
            Some(names.clone())
        );
        assert_eq!(
            held_volume_names("game.part10.rar", &names).unwrap(),
            Some(names.clone())
        );

        let gapped: Vec<String> = names
            .iter()
            .filter(|n| n.as_str() != "game.part9.rar")
            .cloned()
            .collect();
        let err = held_volume_names("game.part1.rar", &gapped).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(Path::new("game.part9.rar"))
        );
        fs::remove_file(d.join("game.part9.rar")).unwrap();
        let partial = Storage::open(&first, false).unwrap();
        assert_eq!(partial.parts().len(), 8);
        assert_eq!(partial.volume_after_last(), Some(d.join("game.part9.rar")));
        let selected_err =
            match Storage::open_selected_volumes(&first, &[d.join("game.part10.rar")], false) {
                Ok(_) => panic!("selecting part10 with part9 missing must fail"),
                Err(e) => e,
            };
        assert_eq!(
            selected_err
                .downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(d.join("game.part9.rar").as_path())
        );

        let padded_dir = tempfile::tempdir().unwrap();
        let pd = padded_dir.path();
        let padded: Vec<String> = (1..=10).map(|i| format!("game.part{i:02}.rar")).collect();
        for name in &padded {
            fs::write(pd.join(name), name).unwrap();
        }
        assert_eq!(
            first_volume(&pd.join("game.part10.rar")),
            pd.join("game.part01.rar")
        );
        assert_eq!(
            held_volume_names("game.part10.rar", &padded).unwrap(),
            Some(padded)
        );
        let missing_first = held_volume_names(
            "game.part20.rar",
            &["game.part03.rar".into(), "game.part20.rar".into()],
        )
        .unwrap_err();
        assert_eq!(
            missing_first
                .downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(Path::new("game.part01.rar"))
        );
        let missing_three = held_volume_names(
            "game.part100.rar",
            &["game.part010.rar".into(), "game.part100.rar".into()],
        )
        .unwrap_err();
        assert_eq!(
            missing_three
                .downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(Path::new("game.part001.rar"))
        );

        // An unrelated padded set in the same folder does not trigger a gap
        // on a shorter unpadded set.
        let both_sets: Vec<String> = [
            "game.part1.rar",
            "game.part2.rar",
            "game.part01.rar",
            "game.part10.rar",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            held_volume_names("game.part1.rar", &both_sets).unwrap(),
            Some(vec!["game.part1.rar".into(), "game.part2.rar".into()])
        );
    }

    #[test]
    fn numbered_split_rollover_past_999_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let names: Vec<String> = (1..=1000).map(|i| format!("game.7z.{i:03}")).collect();
        for name in &names {
            fs::write(d.join(name), b"x").unwrap();
        }
        let first = d.join("game.7z.001");
        let last = d.join("game.7z.1000");
        assert_eq!(first_volume(&last), first);
        let naming = VolumeNaming::of_first(&first).unwrap();
        assert_eq!(naming.volume(999), Some(last.clone()));
        assert_eq!(naming.continuation(&last), Some(999));

        let storage = Storage::open(&first, false).unwrap();
        assert_eq!(storage.parts().len(), 1000);
        assert_eq!(storage.parts()[999].path, last);
        assert_eq!(
            held_volume_names("game.7z.001", &names).unwrap(),
            Some(names.clone())
        );
        assert_eq!(
            held_volume_names("game.7z.1000", &names).unwrap(),
            Some(names.clone())
        );

        let gapped: Vec<String> = names
            .iter()
            .filter(|n| n.as_str() != "game.7z.999")
            .cloned()
            .collect();
        let err = held_volume_names("game.7z.001", &gapped).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(Path::new("game.7z.999"))
        );
        fs::remove_file(d.join("game.7z.999")).unwrap();
        let open_err = match Storage::open(&first, false) {
            Ok(_) => panic!("missing 7z.999 before 7z.1000 must fail"),
            Err(e) => e,
        };
        assert_eq!(
            open_err
                .downcast_ref::<crate::archive::MissingVolume>()
                .map(|m| m.expected.as_path()),
            Some(d.join("game.7z.999").as_path())
        );

        let padded_dir = tempfile::tempdir().unwrap();
        let pd = padded_dir.path();
        fs::write(pd.join("pack.7z.0001"), b"x").unwrap();
        fs::write(pd.join("pack.7z.1000"), b"x").unwrap();
        assert_eq!(
            first_volume(&pd.join("pack.7z.1000")),
            pd.join("pack.7z.0001")
        );
        let padded_names: Vec<String> = (1..=1000).map(|i| format!("pack.7z.{i:04}")).collect();
        assert_eq!(
            held_volume_names("pack.7z.1000", &padded_names).unwrap(),
            Some(padded_names)
        );

        let mixed_widths: Vec<String> =
            ["pack.7z.001", "pack.7z.002", "pack.7z.0001", "pack.7z.1000"]
                .into_iter()
                .map(String::from)
                .collect();
        assert_eq!(
            held_volume_names("pack.7z.001", &mixed_widths).unwrap(),
            Some(vec!["pack.7z.001".into(), "pack.7z.002".into()])
        );
    }

    #[test]
    fn mixed_case_rar_and_split_zip_volumes_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let same_paths = |got: &[PathBuf], expected: &[PathBuf]| {
            assert_eq!(
                got.len(),
                expected.len(),
                "got {got:?}, expected {expected:?}"
            );
            for (g, e) in got.iter().zip(expected) {
                assert!(
                    crate::fsutil::same_path(g, e),
                    "expected {}, got {}",
                    e.display(),
                    g.display()
                );
            }
        };

        for name in ["Game.Part1.rar", "Game.Part2.rar"] {
            fs::write(d.join(name), name).unwrap();
        }
        assert_eq!(
            first_volume(&d.join("Game.Part2.rar")),
            d.join("Game.Part1.rar")
        );
        assert_eq!(
            Storage::open(&d.join("Game.Part1.rar"), false)
                .unwrap()
                .parts()
                .len(),
            2
        );
        assert_eq!(
            held_volume_names(
                "Game.Part2.rar",
                &["Game.Part1.rar".into(), "Game.Part2.rar".into()],
            )
            .unwrap(),
            Some(vec!["Game.Part1.rar".into(), "Game.Part2.rar".into()])
        );

        for name in ["upper.part1.RAR", "upper.part2.RAR"] {
            fs::write(d.join(name), name).unwrap();
        }
        assert_eq!(
            first_volume(&d.join("upper.part2.RAR")),
            d.join("upper.part1.RAR")
        );
        assert_eq!(
            held_volume_names(
                "upper.part2.RAR",
                &["upper.part1.RAR".into(), "upper.part2.RAR".into()],
            )
            .unwrap(),
            Some(vec!["upper.part1.RAR".into(), "upper.part2.RAR".into()])
        );

        for name in ["Old.Rar", "Old.R00", "Old.R01"] {
            fs::write(d.join(name), name).unwrap();
        }
        assert!(crate::fsutil::same_path(
            &first_volume(&d.join("Old.R01")),
            &d.join("Old.Rar")
        ));
        assert_eq!(
            Storage::open(&d.join("Old.Rar"), false)
                .unwrap()
                .parts()
                .len(),
            3
        );
        assert_eq!(
            held_volume_names(
                "Old.R01",
                &["Old.Rar".into(), "Old.R00".into(), "Old.R01".into()],
            )
            .unwrap(),
            Some(vec!["Old.Rar".into(), "Old.R00".into(), "Old.R01".into()])
        );

        for name in ["MixedOld.Rar", "MixedOld.r00", "MixedOld.r01"] {
            fs::write(d.join(name), name).unwrap();
        }
        assert!(crate::fsutil::same_path(
            &first_volume(&d.join("MixedOld.r01")),
            &d.join("MixedOld.Rar")
        ));
        assert_eq!(
            Storage::open(&d.join("MixedOld.Rar"), false)
                .unwrap()
                .parts()
                .len(),
            3
        );
        assert_eq!(
            held_volume_names(
                "MixedOld.Rar",
                &[
                    "MixedOld.Rar".into(),
                    "MixedOld.r00".into(),
                    "MixedOld.r01".into(),
                ],
            )
            .unwrap(),
            Some(vec![
                "MixedOld.Rar".into(),
                "MixedOld.r00".into(),
                "MixedOld.r01".into(),
            ])
        );

        for name in ["Title.Z01", "Title.Z02", "Title.Zip"] {
            fs::write(d.join(name), name).unwrap();
        }
        assert_eq!(first_volume(&d.join("Title.Zip")), d.join("Title.Z01"));
        let opened: Vec<PathBuf> = Storage::open(&d.join("Title.Z01"), false)
            .unwrap()
            .parts()
            .iter()
            .map(|p| p.path.clone())
            .collect();
        same_paths(
            &opened,
            &[
                d.join("Title.Z01"),
                d.join("Title.Z02"),
                d.join("Title.Zip"),
            ],
        );
        assert_eq!(
            held_volume_names(
                "Title.Zip",
                &["Title.Z01".into(), "Title.Z02".into(), "Title.Zip".into()],
            )
            .unwrap(),
            Some(vec![
                "Title.Z01".into(),
                "Title.Z02".into(),
                "Title.Zip".into()
            ])
        );
        fs::remove_file(d.join("Title.Zip")).unwrap();
        fs::write(d.join("Title.Zip.hatchzip"), b"{}").unwrap();
        assert_eq!(
            platform::path_key(&split_zip_last(&d.join("Title.Z01")).unwrap()),
            platform::path_key(&d.join("Title.Zip"))
        );

        for name in ["mixed.Z01", "mixed.zip"] {
            fs::write(d.join(name), name).unwrap();
        }
        assert!(crate::fsutil::same_path(
            &first_volume(&d.join("mixed.zip")),
            &d.join("mixed.Z01")
        ));
        let opened: Vec<PathBuf> = Storage::open(&d.join("mixed.Z01"), false)
            .unwrap()
            .parts()
            .iter()
            .map(|p| p.path.clone())
            .collect();
        same_paths(&opened, &[d.join("mixed.Z01"), d.join("mixed.zip")]);
        assert_eq!(
            held_volume_names("mixed.Z01", &["mixed.Z01".into(), "mixed.zip".into()]).unwrap(),
            Some(vec!["mixed.Z01".into(), "mixed.zip".into()])
        );
        assert_eq!(
            held_volume_names("mixed.zip", &["mixed.Z01".into(), "mixed.zip".into()]).unwrap(),
            Some(vec!["mixed.Z01".into(), "mixed.zip".into()])
        );

        let split = tempfile::tempdir().unwrap();
        let (a, b) = (split.path().join("a"), split.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("Split.Z01"), b"1").unwrap();
        fs::write(b.join("Split.Z02"), b"2").unwrap();
        fs::write(b.join("Split.Zip"), b"3").unwrap();
        let opened: Vec<PathBuf> =
            Storage::open_selected_volumes(&a.join("Split.Z01"), &[b.join("Split.Zip")], false)
                .unwrap()
                .parts()
                .iter()
                .map(|p| p.path.clone())
                .collect();
        same_paths(
            &opened,
            &[
                a.join("Split.Z01"),
                b.join("Split.Z02"),
                b.join("Split.Zip"),
            ],
        );
        let from_mid: Vec<PathBuf> =
            Storage::open_selected_volumes(&a.join("Split.Z01"), &[b.join("Split.Z02")], false)
                .unwrap()
                .parts()
                .iter()
                .map(|p| p.path.clone())
                .collect();
        same_paths(
            &from_mid,
            &[
                a.join("Split.Z01"),
                b.join("Split.Z02"),
                b.join("Split.Zip"),
            ],
        );
    }

    #[test]
    fn held_volume_names_missing_zip_index_is_missing_volume() {
        let err = held_volume_names("g.z01", &["g.z01".into(), "g.z02".into()]).unwrap_err();
        let missing = err
            .downcast_ref::<crate::archive::MissingVolume>()
            .expect("missing .zip index must return MissingVolume");
        assert_eq!(missing.expected, Path::new("g.zip"));
        assert!(
            format!("{err:#}").contains("It is the last part of this split ZIP"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn volume_parsers_handle_non_ascii_and_degenerate_names_without_panicking() {
        let non_ascii = rar_spelling(Path::new("épart1.rar")).expect("old-style .rar");
        assert!(matches!(non_ascii.style, RarStyle::Old { .. }));
        assert_eq!(non_ascii.index, 0);
        assert!(zip_naming(Path::new("foo.")).is_none());
        assert!(!names_a_volume(Path::new("foo.")));
        assert_eq!(first_volume(Path::new("foo.")), PathBuf::from("foo."));

        // Oversized digit widths must not overflow probe arithmetic.
        let huge_rar = Path::new("game.part100000000000000000000.rar");
        let _ = first_volume(huge_rar);
        let huge_num = Path::new("game.7z.100000000000000000000");
        let _ = first_volume(huge_num);
    }

    #[test]
    fn ambiguous_rollover_width_refuses_in_disk_and_held_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::write(d.join("game.zip.001"), b"a").unwrap();
        fs::write(d.join("game.zip.002"), b"b").unwrap();
        fs::write(d.join("game.zip.0001"), b"c").unwrap();
        fs::write(d.join("game.zip.1000"), b"d").unwrap();

        let err = resolve_first_volume(&d.join("game.zip.1000")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("game.zip.001"), "{msg}");
        assert!(msg.contains("game.zip.0001"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let held_num_names: Vec<String> = [
            "game.zip.001",
            "game.zip.002",
            "game.zip.0001",
            "game.zip.1000",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let err = held_volume_names("game.zip.1000", &held_num_names).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("game.zip.001"), "{msg}");
        assert!(msg.contains("game.zip.0001"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        fs::write(d.join("game.part1.rar"), b"a").unwrap();
        fs::write(d.join("game.part2.rar"), b"b").unwrap();
        fs::write(d.join("game.part01.rar"), b"c").unwrap();
        fs::write(d.join("game.part10.rar"), b"d").unwrap();

        let err = resolve_first_volume(&d.join("game.part10.rar")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("game.part1.rar"), "{msg}");
        assert!(msg.contains("game.part01.rar"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let held_rar_names: Vec<String> = [
            "game.part1.rar",
            "game.part2.rar",
            "game.part01.rar",
            "game.part10.rar",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let err = held_volume_names("game.part10.rar", &held_rar_names).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("game.part1.rar"), "{msg}");
        assert!(msg.contains("game.part01.rar"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        // Starting from part1.rar when part1..part10 coexist with part01.rar
        // must also refuse at the rollover boundary.
        let mut rar_boundary: Vec<String> = (1..=10).map(|i| format!("game.part{i}.rar")).collect();
        rar_boundary.push("game.part01.rar".into());
        let err = held_volume_names("game.part1.rar", &rar_boundary).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("game.part1.rar"), "{msg}");
        assert!(msg.contains("game.part01.rar"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let boundary_dir = tempfile::tempdir().unwrap();
        for name in &rar_boundary {
            fs::write(boundary_dir.path().join(name), b"x").unwrap();
        }
        let err = match Storage::open(&boundary_dir.path().join("game.part1.rar"), false) {
            Ok(_) => panic!("part1..part10 alongside part01 must refuse"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("game.part1.rar"), "{msg}");
        assert!(msg.contains("game.part01.rar"), "{msg}");
    }

    #[test]
    fn ambiguous_case_variants_refuse_in_held_and_disk_discovery() {
        let zip_cases: Vec<String> = ["Game.Z01", "Game.Zip", "Game.ZIP"]
            .into_iter()
            .map(String::from)
            .collect();
        for picked in ["Game.Z01", "Game.Zip", "Game.ZIP"] {
            let err = held_volume_names(picked, &zip_cases).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("Game.Zip"), "{picked}: {msg}");
            assert!(msg.contains("Game.ZIP"), "{picked}: {msg}");
            assert!(msg.contains("Nothing was modified"), "{picked}: {msg}");
        }

        let z02_cases: Vec<String> = ["Game.z01", "Game.z02", "Game.Z02", "Game.zip"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = held_volume_names("Game.z01", &z02_cases).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Game.z02"), "{msg}");
        assert!(msg.contains("Game.Z02"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let z01_cases: Vec<String> = ["Game.z01", "Game.Z01", "Game.Zip"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = held_volume_names("Game.Zip", &z01_cases).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Game.z01"), "{msg}");
        assert!(msg.contains("Game.Z01"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let old_rar_cases: Vec<String> = ["Old.Rar", "Old.r00", "Old.R00"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = held_volume_names("Old.Rar", &old_rar_cases).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Old.r00"), "{msg}");
        assert!(msg.contains("Old.R00"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let old_rar_first_cases: Vec<String> = ["Old.rar", "Old.RAR", "Old.r00"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = held_volume_names("Old.r00", &old_rar_first_cases).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Old.rar"), "{msg}");
        assert!(msg.contains("Old.RAR"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        let part_rar_cases: Vec<String> = ["Game.Part1.rar", "Game.part1.rar", "Game.Part2.rar"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = held_volume_names("Game.Part2.rar", &part_rar_cases).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Game.Part1.rar"), "{msg}");
        assert!(msg.contains("Game.part1.rar"), "{msg}");
        assert!(msg.contains("Nothing was modified"), "{msg}");

        // On case-sensitive folders, verify disk discovery refuses before open too.
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        if !crate::platform::ignores_case(d) {
            fs::write(d.join("Game.Z01"), b"1").unwrap();
            fs::write(d.join("Game.Zip"), b"2").unwrap();
            fs::write(d.join("Game.ZIP"), b"3").unwrap();
            for picked in ["Game.Z01", "Game.Zip", "Game.ZIP"] {
                let err = resolve_first_volume(&d.join(picked)).unwrap_err();
                let msg = format!("{err:#}");
                assert!(msg.contains("Game.Zip"), "{picked}: {msg}");
                assert!(msg.contains("Game.ZIP"), "{picked}: {msg}");
                assert!(msg.contains("Nothing was modified"), "{picked}: {msg}");
            }
            let err = match Storage::open(&d.join("Game.Z01"), false) {
                Ok(_) => panic!("case-variant split ZIP must refuse"),
                Err(e) => e,
            };
            let msg = format!("{err:#}");
            assert!(msg.contains("Game.Zip"), "{msg}");
            assert!(msg.contains("Game.ZIP"), "{msg}");
        }
    }

    #[test]
    fn mixed_case_rar_resolves_and_resumes_on_case_sensitive_fs() {
        let dir = Path::new("/linux");
        let names = ["Game.part1.rar", "Game.PART2.RAR", "Game.part3.rar"];
        let listing = DirListing::from_names(dir, false, names);

        // Picking mixed-case later volume resolves to the real on-disk first volume spelling.
        assert_eq!(
            resolve_first_volume_in(&dir.join("Game.PART2.RAR"), &listing).unwrap(),
            dir.join("Game.part1.rar")
        );
        assert_eq!(
            volume_set_in(&dir.join("Game.part1.rar"), true, &listing).unwrap(),
            vec![
                dir.join("Game.part1.rar"),
                dir.join("Game.PART2.RAR"),
                dir.join("Game.part3.rar"),
            ]
        );

        // Even after Game.part1.rar is gone, its journal side file still anchors resolution.
        let journal_listing =
            DirListing::from_names(dir, false, ["Game.part1.rar.hatchzip", "Game.PART2.RAR"]);
        assert_eq!(
            resolve_first_volume_in(&dir.join("Game.PART2.RAR"), &journal_listing).unwrap(),
            dir.join("Game.part1.rar")
        );

        // Rollover mixed-case volume (Game.PART10.RAR -> Game.part1.rar).
        let mut rollover: Vec<String> = (1..=9).map(|i| format!("Game.part{i}.rar")).collect();
        rollover.push("Game.PART10.RAR".into());
        let rollover_listing =
            DirListing::from_names(dir, false, rollover.iter().map(String::as_str));
        assert_eq!(
            resolve_first_volume_in(&dir.join("Game.PART10.RAR"), &rollover_listing).unwrap(),
            dir.join("Game.part1.rar")
        );

        // Case-sensitive journal reload validation accepts mixed-case extension/part
        // while rejecting stem or padding mismatches.
        let exact = |a: &Path, b: &Path| a == b;
        assert_eq!(
            recorded_volume_path_in_with(
                &dir.join("Game.part1.rar"),
                1,
                3,
                &dir.join("Game.PART2.RAR"),
                exact,
            ),
            Some(dir.join("Game.PART2.RAR"))
        );
        assert_eq!(
            recorded_volume_path_in_with(
                &dir.join("Game.part1.rar"),
                9,
                10,
                &dir.join("Game.PART10.RAR"),
                exact,
            ),
            Some(dir.join("Game.PART10.RAR"))
        );
        assert_eq!(
            recorded_volume_path_in_with(
                &dir.join("Game.part1.rar"),
                1,
                3,
                &dir.join("GAME.PART2.RAR"),
                exact,
            ),
            None
        );
        assert_eq!(
            recorded_volume_path_in_with(
                &dir.join("Game.part1.rar"),
                1,
                3,
                &dir.join("Game.PART02.RAR"),
                exact,
            ),
            None
        );
        assert_eq!(
            recorded_volume_path_in_with(
                &dir.join("Game.part01.rar"),
                1,
                3,
                &dir.join("Game.PART2.RAR"),
                exact,
            ),
            None
        );
        assert_eq!(
            recorded_volume_path_in_with(
                &dir.join("Game.part01.rar"),
                1,
                3,
                &dir.join("Game.PART02.RAR"),
                exact,
            ),
            Some(dir.join("Game.PART02.RAR"))
        );
        // Old-style RAR works even when no files exist on disk (deleted mid-run or held).
        assert_eq!(
            recorded_volume_path_in_with(&dir.join("Game.rar"), 1, 3, &dir.join("Game.R00"), exact,),
            Some(dir.join("Game.R00"))
        );
        assert_eq!(
            recorded_volume_path_in_with(&dir.join("Game.rar"), 1, 3, &dir.join("Game.r00"), exact,),
            Some(dir.join("Game.r00"))
        );
    }

    #[test]
    fn reverse_rollover_ambiguity_refuses_in_all_discovery_paths_with_move_guidance() {
        let dir = Path::new("/linux");
        let assert_move_err = |err: anyhow::Error, shared: &str, other: &str| {
            let msg = format!("{err:#}");
            assert!(msg.contains(shared), "{msg}");
            assert!(msg.contains(other), "{msg}");
            assert!(msg.contains("Move"), "{msg}");
            assert!(msg.contains("Nothing was modified"), "{msg}");
            assert!(!msg.contains("Name the first volume"), "{msg}");
        };

        // Numbered rollover: .001..999 + .0001..0999 + .1000.
        let mut num_names: Vec<String> = (1..=999).map(|i| format!("game.zip.{i:03}")).collect();
        num_names.extend((1..=1000).map(|i| format!("game.zip.{i:04}")));
        let num_listing = DirListing::from_names(dir, false, num_names.iter().map(String::as_str));

        assert_move_err(
            volume_set_in(&dir.join("game.zip.001"), true, &num_listing).unwrap_err(),
            "game.zip.1000",
            "game.zip.0001",
        );
        assert_move_err(
            volume_set_in(&dir.join("game.zip.0001"), true, &num_listing).unwrap_err(),
            "game.zip.1000",
            "game.zip.001",
        );
        assert_move_err(
            held_volume_names("game.zip.001", &num_names).unwrap_err(),
            "game.zip.1000",
            "game.zip.0001",
        );
        assert_move_err(
            held_volume_names("game.zip.0001", &num_names).unwrap_err(),
            "game.zip.1000",
            "game.zip.001",
        );

        // RAR part rollover: part1..part9 + part01..part09 + part10.
        let mut rar_names: Vec<String> = (1..=9).map(|i| format!("game.part{i}.rar")).collect();
        rar_names.extend((1..=10).map(|i| format!("game.part{i:02}.rar")));
        let rar_listing = DirListing::from_names(dir, false, rar_names.iter().map(String::as_str));

        assert_move_err(
            volume_set_in(&dir.join("game.part1.rar"), true, &rar_listing).unwrap_err(),
            "game.part10.rar",
            "game.part01.rar",
        );
        assert_move_err(
            volume_set_in(&dir.join("game.part01.rar"), true, &rar_listing).unwrap_err(),
            "game.part10.rar",
            "game.part1.rar",
        );
        assert_move_err(
            held_volume_names("game.part1.rar", &rar_names).unwrap_err(),
            "game.part10.rar",
            "game.part01.rar",
        );
        assert_move_err(
            held_volume_names("game.part01.rar", &rar_names).unwrap_err(),
            "game.part10.rar",
            "game.part1.rar",
        );

        // Selected-volumes open path must refuse in both directions too.
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for name in &rar_names {
            fs::write(d.join(name), b"x").unwrap();
        }
        let narrow_sel: Vec<PathBuf> = (1..=10)
            .map(|i| d.join(format!("game.part{i}.rar")))
            .collect();
        let err = match Storage::open_selected_volumes(&narrow_sel[0], &narrow_sel[1..], false) {
            Ok(_) => panic!("part1..part10 selected alongside part01 must refuse"),
            Err(e) => e,
        };
        assert_move_err(err, "game.part10.rar", "game.part01.rar");

        let wide_sel: Vec<PathBuf> = (1..=10)
            .map(|i| d.join(format!("game.part{i:02}.rar")))
            .collect();
        let err = match Storage::open_selected_volumes(&wide_sel[0], &wide_sel[1..], false) {
            Ok(_) => panic!("part01..part10 selected alongside part1 must refuse"),
            Err(e) => e,
        };
        assert_move_err(err, "game.part10.rar", "game.part1.rar");
    }

    #[test]
    fn old_rar_ending_at_z00_does_not_absorb_different_case_split_zip() {
        let dir = Path::new("/linux");
        let mut names = vec!["Game.rar".to_string()];
        for letter in b'r'..=b'y' {
            for n in 0..100 {
                names.push(format!("Game.{}{n:02}", letter as char));
            }
        }
        names.push("Game.z00".into());
        assert_eq!(names.len(), 802);

        // Add an unrelated uppercase split ZIP next to the lowercase old-style RAR.
        let mut with_upper_zip = names.clone();
        with_upper_zip.push("Game.Z01".into());
        with_upper_zip.push("Game.ZIP".into());
        let listing = DirListing::from_names(dir, false, with_upper_zip.iter().map(String::as_str));

        // Old-style RAR stops at Game.z00 and never absorbs Game.Z01.
        let rar_vols = volume_set_in(&dir.join("Game.rar"), true, &listing).unwrap();
        assert_eq!(rar_vols.len(), 802);
        assert_eq!(rar_vols.last().unwrap(), &dir.join("Game.z00"));

        let held_rar = held_volume_names("Game.rar", &with_upper_zip)
            .unwrap()
            .unwrap();
        assert_eq!(held_rar.len(), 802);
        assert_eq!(held_rar.last().unwrap(), "Game.z00");

        // The uppercase split ZIP still resolves and opens as its own 2-part ZIP.
        assert_eq!(
            resolve_first_volume_in(&dir.join("Game.Z01"), &listing).unwrap(),
            dir.join("Game.Z01")
        );
        assert_eq!(
            resolve_first_volume_in(&dir.join("Game.ZIP"), &listing).unwrap(),
            dir.join("Game.Z01")
        );
        assert_eq!(
            volume_set_in(&dir.join("Game.Z01"), true, &listing).unwrap(),
            vec![dir.join("Game.Z01"), dir.join("Game.ZIP")]
        );
        assert_eq!(
            held_volume_names("Game.Z01", &with_upper_zip).unwrap(),
            Some(vec!["Game.Z01".into(), "Game.ZIP".into()])
        );
        assert_eq!(
            held_volume_names("Game.ZIP", &with_upper_zip).unwrap(),
            Some(vec!["Game.Z01".into(), "Game.ZIP".into()])
        );

        // Same-case 803-part old-style RAR (Game.z00 + Game.z01) still discovers Game.z01.
        let mut same_case_rar = names;
        same_case_rar.push("Game.z01".into());
        let same_listing =
            DirListing::from_names(dir, false, same_case_rar.iter().map(String::as_str));
        let full_rar = volume_set_in(&dir.join("Game.rar"), true, &same_listing).unwrap();
        assert_eq!(full_rar.len(), 803);
        assert_eq!(full_rar.last().unwrap(), &dir.join("Game.z01"));
        assert_eq!(
            resolve_first_volume_in(&dir.join("Game.z01"), &same_listing).unwrap(),
            dir.join("Game.rar")
        );
        let held_full = held_volume_names("Game.rar", &same_case_rar)
            .unwrap()
            .unwrap();
        assert_eq!(held_full.len(), 803);
        assert_eq!(held_full.last().unwrap(), "Game.z01");
    }
}
