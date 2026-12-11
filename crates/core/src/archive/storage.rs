//! The archive's bytes, whether one file or a split set (`.001`, `.002`, ...,
//! RAR volumes, or a native split ZIP's `.z01`, ..., `.zip`), and the only
//! code allowed to shrink them.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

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

pub struct Storage {
    parts: Arc<[Part]>,
    /// The first part stays open and locked for the whole run, so two runs
    /// can't eat the same archive. Its reads, writes, cuts and punches go
    /// through this handle rather than its path, because an archive handed
    /// over as an open file may have no path that opens it again. RAR is the
    /// exception: its volume checks still open the first volume by name.
    /// Readers share it; a change takes it alone, since cutting on Windows
    /// moves the handle's position and so do reads there.
    first: Arc<RwLock<platform::Exclusive>>,
    read_changes: Arc<ReadChanges>,
    /// Set for an extraction that keeps the archive. Every method that
    /// changes the archive's bytes refuses from then on, so a bug elsewhere
    /// can't cost the user an archive they asked to keep.
    whole: AtomicBool,
    reads: Arc<Reads>,
    sfv_checked: AtomicBool,
    selected_volumes: bool,
    volume_bindings: Option<Vec<VolumeBinding>>,
    /// The file as it was when this opened it, for an archive of one file.
    /// A scan made from it can be reused only by an open that finds the
    /// file exactly so.
    identity: Option<platform::Identity>,
}

#[derive(Default)]
struct ReadChanges {
    generation: AtomicU64,
    active: AtomicUsize,
}

impl ReadChanges {
    fn begin(&self) -> ArchiveChange<'_> {
        self.active.fetch_add(1, Ordering::AcqRel);
        self.generation.fetch_add(1, Ordering::Release);
        ArchiveChange(self)
    }
}

struct ArchiveChange<'a>(&'a ReadChanges);

impl Drop for ArchiveChange<'_> {
    fn drop(&mut self) {
        // Even a failed change can have written bytes or removed volumes.
        self.0.generation.fetch_add(1, Ordering::Release);
        self.0.active.fetch_sub(1, Ordering::Release);
    }
}

/// How much of the archive its readers have read. Opening a compressed tar
/// decodes all of it before anything else, which takes minutes for a large
/// one, so front ends show this from another thread while an archive opens.
#[derive(Debug, Default)]
pub struct Reads {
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
}

impl Reads {
    /// Makes the whole passes over a compressed tar that use these reads
    /// available to a later open (see [`Self::scanned`]).
    pub fn remember_scans(&self) {
        self.remember.store(true, Ordering::Relaxed);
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

impl Storage {
    /// Opens `path`, plus its sibling volumes if it is part of a split set.
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        Self::open_paths(volume_set(path)?, writable)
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
            let name = path.file_name().context("Select a volume file")?;
            if naming.continuation(&path).is_none() {
                bail!(
                    "{} is not a later volume of {}",
                    path.display(),
                    primary.display()
                );
            }
            if !path.is_file() {
                bail!("{} is not an available volume file", path.display());
            }
            if let Some(earlier) = choices.insert(name.to_os_string(), path.clone())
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
        let last_name = last.as_deref().and_then(Path::file_name);
        let mut paths = vec![primary.clone()];
        while let Some(next) = naming.volume(paths.len()) {
            if let Some(path) = find(&next, &mut choices, &dirs)? {
                paths.push(path);
                continue;
            }
            let given_later = choices
                .keys()
                .any(|name| Some(name.as_os_str()) != last_name);
            if given_later {
                return Err(super::MissingVolume { expected: next }.into());
            }
            break;
        }
        // A split ZIP ends with its `.zip`, which holds the index.
        if let Some(last) = last {
            match find(&last, &mut choices, &dirs)? {
                Some(path) => paths.push(path),
                None => return Err(super::MissingVolume { expected: last }.into()),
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

    pub(crate) fn identify_volumes(&mut self) -> Result<()> {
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
            let next = start.checked_add(len).with_context(|| {
                format!("The combined archive size is too large at {}", p.display())
            })?;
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
            let next = start.checked_add(*len).with_context(|| {
                format!(
                    "The combined archive size is too large at {}",
                    path.display()
                )
            })?;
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
            platform::open_exclusive(path).map_err(|e| match e.kind() {
                io::ErrorKind::WouldBlock => {
                    anyhow!(
                        "{} is in use by another program or HatchZip process",
                        path.display()
                    )
                }
                _ => anyhow!(e).context(format!(
                    "opening {} for reading and writing",
                    path.display()
                )),
            })?
        } else {
            File::open(path)
                .with_context(|| format!("opening {}", path.display()))?
                .into()
        };
        let identity = if parts.len() == 1 {
            platform::file_identity(&first).ok()
        } else {
            None
        };
        Ok(Self {
            parts: parts.into(),
            first: Arc::new(RwLock::new(first)),
            read_changes: Arc::default(),
            whole: AtomicBool::new(false),
            reads: Arc::default(),
            sfv_checked: AtomicBool::new(false),
            selected_volumes: false,
            volume_bindings: None,
            identity,
        })
    }

    /// The file's identity from when it was opened, if it is one file.
    pub(super) fn identity(&self) -> Option<platform::Identity> {
        self.identity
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

    /// The first volume that has another name, if any. Shrinking a file
    /// shrinks it under every name it has, so extracting in place would
    /// empty a hard link that may be the only copy someone meant to keep.
    pub fn hard_linked(&self) -> Option<&Path> {
        self.parts
            .iter()
            .enumerate()
            .find(|(i, p)| {
                let count = match i {
                    0 => platform::file_link_count(&self.first()),
                    _ => platform::link_count(&p.path),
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
        let mut end = 0;
        for (i, p) in self.parts.iter().enumerate() {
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
                match fs::metadata(&p.path) {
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
        let _change = self.read_changes.begin();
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
        let _change = self.read_changes.begin();
        for (i, p) in self.parts.iter().enumerate() {
            let (start, end) = (from.max(p.start), to.min(p.start + p.len));
            if start >= end {
                continue;
            }
            let (offset, len) = (start - p.start, end - start);
            let punched = if i == 0 {
                platform::punch_hole(&self.first_alone(), offset, len)
            } else {
                OpenOptions::new()
                    .write(true)
                    .open(&p.path)
                    .and_then(|f| platform::punch_hole(&f, offset, len))
            };
            if !punched.with_context(|| format!("freeing space in {}", p.path.display()))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Like [`set_len`](Self::set_len), but also cuts volumes that grew past
    /// their original length. Only for undoing an interrupted restore, which
    /// is the one thing that appends to an archive: the volume it appended to
    /// may have been whole, and `set_len` never touches whole volumes.
    pub fn cut_to(&self, len: u64) -> Result<()> {
        self.may_change()?;
        let _change = self.read_changes.begin();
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
        let _change = self.read_changes.begin();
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
                ((p.start + p.len - at) as usize).min(rest.len())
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
        remove_part(
            &part.path,
            self.volume_bindings().map(|ids| (&ids[i], part.len)),
        )
    }

    /// Deletes whatever is left of every part.
    pub fn remove(self) -> Result<()> {
        self.may_change()?;
        let changes = self.read_changes.clone();
        let _change = changes.begin();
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

    /// Checksums must see real EOF and read errors, even where the joined
    /// archive reader would fill a gap with zeros.
    pub(crate) fn checksum_reader(&self, index: usize) -> io::Result<impl Read + '_> {
        if index == 0 {
            Ok(VolumeReader::First {
                storage: self,
                offset: 0,
            })
        } else {
            File::open(&self.parts[index].path).map(VolumeReader::Later)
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
            first: Arc::downgrade(&self.first),
            open: None,
            tail,
            len,
            pos: 0,
            reads: self.reads.clone(),
            read_changes: self.read_changes.clone(),
            generation: self.read_changes.generation.load(Ordering::Acquire),
            ahead: Vec::new(),
            ahead_start: 0,
            jumped: false,
        }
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

    /// Make a deliberate reread go back to the archive, even for a reused reader.
    pub(crate) fn discard_read_ahead(&self) {
        self.read_changes.generation.fetch_add(1, Ordering::Release);
    }

    /// Starts the count over for a pass that reads `total` bytes.
    pub fn expect_reads(&self, total: u64) {
        self.reads.done.store(0, Ordering::Relaxed);
        self.reads.total.store(total, Ordering::Relaxed);
    }
}

enum VolumeReader<'a> {
    First { storage: &'a Storage, offset: u64 },
    Later(File),
}

impl Read for VolumeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::First { storage, offset } => {
                let n = platform::read_at(&storage.first(), buf, *offset)?;
                *offset += n as u64;
                Ok(n)
            }
            Self::Later(file) => file.read(buf),
        }
    }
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
    for ((path, len), binding) in parts.iter().zip(bindings).rev() {
        remove_part(path, Some((binding, *len)))?;
    }
    Ok(())
}

/// The path of the first volume, if `path` names any volume of a split set.
pub fn first_volume(path: &Path) -> PathBuf {
    if let Some(rar) = rar_volume(path) {
        return rar.first();
    }
    if let Some(zip) = zip_volume(path) {
        return zip.segment(0);
    }
    match split_suffix(path) {
        Some((base, width, _)) => numbered(&base, width, 1),
        None => path.to_path_buf(),
    }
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

/// Whether `path` is named as the first volume of a split set, wherever its
/// other volumes are: `.001`, `.z01`, `.part1.rar` or a `.rar`.
pub fn names_first_volume(path: &Path) -> bool {
    VolumeNaming::of_first(path).is_some()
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

fn volume_set(path: &Path) -> Result<Vec<PathBuf>> {
    if rar_volume(path).is_none()
        && let Some(zip) = zip_volume(path)
    {
        if zip.disk != Some(0) {
            bail!(
                "{} is not the first part of a split ZIP. Open {} instead",
                path.display(),
                zip.segment(0).display()
            );
        }
        let mut parts = vec![path.to_path_buf()];
        while zip.segment(parts.len()).exists() {
            parts.push(zip.segment(parts.len()));
        }
        let last = zip.last();
        if !last.exists() {
            bail!(
                "{} is missing. It is the last part of this split ZIP and holds its index, so put \
                 it next to {} and try again. Nothing was modified",
                last.display(),
                path.display()
            );
        }
        parts.push(last);
        return Ok(parts);
    }
    if let Some(rar) = rar_volume(path) {
        if rar.index != 0 {
            bail!(
                "{} is not the first volume. Open {} instead",
                path.display(),
                rar.first().display()
            );
        }
        let mut volumes = vec![path.to_path_buf()];
        while let Some(next) = rar.volume(volumes.len()).filter(|p| p.exists()) {
            volumes.push(next);
        }
        return Ok(volumes);
    }
    let Some((base, width, n)) = split_suffix(path) else {
        return Ok(vec![path.to_path_buf()]);
    };
    if n != 1 {
        bail!(
            "{} is not the first part. Open {} instead",
            path.display(),
            numbered(&base, width, 1).display()
        );
    }
    let mut parts = vec![path.to_path_buf()];
    loop {
        let next = numbered(&base, width, parts.len() as u64 + 1);
        if !next.exists() {
            return Ok(parts);
        }
        parts.push(next);
    }
}

/// `game.7z.001` is `("game.7z", 3, 1)`. Only names with a real extension
/// before the number count, so a file that just happens to end in digits
/// isn't mistaken for a volume.
pub(crate) fn split_suffix(path: &Path) -> Option<(PathBuf, usize, u64)> {
    let name = path.file_name()?.to_str()?;
    let (stem, digits) = name.rsplit_once('.')?;
    if digits.len() < 3 || !digits.bytes().all(|b| b.is_ascii_digit()) || !stem.contains('.') {
        return None;
    }
    Some((
        path.with_file_name(stem),
        digits.len(),
        digits.parse().ok()?,
    ))
}

fn numbered(base: &Path, width: usize, n: u64) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(format!(".{n:0width$}"));
    PathBuf::from(s)
}

const READ_AHEAD: usize = 64 * 1024;

/// Reads the joined archive. Parts or regions that were already truncated
/// away read as zeros: format parsers scan backwards over them looking for
/// end records, and zeros never match a signature.
pub struct Reader {
    parts: Arc<[Part]>,
    /// Weak, so a reader left over never keeps the archive open or locked
    /// after its storage is gone.
    first: Weak<RwLock<platform::Exclusive>>,
    /// The other volumes are still opened by path, one at a time, so a set
    /// of hundreds of volumes doesn't need hundreds of handles.
    open: Option<(usize, File)>,
    tail: Option<Arc<Tail>>,
    len: u64,
    pos: u64,
    reads: Arc<Reads>,
    read_changes: Arc<ReadChanges>,
    generation: u64,
    ahead: Vec<u8>,
    ahead_start: u64,
    jumped: bool,
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.pos;
        let n = self.read_at_pos(buf).inspect_err(|_| {
            self.reads.gaps.fetch_add(1, Ordering::Relaxed);
        })?;
        misread_once(from, &mut buf[..n]);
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

impl Reader {
    fn read_at_pos(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let jumped = std::mem::take(&mut self.jumped);
        let generation = self.read_changes.generation.load(Ordering::Acquire);
        if generation != self.generation {
            self.generation = generation;
            self.ahead.clear();
            self.open = None;
        }
        let live_end = match &self.tail {
            Some(t) if self.pos >= t.start => {
                let at = (self.pos - t.start) as usize;
                let src = t.bytes.get(at..).unwrap_or(&[]);
                let n = src.len().min(buf.len());
                buf[..n].copy_from_slice(&src[..n]);
                self.pos += n as u64;
                return Ok(n);
            }
            Some(t) => t.start,
            None => self.len,
        };
        let n = if buf.len() >= READ_AHEAD
            || self.read_changes.active.load(Ordering::Acquire) != 0
            || self.first.strong_count() == 0
        {
            self.read_direct(buf, live_end)?
        } else if let Some(offset) = self.pos.checked_sub(self.ahead_start)
            && offset < self.ahead.len() as u64
        {
            let available = &self.ahead[offset as usize..];
            let n = available.len().min(buf.len());
            buf[..n].copy_from_slice(&available[..n]);
            n
        } else if jumped {
            // Sparse metadata scans seek over large payloads between headers.
            self.read_direct(buf, live_end)?
        } else {
            self.fill_read_ahead(buf, live_end)?
        };
        self.pos += n as u64;
        Ok(n)
    }

    fn fill_read_ahead(&mut self, buf: &mut [u8], live_end: u64) -> io::Result<usize> {
        let mut ahead = std::mem::take(&mut self.ahead);
        ahead.resize(READ_AHEAD, 0);
        let result = match self.read_volume(&mut ahead, live_end) {
            Ok((0, room)) => {
                ahead.clear();
                // A missing or shortened volume is counted on each read.
                Ok(self.read_gap(buf, room))
            }
            Ok((n, _)) => {
                ahead.truncate(n);
                self.ahead_start = self.pos;
                let take = n.min(buf.len());
                buf[..take].copy_from_slice(&ahead[..take]);
                Ok(take)
            }
            Err(_) => {
                ahead.clear();
                // A device can fail past the bytes the caller asked for.
                self.read_direct(buf, live_end)
            }
        };
        self.ahead = ahead;
        result
    }

    fn read_direct(&mut self, buf: &mut [u8], live_end: u64) -> io::Result<usize> {
        let (n, room) = self.read_volume(buf, live_end)?;
        Ok(if n == 0 { self.read_gap(buf, room) } else { n })
    }

    fn read_gap(&self, buf: &mut [u8], room: usize) -> usize {
        self.reads.gaps.fetch_add(1, Ordering::Relaxed);
        let n = room.min(buf.len());
        buf[..n].fill(0);
        n
    }

    fn read_volume(&mut self, buf: &mut [u8], live_end: u64) -> io::Result<(usize, usize)> {
        let i = self.parts.partition_point(|p| p.start <= self.pos) - 1;
        let part = &self.parts[i];
        let room = (part.start + part.len).min(live_end) - self.pos;
        let room = room.min(buf.len() as u64) as usize;
        let at = self.pos - part.start;
        let n = if i == 0 {
            let first = self
                .first
                .upgrade()
                .ok_or_else(|| io::Error::other("the archive is no longer open"))?;
            let first = first.read().unwrap_or_else(PoisonError::into_inner);
            platform::read_at(&first, &mut buf[..room], at)?
        } else {
            if self.open.as_ref().is_none_or(|(j, _)| *j != i) {
                self.open = File::open(&part.path).ok().map(|f| (i, f));
            }
            match &self.open {
                Some((_, f)) => platform::read_at(f, &mut buf[..room], at)?,
                None => 0,
            }
        };
        Ok((n, room))
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        let pos = pos.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad seek"))?;
        self.jumped |= self.pos.abs_diff(pos) >= READ_AHEAD as u64;
        self.pos = pos;
        Ok(pos)
    }
}

/// How the volumes of a RAR set are named, and which one a path is.
struct RarSet {
    /// The path without the part of the name that changes.
    stem: PathBuf,
    style: RarStyle,
    /// 0 for the first volume.
    index: usize,
    /// Upper case extensions stay upper case.
    upper: bool,
}

enum RarStyle {
    /// `name.part1.rar`, `name.part01.rar`: the number's width is kept.
    Part { width: usize },
    /// `name.rar`, `name.r00`, `name.r01`, ..., `name.r99`, `name.s00`, ...
    Old,
}

impl RarSet {
    fn first(&self) -> PathBuf {
        self.volume(0).expect("the first volume always has a name")
    }

    /// `None` past `name.z99`, the last name the old style has.
    fn volume(&self, index: usize) -> Option<PathBuf> {
        let mut name = self.stem.as_os_str().to_owned();
        let case = |s: String| if self.upper { s.to_uppercase() } else { s };
        match self.style {
            RarStyle::Part { width } => {
                name.push(case(format!(".part{:0width$}.rar", index.checked_add(1)?)));
            }
            RarStyle::Old if index == 0 => name.push(case(".rar".into())),
            RarStyle::Old => {
                let n = index - 1;
                let letter = u8::try_from(n / 100)
                    .ok()
                    .and_then(|l| b'r'.checked_add(l))
                    .filter(|l| *l <= b'z')?;
                name.push(case(format!(".{}{:02}", letter as char, n % 100)));
            }
        }
        Some(PathBuf::from(name))
    }

    fn has_volume(&self, index: usize) -> bool {
        self.volume(index).is_some_and(|p| p.exists())
    }
}

/// Recognises a volume of a RAR set by its name. A bare `name.rar` counts
/// only if `name.r00` sits next to it, so a single RAR file is not a set.
fn rar_volume(path: &Path) -> Option<RarSet> {
    let set = rar_naming(path)?;
    if matches!(set.style, RarStyle::Old) && set.index == 0 && !set.has_volume(1) {
        return None;
    }
    Some(set)
}

/// A bare `name.rar` can be the first volume even with `name.r00` gone.
fn rar_naming(path: &Path) -> Option<RarSet> {
    let set = rar_spelling(path)?;
    // A .zNN can also be a ZIP volume. Old RAR names are used for normal
    // discovery only where the first volume and, for .zNN, .y99 exist.
    if matches!(set.style, RarStyle::Old)
        && set.index > 0
        && (!set.has_volume(0) || (set.index > 800 && !set.has_volume(800)))
    {
        return None;
    }
    Some(set)
}

fn rar_spelling(path: &Path) -> Option<RarSet> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    let upper = name.chars().rev().take(3).all(|c| !c.is_ascii_lowercase());
    let (stem_len, ext) = lower.rsplit_once('.').map(|(s, e)| (s.len(), e))?;
    let stem = &name[..stem_len];
    if ext == "rar" {
        if let Some((before, digits)) = stem.to_ascii_lowercase().rsplit_once(".part")
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let n: usize = digits.parse().ok()?;
            return Some(RarSet {
                stem: path.with_file_name(&name[..before.len()]),
                style: RarStyle::Part {
                    width: digits.len(),
                },
                index: n.checked_sub(1)?,
                upper,
            });
        }
        return Some(RarSet {
            stem: path.with_file_name(stem),
            style: RarStyle::Old,
            index: 0,
            upper,
        });
    }
    let bytes = ext.as_bytes();
    if bytes.len() == 3
        && (b'r'..=b'z').contains(&bytes[0])
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
    {
        let n = usize::from(bytes[0] - b'r') * 100
            + usize::from(bytes[1] - b'0') * 10
            + usize::from(bytes[2] - b'0');
        return Some(RarSet {
            stem: path.with_file_name(stem),
            style: RarStyle::Old,
            index: n + 1,
            upper,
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

    /// The index of the volume after the first that `path` is named as, in
    /// whatever folder it is. A split ZIP's `.zip` counts as one too.
    fn continuation(&self, path: &Path) -> Option<usize> {
        let name = path.file_name()?;
        let index = match self {
            Self::Rar(_) => rar_spelling(path)?.index,
            Self::Numbered { .. } => usize::try_from(split_suffix(path)?.2.checked_sub(1)?).ok()?,
            Self::Zip(_) => match zip_naming(path)?.disk {
                Some(disk) => disk,
                None => {
                    let last = self.last()?;
                    return (last.file_name() == Some(name)).then_some(usize::MAX);
                }
            },
        };
        (index > 0 && self.volume(index).as_deref().and_then(Path::file_name) == Some(name))
            .then_some(index)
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
    /// Upper case extensions stay upper case.
    upper: bool,
}

impl ZipSet {
    fn named(&self, ext: String) -> PathBuf {
        let mut name = self.stem.as_os_str().to_owned();
        name.push(if self.upper { ext.to_uppercase() } else { ext });
        PathBuf::from(name)
    }

    fn segment(&self, disk: usize) -> PathBuf {
        self.named(format!(".z{:02}", disk + 1))
    }

    fn last(&self) -> PathBuf {
        self.named(".zip".into())
    }
}

/// A native split ZIP segment by its name alone: any `.zNN`, and any `.zip`.
fn zip_naming(path: &Path) -> Option<ZipSet> {
    let name = path.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    let upper = !ext.chars().any(|c| c.is_ascii_lowercase());
    let lower = ext.to_ascii_lowercase();
    let disk = if lower == "zip" {
        None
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
        Some(n.checked_sub(1)?)
    };
    Some(ZipSet {
        stem: path.with_file_name(stem),
        disk,
        upper,
    })
}

/// The native split ZIP `path` is a segment of. Any `.zNN` is one; a `.zip`
/// only when `<stem>.z01` is next to it, or the journal of an extraction
/// that has already deleted `<stem>.z01`'s neighbours is. Callers ask
/// [`rar_volume`] first, which takes a `.zNN` next to its RAR set.
fn zip_volume(path: &Path) -> Option<ZipSet> {
    let set = zip_naming(path)?;
    if set.disk.is_none() {
        let first = set.segment(0);
        let mut journal = first.as_os_str().to_owned();
        journal.push(".hatchzip");
        if !first.exists() && !Path::new(&journal).exists() {
            return None;
        }
    }
    Some(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ahead_stays_within_a_volume_and_counts_only_returned_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("example.zip.001");
        let second = dir.path().join("example.zip.002");
        fs::write(&first, vec![b'a'; READ_AHEAD])?;
        fs::write(&second, b"bcd")?;
        let storage = Storage::open(&first, false)?;
        let mut reader = storage.reader(None);
        let mut large = vec![0; READ_AHEAD];
        reader.read_exact(&mut large)?;
        assert!(reader.ahead.is_empty());

        // A metadata scan that jumps to a distant header only reads its request.
        reader.seek(SeekFrom::Start(0))?;
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        assert!(reader.ahead.is_empty());

        reader.seek(SeekFrom::Start(READ_AHEAD as u64 - 2))?;
        storage.expect_reads(5);
        let mut small = [0; 5];
        assert_eq!(reader.read(&mut small)?, 2);
        assert_eq!(&small[..2], b"aa");
        assert_eq!(reader.ahead.len(), 2);
        assert_eq!(reader.read(&mut small)?, 3);
        assert_eq!(&small[..3], b"bcd");
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 5);

        storage.expect_reads(1);
        reader.seek(SeekFrom::Start(READ_AHEAD as u64 + 1))?;
        reader.read_exact(&mut small[..1])?;
        assert_eq!(small[0], b'c');
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn short_backward_seeks_reuse_read_ahead_only_inside_its_range() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.bin");
        fs::write(&path, b"abcdefgh")?;
        let storage = Storage::open(&path, false)?;
        let mut reader = storage.reader(None);
        reader.seek(SeekFrom::Start(2))?;
        let mut bytes = [0; 3];
        reader.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"cde");
        assert_eq!(reader.ahead_start, 2);

        reader.seek(SeekFrom::Current(-2))?;
        reader.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"def");
        assert_eq!(reader.ahead_start, 2);

        reader.seek(SeekFrom::Start(1))?;
        reader.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"bcd");
        assert_eq!(reader.ahead_start, 1);
        Ok(())
    }

    #[test]
    fn read_ahead_stops_at_the_saved_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.bin");
        fs::write(&path, b"abcdeold bytes")?;
        let storage = Storage::open(&path, false)?;
        let tail = Arc::new(Tail {
            start: 5,
            bytes: b"XYZ".to_vec(),
        });
        let mut reader = storage.reader(Some(tail));
        reader.seek(SeekFrom::Start(2))?;
        let mut bytes = [0; 6];
        reader.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"cdeXYZ");
        assert_eq!(reader.ahead, b"cde");
        assert_eq!(reader.read(&mut bytes)?, 0);
        assert_eq!(storage.reads().gaps.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn an_open_reader_drops_read_ahead_after_punch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.bin");
        fs::write(&path, vec![b'x'; READ_AHEAD * 2])?;
        let storage = Storage::open(&path, true)?;
        let mut reader = storage.reader(None);
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        assert_eq!(reader.ahead.len(), READ_AHEAD);
        let cached_generation = reader.generation;

        let punched = storage.punch(0, READ_AHEAD as u64)?;
        reader.seek(SeekFrom::Start(0))?;
        reader.read_exact(&mut byte)?;
        // Unsupported filesystems still take the invalidation path.
        assert_ne!(reader.generation, cached_generation);
        assert_eq!(byte, [if punched { 0 } else { b'x' }]);

        reader.seek(SeekFrom::Start(READ_AHEAD as u64))?;
        reader.read_exact(&mut byte)?;
        assert_eq!(byte, [b'x']);
        Ok(())
    }

    #[test]
    fn an_open_reader_drops_read_ahead_after_cut_to() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.bin");
        fs::write(&path, b"abcdef")?;
        let storage = Storage::open(&path, true)?;
        let mut reader = storage.reader(None);
        reader.read_exact(&mut [0])?;
        assert_eq!(reader.ahead, b"abcdef");

        storage.cut_to(3)?;
        let mut rest = [0; 5];
        reader.read_exact(&mut rest)?;
        assert_eq!(&rest, b"bc\0\0\0");
        assert_eq!(storage.reads().gaps.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn an_open_reader_drops_stale_bytes_and_handles_after_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("example.zip.001");
        let second = dir.path().join("example.zip.002");
        fs::write(&first, b"abc")?;
        fs::write(&second, b"def")?;
        let storage = Storage::open(&first, true)?;
        let mut reader = storage.reader(None);
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        assert_eq!(reader.ahead, b"abc");

        storage.write_at(1, b"X")?;
        reader.read_exact(&mut byte)?;
        assert_eq!(byte, [b'X']);
        reader.seek(SeekFrom::Start(3))?;
        reader.read_exact(&mut byte)?;
        assert_eq!(reader.ahead, b"def");
        assert!(reader.open.is_some());

        storage.set_len(3)?;
        reader.read_exact(&mut byte)?;
        assert_eq!(byte, [0]);
        assert!(reader.open.is_none());
        assert!(reader.ahead.is_empty());
        assert_eq!(storage.reads().gaps.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn deliberately_rereading_ignores_buffered_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.bin");
        fs::write(&path, b"abc")?;
        let storage = Storage::open(&path, false)?;
        let mut reader = storage.reader(None);
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        assert_eq!(reader.ahead, b"abc");
        reader.ahead[0] = b'X';

        storage.discard_read_ahead();
        reader.seek(SeekFrom::Start(0))?;
        reader.read_exact(&mut byte)?;
        assert_eq!(byte, [b'a']);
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

        let error = Storage::from_parts(&[(first, u64::MAX - 1), (second, 2)], false)
            .err()
            .expect("a joined length above u64::MAX must fail");
        assert!(
            error
                .to_string()
                .contains("combined archive size is too large")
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
        let set = RarSet {
            stem: PathBuf::from("set"),
            style: RarStyle::Old,
            index: 0,
            upper: false,
        };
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
}
