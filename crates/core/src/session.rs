//! Opening an archive for extraction and working out whether it fits. Shared
//! by the command line and the GUI, so the two never disagree.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::archive::Unit;
use crate::archive::names::NameEncoding;
use crate::archive::storage::{self, Reads, Storage};
use crate::engine::Job;
use crate::fsutil;
use crate::journal::{HeldIdentity, Journal, Paths, Plan};
use crate::one_line;

/// Names the folder where extraction and pack records are kept, for a
/// system with no such folder of its own: Android has none until the app
/// says where. Call it before opening anything; only the earliest call
/// counts.
pub fn set_state_dir(dir: PathBuf) {
    crate::chosen::name_state_dir(dir);
}

static DELETES_ARCHIVES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Says this front end deletes the archives it extracts itself, as an app
/// holding only a descriptor to one must; see [`begin_leaving_archive`].
/// Call it once, before opening anything. Every other front end refuses to
/// start or go on with such a run, which only the one that started it can
/// finish.
pub fn front_end_deletes_archives() {
    DELETES_ARCHIVES.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn deletes_archives() -> bool {
    DELETES_ARCHIVES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether records have a folder to go in, from the system or
/// [`set_state_dir`]. Without one, extraction in place and pack refuse to
/// start, since they could not be resumed.
pub fn has_state_dir() -> bool {
    crate::chosen::state_dir().is_some()
}

pub use crate::chosen::MergeProblem;

/// Check the complete selection before saving any new identities. A journal
/// supersedes the initial file size and timestamps as soon as extraction
/// starts. The return value lets a repeated glob resume with one member left.
pub fn prepare_merge_set(archives: &[PathBuf], output: &Output) -> Result<bool> {
    let Some(out) = output.path() else {
        return Ok(false);
    };
    let several = archives.len() > 1;
    let mut pending = Vec::new();
    let mut continuing = false;
    for archive in archives {
        let (primary, paths) = locate(archive)?;
        // A folder or a link given alone is refused by the extraction
        // itself, which says what to do; opening it here would not.
        if !several && primary.symlink_metadata().is_ok_and(|m| !m.is_file()) {
            continue;
        }
        if paths.exists() {
            if several {
                let (journal, _) = Journal::load(&paths)?;
                check_output(&journal, &primary, output)?;
                journal.check_merge_input()?;
            }
            continue;
        }
        let member = crate::chosen::MergeMember::new(&primary, out)?;
        if member.matches(&primary)? {
            continuing = true;
        } else if several {
            pending.push(member);
        }
    }
    for member in pending {
        member.remember()?;
    }
    Ok(several || continuing)
}

/// A complete split set whose parts were located one by one, opened for
/// listing and testing.
pub struct VolumeInspection(Job);

impl VolumeInspection {
    pub fn entries(&self) -> impl Iterator<Item = &crate::archive::Item> {
        self.0.units.iter().rev().flat_map(|unit| &unit.items)
    }

    pub fn archive_size(&self) -> u64 {
        self.0.storage.original_len()
    }

    pub fn output_size(&self) -> u64 {
        self.0.remaining_size()
    }

    pub fn check_sfv(&self, cancelled: &dyn Fn() -> bool) -> Result<Option<PathBuf>> {
        check_sfv(&self.0.storage, cancelled)
    }

    pub fn verify(&self, on_bytes: &(dyn Fn(u64) + Sync)) -> Result<()> {
        self.0.verify(on_bytes)
    }
}

/// Opens the first volume and locates subsequent siblings and the explicitly
/// selected missing volumes. A missing part is reported as a
/// [`crate::archive::MissingVolume`]. `names` is how a ZIP's names that are
/// not UTF-8 are read, detected when `None`.
pub fn inspect_volumes(
    primary: &Path,
    selected: &[PathBuf],
    password: Option<&str>,
    names: Option<NameEncoding>,
    reads: &Arc<Reads>,
) -> Result<VolumeInspection> {
    if Paths::for_archive(primary).exists() {
        bail!(
            "this archive is partially extracted and cannot be tested. Resume or restore it first"
        );
    }
    Job::open_selected_volumes(
        primary,
        selected,
        false,
        true,
        password,
        names,
        false,
        reads.clone(),
    )
    .map(VolumeInspection)
}

/// Opens the selected set and checks the password required to read it.
pub fn inspect_volumes_encrypted(
    primary: &Path,
    selected: &[PathBuf],
    password: &mut Option<String>,
    names: Option<NameEncoding>,
    reads: &Arc<Reads>,
    ask: impl FnMut(bool) -> Option<String>,
) -> Result<VolumeInspection> {
    with_password(password, ask, |password| {
        let archive = inspect_volumes(primary, selected, password, names, reads)?;
        archive.0.check_password()?;
        Ok(archive)
    })
}

pub(crate) fn with_password<T>(
    password: &mut Option<String>,
    mut ask: impl FnMut(bool) -> Option<String>,
    mut open: impl FnMut(Option<&str>) -> Result<T>,
) -> Result<T> {
    let mut wrong = false;
    loop {
        let error = match open(password.as_deref()) {
            Ok(archive) => return Ok(archive),
            Err(error) => error,
        };
        if error.is::<crate::archive::WrongPassword>() {
            wrong = true;
        } else if !error.is::<crate::archive::PasswordNeeded>() {
            return Err(error);
        }
        let Some(entered) = ask(wrong) else {
            return Err(error);
        };
        *password = Some(entered);
    }
}

/// The first part of one split archive among `parts`, given in any order
/// and from any folders, and the other parts, for [`Volumes::given`].
pub fn first_of_parts(parts: &[PathBuf]) -> Result<(PathBuf, Vec<PathBuf>)> {
    let mut first: Option<&PathBuf> = None;
    for part in parts.iter().filter(|p| storage::names_first_volume(p)) {
        match first {
            Some(f) if !fsutil::same_path(f, part) => bail!(
                "{} and {} are both first parts. Give the parts of one archive. Nothing was \
                 modified",
                f.display(),
                part.display()
            ),
            _ => first = Some(part),
        }
    }
    let Some(first) = first else {
        bail!(
            "none of the parts given is the first part of a split archive, such as \
             game.7z.001, game.z01 or game.part1.rar. Give it too. Nothing was modified"
        );
    };
    let rest = parts
        .iter()
        .filter(|p| !fsutil::same_path(p, first))
        .cloned()
        .collect();
    Ok((first.clone(), rest))
}

/// The first volume of the archive and where its journal lives. Paths are
/// made absolute so a resume works from any directory.
pub fn locate(archive: &Path) -> Result<(PathBuf, Paths)> {
    // A pack that removes its sources writes the archive under this name
    // until it is complete. It has no index yet, and whatever a reader made
    // of it would not be the folder that was packed.
    // The suffix is looked for in the name as it is: a lowercased copy can
    // be longer or shorter in bytes (the Kelvin sign becomes a `k`), so its
    // lengths say nothing about where to cut this one.
    let name = archive.to_string_lossy();
    let suffix = crate::pack::remove::WORK_SUFFIX;
    let cut = name
        .len()
        .checked_sub(suffix.len())
        .filter(|at| name.is_char_boundary(*at));
    if let Some(at) = cut
        && name[at..].eq_ignore_ascii_case(suffix)
    {
        let stem = &name[..at];
        bail!(
            "{} is an archive `hatchzip pack` has not finished. Run that pack command again to \
             finish it, or `hatchzip pack --restore {stem}` to put its files back",
            archive.display()
        );
    }
    let absolute =
        std::path::absolute(archive).with_context(|| format!("resolving {}", archive.display()))?;
    let primary = storage::resolve_first_volume(&absolute)?;
    let paths = Paths::for_archive(&primary);
    if absolute != primary {
        // Discovery stops at a gap. A later name must not select an earlier
        // set that leaves it behind. On resume some members are already gone.
        let parts = if paths.exists() {
            Journal::load(&paths)?
                .0
                .parts
                .into_iter()
                .map(|(p, _)| p)
                .collect()
        } else {
            storage::volume_set(&primary, false)?
        };
        if !parts.contains(&absolute) && !parts.iter().any(|p| fsutil::same_path(p, &absolute)) {
            return Err(storage::outside_set(&absolute, &parts));
        }
    }
    Ok((primary, paths))
}

/// The archive a finished run offers to extract for `path`, one of the files
/// in `written`, the files it wrote: the first volume of its set, so a set
/// is offered once whichever volume is asked about. `None` unless `path` and
/// that first volume are archives by name and signature, and every volume of
/// the set is in `written` ([`volumes_written`]). A native split ZIP is
/// found by its `.z01`, whose split marker no other check names.
///
/// An archive with progress files next to it (a journal, its tail or
/// folder list, a split ZIP's stub) is never offered, even when the run
/// wrote them: a resume would follow what they say, not what the person
/// was offered. A split ZIP is also opened read only, so a set whose index
/// names more segments than are there is not offered.
pub fn nested_offer(path: &Path, written: &HashSet<PathBuf>) -> Option<PathBuf> {
    crate::archive::nested_kind(path)?;
    let (primary, paths) = locate(path).ok()?;
    // A `.zip` that happens to start with a local header names the set of
    // the `.z01` next to it, which must itself look like a first segment.
    let kind = crate::archive::nested_kind(&primary)?;
    let side_files = [&paths.journal, &paths.tail, &paths.folders]
        .into_iter()
        .chain(&paths.state)
        .chain(&paths.stub)
        .any(|p| fs::symlink_metadata(p).is_ok());
    if side_files || !volumes_written(&primary, written) {
        return None;
    }
    // Opening reads only the index and the local headers, and checks the
    // segment count against the index. Other formats are not opened here:
    // a compressed tar is decompressed in full to list it.
    if kind == crate::archive::SPLIT_ZIP {
        Job::open(&primary, false, None, Arc::default()).ok()?;
    }
    Some(primary)
}

/// Whether every volume of the set whose first volume is `primary` that
/// exists on disk is in `written`. A set that is not split has one volume.
///
/// Extracting a set in place removes every volume, so an offer to extract it
/// must not take in one the run did not write: a `.zip` next to the person's
/// own `.z01` is the last segment of their set, not of the run's.
///
/// A native split ZIP also needs its `.zip`, which holds the index. A
/// segment in `written` past a missing one, such as a `.z03` without the
/// `.z02`, also makes this false. That only catches the gaps the run's own
/// files show: a set missing its last segments before the `.zip` passes,
/// and only opening it, which checks the index, finds that.
pub fn volumes_written(primary: &Path, written: &HashSet<PathBuf>) -> bool {
    let written_keys: HashSet<Vec<u8>> = written
        .iter()
        .map(|p| crate::platform::path_key(p))
        .collect();
    let primary_key = crate::platform::path_key(primary);
    if !written_keys.contains(&primary_key) {
        return false;
    }
    let Ok(volumes) = storage::volume_set(primary, true) else {
        return false;
    };
    let volume_keys: HashSet<Vec<u8>> = volumes
        .iter()
        .map(|v| crate::platform::path_key(v))
        .collect();
    if !volume_keys.is_subset(&written_keys) {
        return false;
    }
    let beyond_a_gap = written.iter().any(|w| {
        w.parent()
            .zip(primary.parent())
            .is_some_and(|(a, b)| a == b || fsutil::same_path(a, b))
            && !volume_keys.contains(&crate::platform::path_key(w))
            && match storage::resolve_first_volume(w) {
                Ok(first) => crate::platform::path_key(&first) == primary_key,
                Err(_) => storage::shares_volume_stem(w, primary),
            }
    });
    !beyond_a_gap
}

/// Where an extraction goes, and who said so. A half-extracted archive's
/// progress files lie next to it, where whoever supplied the archive could
/// have put them, so a resume follows them only into a folder this
/// computer recorded starting that extraction in (see [`check_output`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// The folder next to the archive ([`default_output`]), or for a
    /// half-extracted archive the folder its journal records.
    Default,
    /// A folder HatchZip worked out itself, such as the one "Extract to
    /// folder" names after the archive. A resume goes there only when the
    /// journal says so too, and is trusted as [`Output::Default`] is.
    Computed(PathBuf),
    /// A folder the person named for this run, typed or picked.
    Named(PathBuf),
}

impl Output {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Default => None,
            Self::Computed(p) | Self::Named(p) => Some(p),
        }
    }
}

// Made once per open and taken apart at once, so the size of the largest
// variant costs nothing worth boxing for.
#[allow(clippy::large_enum_variant)]
pub enum State {
    /// Nothing touched yet. Nothing changes on disk until [`begin`] writes
    /// the journal.
    Fresh(Job, PathBuf),
    Resume(Job, Journal),
    /// The archive is gone but the run died before cleaning up.
    Orphan(Journal),
}

/// Asks again what a run recorded when it began: see
/// [`crate::engine::check_case_record`].
pub(crate) fn check_recorded_case(journal: &Journal) -> Result<()> {
    crate::engine::check_case_record(
        &journal.output,
        &journal.case_folders,
        journal.case_beyond_ascii,
    )
}

/// Once a run has committed anything, its output folder holds entries the
/// archive no longer has. If the folder is gone from its path it was moved,
/// renamed or deleted, and making a new one there would split the
/// extraction between two folders without a word.
pub(crate) fn check_output_still_there(journal: &Journal) -> Result<()> {
    let original: u64 = journal.parts.iter().map(|p| p.1).sum();
    let started = journal.done || journal.resume.is_some() || journal.committed_len < original;
    if started
        && fs::symlink_metadata(&journal.output)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        // A restore removes the output folder it made once nothing is left
        // in it, and a crash before it deletes the journal leaves just this.
        if journal.restoring.is_some() {
            bail!(
                "{} is missing, and a restore of this archive was interrupted. Run `hatchzip \
                 restore` to complete it. If the folder was moved or renamed, put it back \
                 first. Nothing was modified",
                journal.output.display()
            );
        }
        bail!(
            "{} is missing, and it holds the entries already extracted. If it was moved or \
             renamed, put it back to resume. Nothing was modified",
            journal.output.display()
        );
    }
    Ok(())
}

/// Whether names that differ only in case can both exist in `dir`, as far as
/// HatchZip knows.
pub fn case_sensitive(dir: &Path) -> bool {
    crate::platform::case_sensitive(dir)
}

/// Options that control how entry names are decoded or renamed when opening
/// an archive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenOptions {
    /// How a ZIP's names that are not marked as UTF-8 are read; detected when
    /// `None`.
    pub names: Option<NameEncoding>,
    /// Replace trailing spaces and dots in each path component with `_`,
    /// refusing any clash before the archive is touched.
    pub rename_trailing: bool,
}

/// `writable` is false for anything that only looks, so it works on
/// read-only media and never takes the lock. For a fresh extraction the
/// output folder may already hold other files, but no folder where the
/// archive has a file or the other way round; files the archive would
/// replace are listed by [`existing`]. `password` only matters for encrypted archives; see
/// [`open_encrypted`] for the ask-and-retry loop front ends want. What
/// opening reads is counted in `reads`, which a front end can show from
/// another thread: a compressed tar is read in full here.
///
/// `only` limits a fresh extraction to those entries and the folders among
/// them (see [`Job::select`]), which [`begin`] then allows only while the
/// archive is kept. A half-extracted archive goes on with the selection its
/// journal records, and one given here must be part of it.
pub fn open(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<&str>,
    reads: &Arc<Reads>,
) -> Result<State> {
    open_with(
        primary,
        paths,
        output,
        only,
        writable,
        password,
        OpenOptions::default(),
        reads,
    )
}

/// [`open`] with explicit [`OpenOptions`].
#[allow(clippy::too_many_arguments)]
pub fn open_with(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<&str>,
    options: OpenOptions,
    reads: &Arc<Reads>,
) -> Result<State> {
    open_any(
        primary,
        paths,
        output,
        only,
        writable,
        password,
        options,
        Volumes::default(),
        reads,
        false,
    )
}

/// [`open`] for an archive of one file the caller already opened, as Android
/// hands over a picked document. `name` is only what the archive is called
/// in messages and in the journal: nothing opens, reads or deletes a file by
/// it, and no path is worked out from it, so the file may have been renamed
/// or have no path at all. `file` stays the caller's; the run uses a copy of
/// the descriptor, which a writable open locks until the run lets go.
///
/// A run's progress files go in a folder of the front end's own
/// ([`Paths::held`]). When they hold an extraction under way, `file` must be
/// the archive it began on: same file number, a length the run could have
/// left, and the same first bytes (see [`crate::journal::HeldIdentity`]).
/// Then this is a resume, or a finish for a run that got past its last
/// commit, and the extraction goes on in place or keeping the archive, as
/// it began. Anything else is refused, before anything is read:
///
/// - without a folder to extract to: the folder next to `name`
///   ([`Output::Default`]) means nothing for a file with no path;
/// - when `name` names a volume of a split set, which is only opened by path;
/// - for a writable open, when `paths` is not a [`Paths::held`], or when any
///   of its files is where a run by path would look for progress: next to
///   `name`, or named like those files (`.hatchzip`, `.hatchzip-tail`,
///   `.hatchzip-folders`), so no extraction by path ever takes up a held
///   run's progress.
#[allow(clippy::too_many_arguments)]
pub fn open_held(
    file: &fs::File,
    name: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<&str>,
    reads: &Arc<Reads>,
) -> Result<State> {
    if storage::names_a_volume(name) {
        bail!(
            "{} is part of a split archive. Hand over all of its parts. Nothing was modified",
            name.display()
        );
    }
    open_held_set(
        file,
        Vec::new(),
        &[name.to_path_buf()],
        paths,
        output,
        only,
        writable,
        password,
        reads,
    )
}

/// [`open_held`] for a split set handed over open: `file` is its first
/// volume, `later` the others in order, and `names` every volume's name,
/// the first's included, as [`storage::held_volume_names`] orders them.
/// Nothing is opened by those names. When the run's progress files hold an
/// extraction under way, a volume the run emptied already may be `None`,
/// since the front end deletes each one as it is emptied; one it still
/// needs must be there and be the volume it began on.
#[allow(clippy::too_many_arguments)]
pub fn open_held_set(
    file: &fs::File,
    later: Vec<Option<fs::File>>,
    names: &[PathBuf],
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<&str>,
    reads: &Arc<Reads>,
) -> Result<State> {
    let name = names
        .first()
        .context("an archive handed over open needs a name")?;
    if names.len() != later.len() + 1 {
        bail!("each volume handed over needs a name. Nothing was modified");
    }
    if !later.is_empty() && !storage::names_first_volume(name) {
        bail!(
            "{} is not the first part of a split archive. Nothing was modified",
            name.display()
        );
    }
    if output == Output::Default {
        bail!(
            "name the folder to extract {} to. Nothing was modified",
            name.display()
        );
    }
    if writable {
        if held_paths_look_like_a_path_run(name, paths) {
            bail!(
                "the progress files of an archive handed over open must be kept apart from \
                 those of an extraction by path. Nothing was modified"
            );
        }
        if paths.identity.is_none() {
            bail!(
                "the progress files of an archive handed over open go in a folder of their own \
                 (Paths::held). Nothing was modified"
            );
        }
    }
    // Held for the whole run, so no other run and no discard works on
    // these progress files meanwhile.
    let run_lock = if writable {
        Some(paths.lock_run()?)
    } else {
        None
    };
    if paths.identity.is_some() && paths.exists() {
        return open_held_progress(
            file, later, names, paths, &output, only, writable, password, reads, run_lock,
        );
    }
    let later = later
        .into_iter()
        .zip(&names[1..])
        .map(|(f, n)| f.ok_or_else(|| crate::archive::MissingVolume::new(n.clone()).into()))
        .collect::<Result<Vec<_>>>()?;
    let mut job = Job::open_held_set(file, names, later, writable, password, reads.clone())?;
    if let Some(out) = output.path() {
        job.punch_beside(&std::path::absolute(out)?);
    }
    if let Some(lock) = run_lock {
        job.storage.keep_run_lock(lock);
    }
    let state = open_fresh(job, paths, output, only, writable)?;
    if writable && let State::Fresh(job, out) = &state {
        check_held_own_files(job, paths, out)?;
    }
    Ok(state)
}

/// [`check_own_files`] for an archive handed over open, whose name says
/// nothing about where it is: refuses an entry that would land on the
/// archive itself, told by its identity, or on one of the run's progress
/// files in `paths`. Either would be moved aside as a file the run
/// replaces and deleted at the end.
pub(crate) fn check_held_own_files(job: &Job, paths: &Paths, out: &Path) -> Result<()> {
    let archive = job.storage.held_identities();
    let folded = |p: &Path| {
        let dir = p.parent().and_then(|d| fs::canonicalize(d).ok());
        let name = p
            .file_name()
            .map(|n| fsutil::fold_name(&n.to_string_lossy()));
        (dir, name)
    };
    let lock = paths.identity.as_ref().map(|i| i.with_file_name("lock"));
    let progress: Vec<_> = [&paths.journal, &paths.tail, &paths.folders]
        .into_iter()
        .chain(&paths.state)
        .chain(&paths.stub)
        .chain(&paths.identity)
        .chain(&lock)
        .map(|p| folded(p))
        .collect();
    for item in job.units.iter().flat_map(|u| &u.items) {
        let dest = out.join(&item.path);
        let is_archive = !archive.is_empty()
            && crate::platform::path_identity(&dest).is_ok_and(|d| {
                archive
                    .iter()
                    .any(|a| (d.file, d.volume) == (a.file, a.volume))
            });
        // Each progress file is written through `<name>.tmp` first.
        let at = folded(&dest);
        let is_progress = at.0.is_some()
            && progress.iter().any(|(dir, name)| {
                *dir == at.0
                    && name
                        .as_ref()
                        .zip(at.1.as_ref())
                        .is_some_and(|(p, d)| *d == *p || *d == format!("{p}.tmp"))
            });
        if is_archive || is_progress {
            bail!(
                "'{}' would be extracted onto {}, one of the archive's own files. Choose another \
                 destination. Nothing was modified",
                one_line(&item.path),
                crate::platform::shown_path(&dest)
            );
        }
    }
    Ok(())
}

/// The half-done extraction in a held run's progress files, taken up for
/// `file` once [`load_held`] says it is the archive the run began on.
#[allow(clippy::too_many_arguments)]
fn open_held_progress(
    file: &fs::File,
    later: Vec<Option<fs::File>>,
    names: &[PathBuf],
    paths: &Paths,
    output: &Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<&str>,
    reads: &Arc<Reads>,
    run_lock: Option<crate::platform::Exclusive>,
) -> Result<State> {
    let name = &names[0];
    let (mut journal, tail) = load_held(file, later, name, paths, run_lock)?;
    if journal.parts.iter().map(|p| &p.0).ne(names.iter()) {
        bail!(
            "the parts handed over are not the ones {} was extracted from. Nothing was modified",
            name.display()
        );
    }
    // The folder is the journal's; one named now must be the same. No
    // record vouches for it: only the front end writes in `paths`.
    if let Some(o) = output.path()
        && !fsutil::same_path(&std::path::absolute(o)?, &journal.output)
    {
        bail!(
            "{} is already partially extracted to {}. Complete or restore that extraction \
             first. Nothing was modified",
            name.display(),
            journal.output.display()
        );
    }
    if writable && !journal.done {
        journal.check_folders(paths)?;
    }
    if writable {
        check_recorded_case(&journal)?;
        check_output_still_there(&journal)?;
    }
    if journal.restoring.is_some() {
        if !writable {
            bail!(
                "a restore of {} was interrupted. Restore it again to complete it, or extract it \
                 to resume the extraction",
                name.display()
            );
        }
        crate::restore::recover(&mut journal, paths)?;
    }
    // Every unit is out: only the emptying, the links and the folders are
    // left, and nothing is read from the archive again.
    if journal.done {
        return Ok(State::Orphan(journal));
    }
    if let Some(given) = only {
        check_same_selection(&journal, given)?;
    }
    // A writable resume checks the file again once it holds it locked,
    // before anything is cut (see `Journal::reopen_storage`).
    let mut job = Job::resume(&journal, tail, writable, password, reads.clone())?;
    job.punch_beside(&journal.output);
    check_no_links_on_the_way(&job, &journal.output)?;
    if writable {
        check_held_own_files(&job, paths, &journal.output)?;
    }
    Ok(State::Resume(job, journal))
}

/// Loads a held run's journal and checks that `file` is the archive it was
/// written for ([`crate::journal::HeldIdentity::check`]), which from then
/// on is what the run works on.
pub(crate) fn load_held(
    file: &fs::File,
    mut later: Vec<Option<fs::File>>,
    name: &Path,
    paths: &Paths,
    run_lock: Option<crate::platform::Exclusive>,
) -> Result<(Journal, Arc<storage::Tail>)> {
    let (mut journal, tail) = Journal::load(paths)?;
    // As in `open_any`: only the front end that started such a run goes on
    // with it, restores it or finishes it.
    if journal.leave_archive && !deletes_archives() {
        bail!(
            "{} is being extracted by the app that started it, which deletes the archive \
             itself. Continue or finish the extraction in that app. Nothing was modified",
            name.display()
        );
    }
    let identity = HeldIdentity::load(paths)?;
    if journal.shared || journal.selected_volumes() {
        bail!(
            "{} is not the journal of an archive handed over open. Nothing was modified",
            paths.journal.display()
        );
    }
    if journal.parts.len() != later.len() + 1 {
        bail!(
            "{} was extracted from {} parts, and {} were handed over. Nothing was modified",
            name.display(),
            journal.parts.len(),
            later.len() + 1
        );
    }
    identity.check(file, &journal)?;
    identity.check_later(&mut later, &journal)?;
    let file = file
        .try_clone()
        .with_context(|| format!("opening {}", name.display()))?;
    held_test_change(&file, paths);
    let identity_at = paths
        .identity
        .clone()
        .context("an archive handed over open needs Paths::held")?;
    journal.held = Some(crate::journal::Held {
        file,
        identity,
        journal_at: paths.journal.clone(),
        identity_at,
        later,
        _run_lock: run_lock,
    });
    Ok((journal, tail))
}

/// Lets the test suite change the held archive or its journal between the
/// check made before the run takes its lock and the one made after:
/// `HATCHZIP_HELD_CHANGE_AFTER_CHECK=<offset>` turns over the byte there,
/// `=journal` moves the journal's cut on by one byte, as another run would.
fn held_test_change(file: &fs::File, paths: &Paths) {
    if !cfg!(debug_assertions) {
        return;
    }
    let Ok(what) = std::env::var("HATCHZIP_HELD_CHANGE_AFTER_CHECK") else {
        return;
    };
    if what == "journal" {
        let moved = fs::read(&paths.journal)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|mut j| {
                let at = j["committed_len"].as_u64()?;
                j["committed_len"] = at.saturating_sub(1).into();
                serde_json::to_vec(&j).ok()
            });
        if let Some(bytes) = moved {
            let _ = fs::write(&paths.journal, bytes);
        }
        return;
    }
    let Ok(at) = what.parse::<u64>() else {
        return;
    };
    let mut b = [0u8; 1];
    if crate::platform::read_exact_at(file, &mut b, at).is_ok() {
        b[0] ^= 0xff;
        let _ = crate::platform::write_all_at(file, &b, at);
    }
}

/// Drops the progress of an extraction of an archive handed over open
/// that can't be handed over again: its document was deleted, or the grant
/// to it is gone. The files already extracted stay. A batch the run never
/// committed may have left files half written, which nothing can tell
/// without the archive; with the archive, [`crate::restore::restore_held`]
/// clears them and gives back what is left of it.
pub fn discard_held(paths: &Paths) -> Result<Discarded> {
    if paths.identity.is_none() {
        bail!(
            "only the progress of an archive handed over open is discarded this way. Nothing \
             was modified"
        );
    }
    let _run = paths.lock_run()?;
    crate::restore::discard_held(paths)
}

/// What [`discard_held`] left behind.
#[derive(Debug, Default)]
pub struct Discarded {
    /// Files the extraction replaced that stay in the replaced files
    /// folder, since a file extracted holds their path.
    pub set_aside: usize,
    /// Copies extracted at the paths of files the person chose to keep,
    /// renamed so that those files could go back.
    pub beside: Vec<crate::replace::Beside>,
    /// Where the list of damaged entries was left in the output folder, if
    /// there were any and it could be written.
    pub damaged_list: Option<PathBuf>,
}

/// Whether a run by path could take any of `paths` for its own progress
/// files: they are the ones next to `name`, or named like such files.
fn held_paths_look_like_a_path_run(name: &Path, paths: &Paths) -> bool {
    let by_path = Paths::for_archive(name);
    let mine: Vec<&PathBuf> = [&paths.journal, &paths.tail, &paths.folders]
        .into_iter()
        .chain(&paths.state)
        .chain(&paths.stub)
        .collect();
    let theirs: Vec<&PathBuf> = [&by_path.journal, &by_path.tail, &by_path.folders]
        .into_iter()
        .chain(&by_path.state)
        .chain(&by_path.stub)
        .collect();
    mine.iter().any(|p| {
        let named_like = p.file_name().is_some_and(|n| {
            let n = n.to_string_lossy().to_lowercase();
            [
                ".hatchzip",
                ".hatchzip-tail",
                ".hatchzip-folders",
                ".hatchzip-state-0",
                ".hatchzip-state-1",
            ]
            .iter()
            .any(|s| n.ends_with(s))
        });
        named_like || theirs.iter().any(|t| fsutil::same_path(p, t))
    })
}

/// [`open`] for `pack --restore`, the only caller that goes on with an
/// extraction into a folder in use; see [`Journal::shared`]. `password` is
/// that of a pack that encrypted its files.
pub(crate) fn open_shared(
    primary: &Path,
    paths: &Paths,
    output: Output,
    password: Option<&str>,
    reads: &Arc<Reads>,
) -> Result<State> {
    open_any(
        primary,
        paths,
        output,
        None,
        true,
        password,
        OpenOptions::default(),
        Volumes::default(),
        reads,
        true,
    )
}

/// `options.names` is how a ZIP's names that are not UTF-8 are read in a
/// fresh run, detected when `None`; `options.rename_trailing` replaces
/// trailing spaces and dots with `_`. A half-extracted archive goes on with
/// what its journal records.
#[allow(clippy::too_many_arguments)]
fn open_any(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<&str>,
    options: OpenOptions,
    volumes: Volumes,
    reads: &Arc<Reads>,
    shared: bool,
) -> Result<State> {
    // A held run's progress goes on only with the file it is handed:
    // nothing here would check that file, or know not to open it by name.
    if paths.identity.is_some() {
        bail!(
            "{} has the progress of an archive handed over open, which only goes on with the \
             file it is handed again. Nothing was modified",
            paths.journal.display()
        );
    }
    let resuming = paths.exists();
    if let Some(watch) = &reads.watch
        && resuming != watch.resume
    {
        return Err(storage::DownloadChanged.into());
    }
    if resuming {
        let (mut journal, tail) = Journal::load(paths)?;
        if let Some(watch) = &reads.watch {
            if !journal.keep
                || journal.watch_id.as_ref() != Some(&watch.id)
                || journal.restoring.is_some()
                || journal.parts.len() != watch.parts.len()
            {
                return Err(storage::DownloadChanged.into());
            }
            for (path, _) in &journal.parts {
                if !watch.has_part(path) {
                    return Err(storage::DownloadChanged.into());
                }
                watch.check_path(path)?;
            }
        }
        // Only the front end that started it deletes the archive, so only it
        // can go on with the run or finish it. Anything else would report a
        // finished extraction with the archive and its progress files left.
        if journal.leave_archive && !deletes_archives() {
            bail!(
                "{} is being extracted by the app that started it, which deletes the archive \
                 itself. Continue or finish the extraction in that app. Nothing was modified",
                primary.display()
            );
        }
        // Its rules are pack's: an extraction resumed by anything else
        // would not know to keep what it finds in the folder.
        if writable && journal.shared && !shared {
            bail!(
                "{} is being put back into {} by `hatchzip pack --restore`. Run `hatchzip pack \
                 --restore {}` to complete it. Nothing was modified",
                primary.display(),
                journal.output.display(),
                primary.display()
            );
        }
        // With every entry out, or the archive gone, this is no resume: it
        // only finishes, and a lost list costs the folders' permissions and
        // times, which the finish warns about.
        if writable && !journal.done && journal.active_parts()[0].0.exists() {
            journal.check_folders(paths)?;
        }
        // Only a writable open deletes or writes anything in the folder.
        if writable || output != Output::Default {
            check_output(&journal, primary, &output)?;
        }
        if writable {
            check_recorded_case(&journal)?;
            check_output_still_there(&journal)?;
        }
        // Refused before restore recovery, orphan finish, or pending
        // truncation, so passing `--rename-trailing` against a run that began
        // without it leaves the archive and journal untouched and never
        // succeeds silently even when remaining entries need no rename.
        if options.rename_trailing && !journal.rename_trailing {
            bail!(
                "the extraction of {} began without renaming trailing spaces or dots. Run it \
                 again without --rename-trailing to continue it, or run restore first. Nothing \
                 was modified",
                primary.display()
            );
        }
        journal.check_merge_input()?;
        if journal.restoring.is_some() {
            if !writable {
                bail!(
                    "a restore of this archive was interrupted. Run restore again to complete \
                     it, or run extract to resume the extraction"
                );
            }
            crate::restore::recover(&mut journal, paths)?;
        }
        if !journal.active_parts()[0].0.exists() {
            check_first_part_gone(&journal)?;
            if journal.keep {
                // Only the person could have removed an archive this run
                // promised to keep, and the rest of it is still to extract.
                bail!(
                    "{} was moved or deleted during an extraction that keeps it. Put it back \
                     to resume, or delete {} to discard the progress",
                    journal.active_parts()[0].0.display(),
                    paths.journal.display()
                );
            }
            // The first part is only ever shortened, and deleted with the
            // rest once everything is out, so a run that never journaled
            // its last commit did not delete it: the person took it, and
            // the entries still in it can be extracted once it is back.
            // Finishing here instead would delete the saved index those
            // entries need and call the extraction complete.
            if !journal.done {
                bail!(
                    "{} was moved or deleted before the extraction finished. Put it back to \
                     resume, or delete {} to discard the progress",
                    journal.active_parts()[0].0.display(),
                    paths.journal.display()
                );
            }
            return Ok(State::Orphan(journal));
        }
        // The final commit was journaled: every unit is extracted, and only
        // the archive's removal and the links are left. Nothing is read from
        // it again; a compressed stream's start was punched away by then.
        if journal.done {
            return Ok(State::Orphan(journal));
        }
        if let Some(given) = only {
            check_same_selection(&journal, given)?;
        }
        let job = Job::resume(&journal, tail, writable, password, reads.clone())?;
        if let Some(given) = options.names {
            check_same_names(&job, given)?;
        }
        check_no_links_on_the_way(&job, &journal.output)?;
        return Ok(State::Resume(job, journal));
    }
    if volumes.given.is_empty() {
        let job = Job::open_with(
            primary,
            writable,
            password,
            options.names,
            options.rename_trailing,
            reads.clone(),
        )?;
        return open_fresh(job, paths, output, only, writable);
    }
    // Only a run whose journal is next to the first volume is recorded,
    // and a run on selected volumes that can't be recorded never resumes.
    if !paths.beside_archive() {
        bail!(
            "the progress files of an archive whose parts are in several folders must be next \
             to its first part. Nothing was modified"
        );
    }
    let job = Job::open_selected_volumes(
        primary,
        volumes.given,
        writable,
        volumes.keep,
        password,
        options.names,
        options.rename_trailing,
        reads.clone(),
    )?;
    open_fresh(job, paths, output, only, writable)
}

/// Refuses an encoding for names other than the one the extraction `job`
/// resumes reads them as: the entries extracted so far have their names,
/// and the rest must come out the same way. An archive whose names are all
/// UTF-8 reads none, and then what is given changes nothing.
fn check_same_names(job: &Job, given: NameEncoding) -> Result<()> {
    match job.name_encoding() {
        Some(used) if used != given => bail!(
            "the extraction of {} began reading its names as {used}. Run it again without \
             --name-encoding, or with --name-encoding {}, to continue it. Nothing was modified",
            job.storage.primary().display(),
            used.name()
        ),
        _ => Ok(()),
    }
}

/// Previews a paused extraction of a split set at the locations picked for
/// its missing volumes. The new paths are recorded only once the remaining
/// archive opens successfully. Other runs use the ordinary preview.
pub fn preview_relocated_volumes(
    paths: &Paths,
    selected: &[PathBuf],
    password: &mut Option<String>,
    reads: &Arc<Reads>,
    ask: impl FnMut(bool) -> Option<String>,
) -> Result<Option<State>> {
    let (journal, _) = Journal::load(paths)?;
    if !journal.can_locate_volumes() {
        return Ok(None);
    }
    with_password(password, ask, |password| {
        // A writable run holds the first volume while it updates the
        // archive. Take the same lock before changing its recorded paths.
        let _archive = crate::platform::open_exclusive(&paths.archive)
            .with_context(|| format!("opening {}", paths.archive.display()))?;
        let (mut journal, tail) = Journal::load(paths)?;
        if !journal.can_locate_volumes() {
            return Ok(None);
        }
        let mut locations = journal.active_parts().to_vec();
        let end = if journal.keep {
            locations.iter().map(|(_, len)| len).sum()
        } else {
            journal.committed_len
        };
        let mut needed = end.saturating_sub(locations[0].1);
        let mut changed = false;
        for (path, len) in &mut locations[1..] {
            if needed == 0 {
                break;
            }
            needed = needed.saturating_sub(*len);
            // Matched as the window and the engine match a picked part.
            if let Some(picked) = selected.iter().find(|p| {
                path.file_name()
                    .is_some_and(|name| crate::fsutil::same_name(p, name))
            }) && picked != path
                && !path
                    .try_exists()
                    .with_context(|| format!("checking {}", path.display()))?
            {
                // Under the set's own spelling: a pick in another case was
                // taken only in a folder that ignores case, where it is the
                // same file, and the record of the run keeps names as the set
                // has them.
                let canonical = match path.file_name() {
                    Some(name) => picked.with_file_name(name),
                    None => picked.clone(),
                };
                let replacement = std::path::absolute(&canonical)
                    .with_context(|| format!("resolving {}", picked.display()))?;
                crate::platform::open_read_no_follow(&replacement).with_context(|| {
                    format!("opening the picked volume {}", replacement.display())
                })?;
                *path = replacement;
                changed = true;
            }
        }
        if !changed {
            return Ok(None);
        }
        journal.volume_locations = locations;
        let job = Job::resume(&journal, tail, false, password, reads.clone())?;
        job.check_password()?;
        check_no_links_on_the_way(&job, &journal.output)?;
        check_own_files(&job, &journal.output)?;
        crate::chosen::remember_volume_replacements(
            &paths.archive,
            &journal.output,
            &journal.parts,
            &journal.volume_locations,
        )?;
        Ok(Some(State::Resume(job, journal)))
    })
}

/// How to open a split set with explicitly selected volumes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VolumeOpenMode {
    /// Read-only, with a plan for each mode the filesystem can support.
    Preview,
    Keep,
    InPlace,
}

/// Opens a fresh extraction of selected volumes. The files remain
/// intact. Reopen the first volume through [`open`] to resume a saved run.
pub fn open_kept_volumes(
    paths: &Paths,
    selected: &[PathBuf],
    output: Output,
    only: Option<&[PathBuf]>,
    password: Option<&str>,
    reads: &Arc<Reads>,
) -> Result<State> {
    open_selected_volumes(
        paths,
        selected,
        output,
        only,
        VolumeOpenMode::Keep,
        password,
        None,
        reads,
    )
}

/// Opens a fresh in-place extraction of a split set with explicitly located
/// volumes. Resume a started run from its first volume with [`open`].
pub fn open_in_place_volumes(
    paths: &Paths,
    selected: &[PathBuf],
    output: Output,
    password: Option<&str>,
    reads: &Arc<Reads>,
) -> Result<State> {
    let state = open_selected_volumes(
        paths,
        selected,
        output,
        None,
        VolumeOpenMode::InPlace,
        password,
        None,
        reads,
    )?;
    if let State::Fresh(job, _) = &state {
        job.check_password()?;
    }
    Ok(state)
}

/// Opens or previews a fresh extraction of selected volumes, asking
/// for a password as needed. Reopen the first volume through [`open`] to resume.
/// `names` is how a ZIP's names that are not UTF-8 are read, detected when
/// `None`.
#[allow(clippy::too_many_arguments)]
pub fn open_selected_volumes_encrypted(
    paths: &Paths,
    selected: &[PathBuf],
    output: Output,
    only: Option<&[PathBuf]>,
    mode: VolumeOpenMode,
    password: &mut Option<String>,
    names: Option<NameEncoding>,
    reads: &Arc<Reads>,
    ask: impl FnMut(bool) -> Option<String>,
) -> Result<State> {
    with_password(password, ask, |password| {
        let state = open_selected_volumes(
            paths,
            selected,
            output.clone(),
            only,
            mode,
            password,
            names,
            reads,
        )?;
        if let State::Fresh(job, _) = &state {
            job.check_password()?;
        }
        Ok(state)
    })
}

#[allow(clippy::too_many_arguments)]
fn open_selected_volumes(
    paths: &Paths,
    selected: &[PathBuf],
    output: Output,
    only: Option<&[PathBuf]>,
    mode: VolumeOpenMode,
    password: Option<&str>,
    names: Option<NameEncoding>,
    reads: &Arc<Reads>,
) -> Result<State> {
    let writable = mode != VolumeOpenMode::Preview;
    if selected.is_empty() {
        return open(
            &paths.archive,
            paths,
            output,
            only,
            writable,
            password,
            reads,
        );
    }
    if paths.exists() {
        bail!("Open the first part to continue its existing extraction");
    }
    if !paths.beside_archive() {
        bail!("The progress files for this split archive must be next to its first part");
    }
    let job = Job::open_selected_volumes(
        &paths.archive,
        selected,
        writable,
        mode == VolumeOpenMode::Keep,
        password,
        names,
        false,
        reads.clone(),
    )?;
    if mode == VolumeOpenMode::InPlace {
        if only.is_some() {
            bail!("Only some entries were selected. Keep the archive to extract them");
        }
        if let Some(why) = job.in_place_refusal() {
            bail!("{why}. It can be extracted while keeping the archive");
        }
    }
    open_fresh(job, paths, output, only, writable)
}

fn open_fresh(
    mut job: Job,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
) -> Result<State> {
    if writable && job.format_name == crate::archive::SPLIT_ZIP {
        paths.check_stub()?;
    }
    if let Some(given) = only {
        job.select(given)?;
    }
    let output = match output {
        Output::Named(o) => std::path::absolute(o)?,
        // A folder worked out from the archive's name, like the default
        // one, may be a link the archive's supplier put there.
        Output::Computed(o) => {
            let output = std::path::absolute(o)?;
            refuse_linked_default(&output)?;
            output
        }
        Output::Default => {
            let output = default_output_for(job.storage.primary(), job.format_name);
            if !crate::archive::extracts_one_file(job.format_name) {
                refuse_linked_default(&output)?;
            }
            output
        }
    };
    check_path_lengths(&job.units, &output)?;
    if writable {
        check_no_links_on_the_way(&job, &output)?;
        check_collisions(&job, &output)?;
        job.check_case(&output)?;
    }
    Ok(State::Fresh(job, output))
}

/// With the first part of a split archive gone, a run that never journaled
/// its last commit has not deleted it: the first part is only ever shortened,
/// and deleted with the rest once everything is out. So when a later part
/// that still holds entries to extract is there, the first one was moved,
/// and finishing the run as one whose archive is gone would delete the
/// journal and the saved index the rest of the archive needs.
pub(crate) fn check_first_part_gone(journal: &Journal) -> Result<()> {
    if journal.done || journal.keep {
        return Ok(());
    }
    if journal.selected_volumes() {
        bail!(
            "{} is missing and the extraction has work left. Put the first volume back to resume. Nothing was modified",
            journal.active_parts()[0].0.display()
        );
    }
    let mut start = 0u64;
    for (i, (part, len)) in journal.parts.iter().enumerate() {
        if i > 0 && start < journal.committed_len && part.exists() {
            bail!(
                "{} was moved or deleted during the extraction, but {} and the rest of the \
                 archive still need it. Put it back to resume. Nothing was modified",
                journal.active_parts()[0].0.display(),
                part.display()
            );
        }
        start = start.saturating_add(*len);
    }
    Ok(())
}

/// A resume goes on with what its journal records. Asking for entries now is
/// fine when they are all part of that selection, and refused otherwise,
/// before the archive is opened for writing.
fn check_same_selection(journal: &Journal, given: &[PathBuf]) -> Result<()> {
    let Some(recorded) = &journal.only else {
        bail!(
            "this archive is partially extracted with every entry selected. Resume it without \
             choosing entries, or run restore first. Nothing was modified"
        );
    };
    for g in given {
        let p = crate::engine::selection_path(g)?;
        // A path inside a recorded folder is part of the selection too.
        if !crate::engine::picks(recorded, &p) {
            bail!(
                "this archive is partially extracted with other entries selected, and '{}' is \
                 not one of them. Resume it without choosing entries to finish those, or run \
                 restore first. Nothing was modified",
                p.display()
            );
        }
    }
    Ok(())
}

/// The journal lies next to the archive, where anyone who supplied the
/// archive could have put one, so it is used only for an extraction this
/// computer recorded starting into that folder (see [`crate::chosen`]). A
/// resume deletes what it finds at the paths of the entries left and cuts
/// the archive to what the journal says, so a planted journal could
/// otherwise destroy the archive and replace the person's own files in the
/// folder it names. A folder given now must also be the journal's, and one
/// HatchZip worked out ([`Output::Computed`]) vouches for nothing: a
/// planted journal can name it as easily as the app does. Without the
/// record the journal is never followed, whatever its format says: a
/// planted one can claim to come from a release that kept no record.
pub fn check_output(journal: &Journal, primary: &Path, given: &Output) -> Result<()> {
    let one_file = crate::archive::extracts_one_file(&journal.format);
    let default = default_output_for(primary, &journal.format);
    let in_default = fsutil::same_path(&default, &journal.output);
    if let Some(o) = given.path()
        && !fsutil::same_path(&std::path::absolute(o)?, &journal.output)
    {
        bail!(
            "this archive is already partially extracted to {}. Complete or restore that \
             extraction first",
            journal.output.display()
        );
    }
    if let Output::Computed(path) = given {
        refuse_linked_default(path)?;
    }
    let named = matches!(given, Output::Named(_));
    let chosen = if journal.selected_volumes() {
        journal.chosen_volumes(primary)
    } else {
        crate::chosen::chose(primary, &journal.output)
    };
    if chosen {
        // A folder the person names is theirs to choose, link or not, and
        // so is the folder the archive itself is in.
        if in_default && !named && !one_file {
            refuse_linked_default(&default)?;
        }
        return Ok(());
    }
    let paths = Paths::for_archive(primary);
    bail!(
        "{} has progress files next to it for an extraction to {}, but HatchZip on this computer \
         has no record of starting it, so they were not used. If you did not start this \
         extraction, delete {}. Nothing was modified",
        primary.display(),
        journal.output.display(),
        journal.side_files(&paths)
    )
}

/// A link at the default output folder, next to the archive, would send the
/// extraction wherever it points. A folder the person names is theirs to
/// choose.
pub(crate) fn refuse_linked_default(output: &Path) -> Result<()> {
    if fs::symlink_metadata(output).is_ok_and(|m| m.is_symlink()) {
        return Err(Refused(format!(
            "{} is a link, so files extracted there would land somewhere else. Remove the link, \
             or choose the destination folder. Nothing was modified",
            output.display()
        ))
        .into());
    }
    Ok(())
}

/// The archive is fine, but extracting it to the folder asked for is
/// refused: a link in the way, or a path longer than the system allows.
/// Front ends that only show an archive look for this to say so rather than
/// call the archive damaged.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// A resume deletes and writes the files of the entries left, and its own
/// links are only made once every entry is done. A link on the way to one of
/// those files was put there by someone else, and following it would leave
/// the output folder.
pub(crate) fn check_no_links_on_the_way(job: &Job, out: &Path) -> Result<()> {
    no_links_on_the_way(&job.units, out)
}

pub(crate) fn no_links_on_the_way(units: &[Unit], out: &Path) -> Result<()> {
    let mut checked = std::collections::HashSet::new();
    for item in units.iter().flat_map(|u| &u.items) {
        for parent in item
            .path
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
        {
            if !checked.insert(parent.to_path_buf()) {
                break;
            }
            if fs::symlink_metadata(out.join(parent)).is_ok_and(|m| m.is_symlink()) {
                return Err(Refused(format!(
                    "{} is a link, and '{}' would be extracted through it. Nothing was modified",
                    one_line(out.join(parent)),
                    one_line(&item.path)
                ))
                .into());
            }
        }
    }
    Ok(())
}

/// A path the system can't create would only fail halfway through a run,
/// after part of the archive is gone; macOS stops at 1024 bytes.
pub(crate) fn check_path_lengths(units: &[Unit], out: &Path) -> Result<()> {
    for item in units.iter().flat_map(|u| &u.items) {
        if crate::platform::path_len(&out.join(&item.path)) > crate::platform::MAX_PATH_LEN {
            return Err(Refused(format!(
                "'{}' cannot be created in {}: the full path would be longer than this system \
                 allows. The archive was not modified. Extract to a folder with a shorter path",
                one_line(&item.path),
                out.display()
            ))
            .into());
        }
    }
    Ok(())
}

/// Opens an archive that may be encrypted. `ask` is called whenever a
/// password is needed or the last one was wrong, and returns `None` to give
/// up. Archives with a password are proven with [`Job::check_password`]
/// before this returns, so nothing is deleted on a wrong guess. Returns the
/// state and the password that worked.
#[allow(clippy::too_many_arguments)]
pub fn open_encrypted(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<String>,
    reads: &Arc<Reads>,
    ask: impl FnMut(bool) -> Option<String>,
) -> Result<(State, Option<String>)> {
    open_encrypted_noting(
        primary,
        paths,
        output,
        only,
        writable,
        password,
        None,
        Volumes::default(),
        reads,
        ask,
        |_, _| {},
    )
}

/// The volumes of a split set given one by one, for a set whose volumes are
/// not all next to its first one: each stands for the volume whose name it
/// has, and the volumes not given are looked for by name next to the first
/// one and next to each one given. A volume found nowhere is refused as a
/// [`crate::archive::MissingVolume`] before anything is touched.
///
/// Only a fresh extraction uses them. One already under way goes on with
/// the volumes its journal recorded, wherever they were.
#[derive(Clone, Copy, Default)]
pub struct Volumes<'a> {
    pub given: &'a [PathBuf],
    /// Whether the archive is kept. Volumes freed in place are identified
    /// first, so that a file put in a volume's place is never cut.
    pub keep: bool,
}

/// The password in the first line of the file at `path`, without its line
/// ending or a byte order mark, which Windows editors and PowerShell write
/// and no one types. A file that starts with a UTF-16 one is read as UTF-16,
/// any other as UTF-8. A file every user of the computer may read is refused
/// on Linux and macOS, as is an empty first line.
pub fn password_from_file(path: &Path) -> Result<String> {
    use std::io::{BufRead, BufReader, Read};
    // Longer than any password, and keeps a wrong path to a huge file
    // from being read whole.
    const MAX: u64 = 64 << 10;
    let file = fs::File::open(path).with_context(|| format!("cannot open '{}'", path.display()))?;
    // The open file's own metadata, so the file checked is the one read.
    let meta = file
        .metadata()
        .with_context(|| format!("cannot read '{}'", path.display()))?;
    if !meta.is_file() {
        bail!("'{}' is not a file", path.display());
    }
    if crate::platform::others_can_read(&meta) {
        bail!(
            "'{}' can be read by every user of this computer, so it does not keep a password \
             secret. Run `chmod 600 '{}'` and try again",
            path.display(),
            path.display()
        );
    }
    let unreadable = || format!("cannot read '{}' as text", path.display());
    let mut reader = BufReader::new(file.take(MAX));
    let start = reader.fill_buf().with_context(unreadable)?;
    let utf16 = matches!(start, [0xff, 0xfe, ..] | [0xfe, 0xff, ..]);
    let mut bytes = Vec::new();
    // A UTF-16 line ends in two bytes, so it is split after decoding.
    if utf16 {
        reader.read_to_end(&mut bytes)
    } else {
        reader.read_until(b'\n', &mut bytes)
    }
    .with_context(unreadable)?;
    let read = bytes.len() as u64;
    let text = if utf16 {
        fsutil::text_of(&bytes)
    } else {
        String::from_utf8(bytes).with_context(unreadable)?
    };
    let line = text.split_inclusive('\n').next().unwrap_or_default();
    if !line.ends_with('\n') && read >= MAX {
        bail!(
            "the first line of '{}' is too long to be a password",
            path.display()
        );
    }
    let password = line.trim_end_matches('\n').trim_end_matches('\r');
    let password = password.strip_prefix('\u{feff}').unwrap_or(password);
    if password.is_empty() {
        bail!("the first line of '{}' is empty", path.display());
    }
    Ok(password.to_string())
}

/// [`open_encrypted`], calling `slow` with a file and its size before a
/// password check that decodes all of it (see [`Job::slow_password_check`]),
/// so a front end can say it may take a while. `names` is how a ZIP's names
/// that are not UTF-8 are read, detected when `None`; see [`NameEncoding`].
#[allow(clippy::too_many_arguments)]
pub fn open_encrypted_noting(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    password: Option<String>,
    names: Option<NameEncoding>,
    volumes: Volumes,
    reads: &Arc<Reads>,
    ask: impl FnMut(bool) -> Option<String>,
    slow: impl FnMut(&Path, u64),
) -> Result<(State, Option<String>)> {
    open_encrypted_with(
        primary,
        paths,
        output,
        only,
        writable,
        password,
        OpenOptions {
            names,
            rename_trailing: false,
        },
        volumes,
        reads,
        ask,
        slow,
    )
}

/// [`open_encrypted_noting`] with explicit [`OpenOptions`].
#[allow(clippy::too_many_arguments)]
pub fn open_encrypted_with(
    primary: &Path,
    paths: &Paths,
    output: Output,
    only: Option<&[PathBuf]>,
    writable: bool,
    mut password: Option<String>,
    options: OpenOptions,
    volumes: Volumes,
    reads: &Arc<Reads>,
    mut ask: impl FnMut(bool) -> Option<String>,
    mut slow: impl FnMut(&Path, u64),
) -> Result<(State, Option<String>)> {
    let mut wrong = false;
    loop {
        let attempt = open_any(
            primary,
            paths,
            output.clone(),
            only,
            writable,
            password.as_deref(),
            options,
            volumes,
            reads,
            false,
        );
        let failure = match attempt {
            Ok(State::Orphan(j)) => return Ok((State::Orphan(j), password)),
            Ok(state) => {
                let job = match &state {
                    State::Fresh(job, _) | State::Resume(job, _) => job,
                    State::Orphan(_) => unreachable!(),
                };
                if !job.encrypted() {
                    return Ok((state, password));
                }
                if password.is_some()
                    && let Some((file, size)) = job.slow_password_check()
                {
                    slow(file, size);
                }
                match job.check_password() {
                    Ok(()) => return Ok((state, password)),
                    Err(e) => e,
                }
            }
            Err(e) => e,
        };
        if failure.is::<crate::archive::WrongPassword>() {
            wrong = true;
        } else if !failure.is::<crate::archive::PasswordNeeded>() {
            return Err(failure);
        }
        // Drop the open archive before asking, so nothing stays locked while
        // a person types.
        match ask(wrong) {
            Some(p) => password = Some(p),
            None => return Err(failure),
        }
    }
}

/// Refuses what no extraction into `out` can get past: a folder where the
/// archive has a file, which is never deleted or replaced, a file where it
/// needs a folder, which would only fail halfway, and anything at the name a
/// file is first written under. That last one would be in the way of the
/// file, or would be deleted as the run's own by a resume.
fn check_collisions(job: &Job, out: &Path) -> Result<()> {
    if !out.exists() {
        return Ok(());
    }
    check_own_files(job, out)?;
    let mut checked = std::collections::HashSet::new();
    for item in job.units.iter().flat_map(|u| &u.items) {
        let dest = out.join(&item.path);
        let part = crate::engine::part_path(&dest);
        if item.kind != crate::archive::Kind::Dir && fs::symlink_metadata(&part).is_ok() {
            bail!(
                "{} already exists. HatchZip may write '{}' under that name while extracting and \
                 does not replace a file it did not create. Move it or choose another destination. \
                 Nothing was modified",
                one_line(&part),
                one_line(&item.path)
            );
        }
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            let dir = item.kind == crate::archive::Kind::Dir;
            if dir && !meta.is_dir() {
                bail!(
                    "{} is a file, but the archive requires a folder at that location",
                    dest.display()
                );
            }
            if !dir && meta.is_dir() {
                bail!(
                    "{} is a folder, but the archive has a file at that location. Move the \
                     folder or choose another destination",
                    dest.display()
                );
            }
        }
        for parent in item
            .path
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
        {
            if !checked.insert(parent.to_path_buf()) {
                break;
            }
            if let Ok(meta) = fs::symlink_metadata(out.join(parent))
                && !meta.is_dir()
            {
                bail!(
                    "{} is a file, but the archive requires a folder at that location",
                    out.join(parent).display()
                );
            }
        }
    }
    Ok(())
}

/// Refuses an entry that would land on one of the archive's own files: a
/// volume, or a progress file next to the first volume (`<archive>.hatchzip`,
/// `<archive>.hatchzip-tail` and any later one). Written over, a volume would
/// be lost before it was read, and a progress file would be trusted by the
/// next resume as HatchZip's own. That can only happen when the archive's
/// folder is inside the output folder. Names are compared ignoring case, as
/// a case-insensitive filesystem would.
fn check_own_files(job: &Job, out: &Path) -> Result<()> {
    // An archive handed over open has a name, not a folder: nothing is
    // looked up by it, and the run neither deletes nor rewrites it by name.
    if job.storage.is_held() {
        return Ok(());
    }
    let text = |p: &Path| p.to_string_lossy().to_lowercase();
    let folder = |p: &Path| {
        let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
        fs::canonicalize(dir.unwrap_or(Path::new(".")))
            .ok()
            .map(|d| text(&d))
    };
    let lower = |p: &Path| p.file_name().map(|n| text(Path::new(n)));
    let Ok(out) = fs::canonicalize(out) else {
        return Ok(());
    };
    let primary = job.storage.primary();
    let own_folder = folder(primary);
    let side = lower(primary).map(|n| format!("{n}.hatchzip"));
    let volumes: Vec<_> = job
        .storage
        .parts()
        .iter()
        .map(|p| (folder(&p.path), lower(&p.path)))
        .collect();
    for item in job.units.iter().flat_map(|u| &u.items) {
        let dest = out.join(&item.path);
        let dir = dest.parent().map(text);
        let name = lower(&dest);
        let (Some(dir), Some(name)) = (dir, name) else {
            continue;
        };
        let volume = volumes
            .iter()
            .any(|(d, n)| d.as_ref() == Some(&dir) && n.as_ref() == Some(&name));
        let progress = own_folder.as_ref() == Some(&dir)
            && side.as_ref().is_some_and(|s| name.starts_with(s.as_str()));
        if volume || progress {
            bail!(
                "'{}' would be extracted onto {}, one of the archive's own files. Choose another \
                 destination. Nothing was modified",
                one_line(&item.path),
                crate::platform::shown_path(&dest)
            );
        }
    }
    Ok(())
}

/// The files and links already in `out` at paths the archive extracts to,
/// relative to `out`. A fresh extraction may only replace them when asked
/// to; see [`begin`]. When there are any, what would keep them from being
/// replaced is refused here, before a front end asks.
pub fn existing(job: &Job, out: &Path) -> Result<Vec<PathBuf>> {
    let found = crate::replace::found(job, out);
    if !found.is_empty() {
        crate::replace::check(job, out, &found)?;
    }
    Ok(found)
}

/// Existing paths that cannot be proved to hold the same regular file.
/// Compare the decoded bytes before allowing a merge without --keep-both.
pub fn differing(job: &Job, out: &Path, found: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut files: HashSet<_> = found.iter().cloned().collect();
    for item in job.units.iter().flat_map(|u| &u.items) {
        if files.contains(&item.path)
            && (item.kind != crate::archive::Kind::File
                || !fs::symlink_metadata(out.join(&item.path))
                    .is_ok_and(|m| m.is_file() && m.len() == item.size))
        {
            files.remove(&item.path);
        }
    }
    let same = job.compare_existing(out, &files)?;
    Ok(found
        .iter()
        .filter(|p| !same.contains_key(*p))
        .cloned()
        .collect())
}

/// Whether everything in the archive sits under one name at its top, one
/// folder or a single file. "Extract here" puts such an archive next to
/// itself; anything else would scatter loose files, so it gets a folder.
pub fn single_root(job: &Job) -> bool {
    let mut roots = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .filter_map(|i| i.path.components().next());
    let Some(first) = roots.next() else {
        return false;
    };
    roots.all(|r| r == first)
}

/// Moves a fresh extraction opened writable by [`open`] to another folder,
/// checking it as [`open`] checks the one it was given.
pub fn retarget(job: &Job, out: &Path) -> Result<PathBuf> {
    let out = std::path::absolute(out)?;
    check_path_lengths(&job.units, &out)?;
    check_no_links_on_the_way(job, &out)?;
    check_collisions(job, &out)?;
    job.check_case(&out)?;
    Ok(out)
}

/// Where an archive of `format` at `primary` is extracted when nobody says:
/// [`default_output`], except that one compressed file (`game.img.xz`) is
/// written next to its archive, as `xz -d` writes it. A folder holding one
/// file named almost like the folder would add nothing but a step. The
/// file's own name is checked like any entry's: one already there is
/// refused, or skipped, replaced or kept beside as asked.
pub fn default_output_for(primary: &Path, format: &str) -> PathBuf {
    if crate::archive::extracts_one_file(format) {
        return match primary.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
    }
    default_output(primary)
}

/// [`default_output_for`] with the format read from the file's signature,
/// for a front end that names the folder before the archive is opened.
pub fn default_output_detected(primary: &Path) -> PathBuf {
    default_output_for(primary, crate::archive::detect(primary).unwrap_or_default())
}

/// `game.zip`, `game.7z.001`, `game.tar.gz`, `game.part1.rar` and `game.z01`
/// all extract into `game`, next to them.
pub fn default_output(primary: &Path) -> PathBuf {
    let file_name = primary
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut name = file_name.clone();
    if let Some((stem, digits)) = name.rsplit_once('.')
        && digits.len() >= 3
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        name = stem.to_string();
    }
    // `game.z01` is the first segment of the split ZIP `game.zip`.
    if let Some((stem, ext)) = name.rsplit_once('.')
        && ext.len() >= 3
        && ext.as_bytes()[0].eq_ignore_ascii_case(&b'z')
        && ext.bytes().skip(1).all(|b| b.is_ascii_digit())
    {
        name = stem.to_string();
    }
    let lower = name.to_ascii_lowercase();
    // `game.part2.rar` and `game.part02.rar` are volumes of `game`.
    if let Some(stem) = lower.strip_suffix(".rar")
        && let Some((_, digits)) = stem.rsplit_once(".part")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        name.truncate(stem.len() - digits.len() - ".part".len());
    } else {
        for ext in [
            ".zip", ".7z", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tbz", ".tar.zst", ".tzst",
            ".tar", ".tar.gz", ".tgz", ".taz", ".rar", ".exe", ".deb", ".rpm", ".dmg", ".iso",
        ] {
            if lower.ends_with(ext) && name.len() > ext.len() {
                name.truncate(name.len() - ext.len());
                break;
            }
        }
    }
    // What is left names a folder next to the archive, so it must be an
    // ordinary name. `...zip` would leave `..`, the folder above, and `..zip`
    // would leave `.`, the archive's own folder, where its entries could
    // replace its progress files. Windows drops trailing dots and spaces, so
    // `. .zip` is `.` there too.
    if name == file_name || name.chars().all(|c| c == '.' || c == ' ') {
        name = file_name;
        name.push_str("-extracted");
    }
    primary.with_file_name(name)
}

/// `game.zip`, or `game.7z.001 (+4 more parts)` for a split archive.
pub fn display_name(job: &Job) -> String {
    let parts = job.storage.parts();
    let first = parts[0]
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    match parts.len() {
        1 => first,
        n => format!("{first} (+{} more parts)", n - 1),
    }
}

/// Whether the extraction of a half-extracted archive keeps it, given what
/// the person asked for now. The journal decides: an extraction that keeps
/// the archive goes on keeping it, and one that has already removed part of
/// it can't start keeping it.
pub fn keeps_archive(journal: &Journal, asked: bool) -> Result<bool> {
    if asked && !journal.keep {
        bail!(
            "this archive is partially extracted in place, so part of it is already removed and \
             it cannot be kept. Resume without --keep-archive, or run restore first"
        );
    }
    Ok(journal.keep)
}

/// Whether an extraction fits, in the numbers a person needs to decide.
pub struct SpacePlan {
    /// Usable free space, counting files a crashed run left that will be
    /// deleted before continuing.
    pub free: u64,
    /// Free space the extraction needs at its busiest moment, in the mode
    /// asked for.
    pub needed: u64,
    pub keep_free: u64,
    pub fits: bool,
    /// Free space once finished, if it fits.
    pub free_after: u64,
    /// Archive bytes credited on the destination drive by the end of this run.
    pub freed: u64,
    /// The plan is for an extraction that keeps the archive.
    pub keep_archive: bool,
    /// What an extraction that keeps the archive needs free: every
    /// extracted file, as for any other extractor, plus the saved index.
    pub normal_needs: u64,
    /// What extracting in place needs free. Equal to `needed` unless the
    /// archive is kept.
    pub in_place_needs: u64,
    /// Nothing is extracted yet, so either mode can still be chosen. A
    /// half-extracted archive continues in the mode it started in.
    pub either: bool,
    /// False when the output is on another disk, so freeing the archive
    /// doesn't help it.
    pub reclaims: bool,
    /// The shortfall comes from one solid block that can only be freed once
    /// all of it is out.
    pub solid_block_bound: bool,
    /// The archive is one compressed stream (a `.tar.gz`) on a filesystem
    /// that can't free space inside a file, such as FAT32 or exFAT, so it
    /// stays whole until the extraction completes: `needed` is room for
    /// every extracted file next to it.
    pub archive_kept_whole: bool,
    /// The shortfall comes from one file that gives none of its archive
    /// space back until all of it is out, such as a RAR file running across
    /// every volume. Only when the plan does not fit and nothing else
    /// explains it.
    pub file_bound: Option<FileBound>,
    /// `in_place_needs` is an estimate, not a measure: a one-frame `.tar.zst`
    /// is listed with a decoder that has no restart points inside the frame,
    /// so where a run that frees it can restart is worked out from the
    /// frame's size and window. The run checks the free space again at
    /// every point it takes.
    pub in_place_estimated: bool,
    /// Bytes of the archive a copy or a snapshot shares, which removing the
    /// archive does not free; `in_place_needs` counts them, except those in
    /// `snapshot`. 0 when the system does not tell, or `reclaims` is false.
    pub shared: u64,
    /// The part of `shared` that only snapshots hold which the system
    /// normally deletes by itself when space runs short, as macOS does.
    pub snapshot: u64,
    /// The shortfall comes from `shared`: without it the plan would fit.
    pub shared_bound: bool,
}

/// One file that has to be extracted whole before any of the archive space
/// it occupies is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileBound {
    pub size: u64,
    /// The parts of a split archive it runs across, 1 when unsplit.
    pub parts: usize,
    /// It is everything the archive holds.
    pub whole: bool,
}

impl SpacePlan {
    pub fn shortfall(&self) -> u64 {
        self.needed
            .saturating_add(self.keep_free)
            .saturating_sub(self.free)
    }

    /// Whether an extraction that keeps the archive would fit too.
    pub fn normal_fits(&self) -> bool {
        self.free >= self.normal_needs.saturating_add(self.keep_free)
    }

    pub fn in_place_fits(&self) -> bool {
        self.free >= self.in_place_needs.saturating_add(self.keep_free)
    }

    /// Whether everything that shares the archive's data is a snapshot the
    /// system deletes by itself. A run that then runs short is worth a wait
    /// ([`snapshot_wait`]).
    pub fn snapshot_only(&self) -> bool {
        self.snapshot > 0 && self.snapshot == self.shared
    }
}

/// Refuses a destination that cannot become a folder: a file or a dangling
/// link at its path, or where one of its folders would go. Called before
/// anything is written, so a run cannot leave a journal that only promises a
/// resume that would fail the same way.
pub(crate) fn check_destination(out: &Path, resuming: bool) -> Result<()> {
    let untouched = if resuming {
        ""
    } else {
        ". Nothing was modified"
    };
    // Walk up until something exists. `exists` follows links, so a dangling
    // one looks absent and `create_dir_all` would fail on it later; metadata
    // that is not a folder stops the run here instead.
    let mut path = out.to_path_buf();
    loop {
        match path.symlink_metadata() {
            Ok(meta) => {
                if path.is_dir() {
                    return Ok(());
                }
                let what = if meta.is_file() {
                    "is a file, not a folder"
                } else {
                    "is not a folder"
                };
                if path == out {
                    bail!("the destination {} {what}{untouched}", out.display());
                }
                bail!(
                    "the destination {} cannot be created: {} {what}{untouched}",
                    out.display(),
                    path.display()
                );
            }
            Err(_) => {
                if !path.pop() {
                    return Ok(());
                }
            }
        }
    }
}

/// Free space on the disk holding `out`, for a front end that waits for more.
pub fn free_space(out: &Path) -> Result<u64> {
    fsutil::available_space(out)
}

/// How often free space is looked at while waiting for it.
const WAIT_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a run that stopped short waits, unasked, for space a snapshot
/// held ([`crate::engine::snapshot_may_free`]). On macOS 15 and 26, on nearly
/// full disks, the space was back within 15 seconds of the stop.
pub fn snapshot_wait() -> std::time::Duration {
    // Debug builds let a test run out of it soon.
    std::env::var("HATCHZIP_SNAPSHOT_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|_| cfg!(debug_assertions))
        .map_or(
            std::time::Duration::from_secs(60),
            std::time::Duration::from_millis,
        )
}

/// How much more than at the stop to wait for when the stop did not say how
/// much it was short.
const WAIT_UNKNOWN: u64 = 64 << 20;

/// How [`wait_for_space`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Enough is free: running the extraction again resumes it.
    Freed,
    /// `stop` said to stop. The progress is saved, as after a pause.
    Stopped,
    /// The limit passed first.
    GaveUp,
}

/// After a run stopped for want of space ([`crate::engine::no_room`]),
/// waits until `more` bytes beyond what is free now are free on the disk
/// holding `out`, or 64 MiB when the stop did not say. Every front end that
/// waits goes through here, so they agree on what enough means. `stop` is
/// looked at ten times a second; `missing` hears how much is still missing
/// at the start and at every look at the disk. `limit`, if any, counts from
/// the call, not from the start of the run.
pub fn wait_for_space(
    out: &Path,
    more: Option<u64>,
    limit: Option<std::time::Duration>,
    stop: &dyn Fn() -> bool,
    missing: &mut dyn FnMut(u64),
) -> Result<Waited> {
    use std::time::{Duration, Instant};
    // Debug builds let a test poll fast.
    let poll = std::env::var("HATCHZIP_WAIT_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|_| cfg!(debug_assertions))
        .map_or(WAIT_POLL, Duration::from_millis);
    let mut free = free_space(out)?;
    let want = free.saturating_add(more.unwrap_or(WAIT_UNKNOWN));
    let started = Instant::now();
    loop {
        missing(want.saturating_sub(free));
        let slept = Instant::now();
        while slept.elapsed() < poll {
            if stop() {
                return Ok(Waited::Stopped);
            }
            std::thread::sleep(Duration::from_millis(100).min(poll));
        }
        free = free_space(out)?;
        if free >= want {
            return Ok(Waited::Freed);
        }
        if limit.is_some_and(|l| started.elapsed() >= l) {
            return Ok(Waited::GaveUp);
        }
    }
}

/// The space plan for extracting `job` into `out`, keeping the archive or
/// not. For a half-extracted archive, `keep_archive` must be what its
/// journal says; see [`keeps_archive`].
/// Most file systems take names of up to 255 bytes (UTF-16 units on
/// Windows), and the progress files are the archive's name plus a suffix,
/// written first under that plus `.tmp`. A name with no room for them only
/// failed once the run had started saving them, leaving the saved tail
/// behind, and `check` never saw it.
fn check_archive_name_length(job: &Job, out: &Path) -> Result<()> {
    // An archive handed over open keeps its progress files under short
    // names in a folder of the front end's own.
    if job.storage.is_held() {
        return Ok(());
    }
    let primary = job.storage.primary();
    let Some(name) = primary.file_name() else {
        return Ok(());
    };
    // The folder list is only saved when the run creates folders.
    let longest = if crate::folders::of(&job.units, out).is_empty() {
        ".hatchzip-tail.tmp"
    } else {
        ".hatchzip-folders.tmp"
    };
    let len = crate::platform::path_len(Path::new(name));
    let most = 255 - longest.len();
    // Counted in bytes here and UTF-16 units on Windows, but removing a
    // character removes at least one of either, so "characters" holds on both.
    if len > most {
        bail!(
            "the archive's name is too long: HatchZip needs room for its progress files next \
             to it. Shorten the name by at least {} characters. Nothing was modified",
            len - most
        );
    }
    Ok(())
}

pub fn plan(
    job: &Job,
    out: &Path,
    resuming: bool,
    keep_free: u64,
    keep_archive: bool,
) -> Result<SpacePlan> {
    let selected_volumes = job.storage.selected_volumes();
    let must_keep_selected = job.selected_volumes_require_keep();
    if must_keep_selected && !keep_archive {
        bail!(
            "Volumes selected in separate locations that cannot be identified are kept during \
             extraction"
        );
    }
    if !resuming && let Some(why) = job.extraction_refusal() {
        bail!("{why}. The archive was not modified");
    }
    job.check_case(out)?;
    check_destination(out, resuming)?;
    if !resuming {
        check_archive_name_length(job, out)?;
    }
    let stale: u64 =
        job.uncommitted(out).iter().map(|(_, n)| n).sum::<u64>() + job.past_resume_point(out);
    let free = fsutil::available_space(out)? + stale;
    // Files are counted as the output's disk allocates them.
    let alloc = fsutil::Alloc::of(out);
    // The run's own files, there from start to end and deleted then.
    let side = job.side_files(out, !resuming, alloc);
    // Keeping the archive frees nothing, as if the output were on another
    // disk: the replay counts every file and gives nothing back.
    let (normal_needs, normal_end) = job.space_needed(!resuming, false, alloc);
    let ((in_place_needs, in_place_end), reclaims) = if keep_archive && resuming {
        (
            (normal_needs, normal_end),
            !selected_volumes && job.storage.on_filesystem_of(out),
        )
    } else if selected_volumes {
        job.selected_volumes_space(out, !resuming)
    } else {
        let reclaims = job.storage.on_filesystem_of(out);
        (job.space_needed(!resuming, reclaims, alloc), reclaims)
    };
    let shared = if reclaims {
        job.storage.shared_with_others(out)
    } else {
        Default::default()
    };
    let alone = in_place_needs + side;
    let (in_place_needs, in_place_end) = job.sharing(
        (in_place_needs, in_place_end),
        (normal_needs, normal_end),
        shared.lasting,
    );
    let (normal_needs, in_place_needs) = (normal_needs + side, in_place_needs + side);
    let (needed, end) = if keep_archive {
        (normal_needs, normal_end)
    } else {
        (in_place_needs, in_place_end)
    };
    // Saturating: a reserve of u64::MAX, which a library caller could
    // still pass, means nothing fits rather than everything.
    let fits = free >= needed.saturating_add(keep_free);
    let shared_bound = !fits && !keep_archive && free >= alone.saturating_add(keep_free);
    let solid_block_bound = !fits
        && !keep_archive
        && !shared_bound
        && !job.is_stream()
        // A block that frees its space while it is extracted is not
        // what holds the space.
        && job.units.iter().enumerate().any(|(i, u)| {
            u.items.len() > 1 && u.size() > free && job.streams_solid(i, reclaims).is_none()
        });
    // Only on the disk the archive frees space on: elsewhere nothing is
    // given back, whatever the file.
    let file_bound = (!fits
        && !keep_archive
        && reclaims
        && !selected_volumes
        && !job.is_stream()
        && !shared_bound
        && !solid_block_bound)
        .then(|| job.file_bound(free, reclaims))
        .flatten();
    Ok(SpacePlan {
        free,
        needed,
        keep_free,
        fits,
        free_after: (free as i128 - end).max(0) as u64,
        // Compare final usage, before free_after is clamped on a tight disk.
        freed: (normal_end - end).max(0) as u64,
        keep_archive,
        normal_needs,
        in_place_needs,
        either: !resuming && !must_keep_selected,
        reclaims,
        solid_block_bound,
        archive_kept_whole: !keep_archive && job.kept_whole(reclaims),
        file_bound,
        in_place_estimated: reclaims && job.space_estimated(),
        shared: shared.lasting + shared.snapshot,
        snapshot: shared.snapshot,
        shared_bound,
    })
}

/// Commits to a fresh extraction: saves the archive's tail and writes the
/// journal. From here on the archive may be truncated, unless `keep_archive`
/// is set, in which case nothing ever changes it. Files in the way (see
/// [`existing`]) are refused unless `replace` is given; then the run moves
/// them aside before it extracts anything, and once it is complete deletes
/// them or puts back the ones the choices keep.
pub fn begin(
    job: &Job,
    paths: &Paths,
    output: PathBuf,
    keep_archive: bool,
    replace: Option<&crate::replace::Choices>,
) -> Result<Journal> {
    begin_with(job, paths, output, keep_archive, replace, Start::Normal)
}

/// [`begin`] in place for a front end that deletes the archive itself, as
/// an app holding only a descriptor to it must. The run ends with the
/// archive emptied and the journal saying so ([`Journal::emptied`]); the
/// front end then deletes the file and calls
/// [`crate::engine::finish_emptied`]. A run stopped in between opens as
/// [`State::Orphan`] with `emptied` set, which only that finishes;
/// [`crate::engine::finish_orphaned`] refuses it. Needs
/// [`front_end_deletes_archives`].
pub fn begin_leaving_archive(
    job: &Job,
    paths: &Paths,
    output: PathBuf,
    replace: Option<&crate::replace::Choices>,
) -> Result<Journal> {
    begin_with(job, paths, output, false, replace, Start::Leave)
}

/// [`begin`] for an extraction into a folder its person goes on using, as a
/// pack's restore is. Files in the way are no reason to refuse and are
/// never replaced: [`reconcile`] deals with each one, now and whenever the
/// run goes on. The job must have been told with [`Job::share`].
pub(crate) fn begin_shared(job: &Job, paths: &Paths, output: PathBuf) -> Result<Journal> {
    if !job.shared() {
        bail!("this extraction was not opened for a folder that is in use");
    }
    begin_with(job, paths, output, false, None, Start::Shared)
}

/// Whether nothing is at `rel` in `out` any more, after removing what is
/// there if it is still the file `compared` describes.
pub(crate) fn removed_if_same(
    out: &Path,
    rel: &Path,
    compared: &crate::platform::Identity,
) -> std::io::Result<bool> {
    let name: Vec<_> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    match crate::platform::remove_same(out, &name.join("/"), compared) {
        Ok(removed) => Ok(removed),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

/// What a run in a shared folder does about every file it finds at the
/// path of an entry left to do, before it extracts anything and again each
/// time it goes on. Such a file may be the run's own, written by a batch
/// that was never committed, or the person's: one the pack kept, or one
/// they put there since. Nothing but its bytes can tell, so each is
/// compared with its entry, decoded from the archive:
///
/// - The same bytes, and no other hard link: removed, as pack removes a
///   source the archive holds byte for byte. The entry brings it back.
///   Not when `remove_same` is false, for a folder the run has no record
///   of ever having taken files from: there it is kept as below.
/// - The same bytes and another hard link, or it could not be removed: it
///   stays as it is, moved aside and put back at the end.
/// - Anything else: it is the person's. It is moved aside and put back at
///   the end under its name, with the archive's copy next to it.
///
/// The journal lists a file before it is moved, so nothing is ever in the
/// folder of moved files that the end would not put back. A folder at a
/// file's path cannot be moved aside or written over, so it is refused.
/// Returns how many files are kept next to the archive's copy.
pub(crate) fn reconcile(
    job: &Job,
    journal: &mut Journal,
    paths: &Paths,
    remove_same: bool,
) -> Result<u64> {
    let out = journal.output.clone();
    let count = |j: &Journal| j.replace.as_ref().map_or(0, |r| r.both.len() as u64);
    check_no_links_on_the_way(job, &out)?;
    if let Some(item) = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind != crate::archive::Kind::Dir)
        .find(|i| fs::symlink_metadata(out.join(&i.path)).is_ok_and(|m| m.is_dir()))
    {
        bail!(
            "{} is a folder, and the archive's file '{}' goes back at that path. A folder is \
             never moved or written over, so nothing more was put back. Move or rename that \
             folder, then run the same command again",
            one_line(out.join(&item.path)),
            one_line(&item.path)
        );
    }
    let mut found = crate::replace::found(job, &out);
    let mut differ = Vec::new();
    // A half-streamed entry cannot be decoded again from its start. Its
    // finished file under its real name, with no part file left, is what a
    // run that stopped before its commit leaves, and the run checks that
    // one against the point's checksum when it takes it back.
    if let Some(open) = job.open_path()
        && let Some(i) = found.iter().position(|p| p == open)
    {
        let open = found.swap_remove(i);
        if fs::symlink_metadata(crate::engine::part_path(&out.join(&open))).is_ok() {
            differ.push(open);
        }
    }
    if found.is_empty() && differ.is_empty() {
        return Ok(count(journal));
    }
    let rels: HashSet<PathBuf> = found.iter().cloned().collect();
    let same = job.compare_existing(&out, &rels)?;
    let mut keep = Vec::new();
    for rel in found {
        let Some(id) = same.get(&rel) else {
            differ.push(rel);
            continue;
        };
        let path = out.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        // The very link the archive holds: it is made at the end only where
        // it is missing.
        if meta.is_symlink() {
            continue;
        }
        let single = crate::platform::names(&path, &meta).is_ok_and(|n| n <= 1);
        if remove_same && single && removed_if_same(&out, &rel, id).unwrap_or(false) {
            crate::engine::crash_point("reconcile-removed");
            continue;
        }
        keep.push(rel);
    }
    let aside: Vec<PathBuf> = keep.iter().chain(&differ).cloned().collect();
    if aside.is_empty() {
        return Ok(count(journal));
    }
    crate::replace::check_with(job, &out, &aside, journal.replace.is_some())?;
    let r = journal.replace.get_or_insert(crate::journal::Replace {
        merge: false,
        moved: true,
        keep: Vec::new(),
        both: Vec::new(),
    });
    for rel in &keep {
        r.both.retain(|p| p != rel);
        if !r.keep.contains(rel) {
            r.keep.push(rel.clone());
        }
    }
    for rel in &differ {
        r.keep.retain(|p| p != rel);
        if !r.both.contains(rel) {
            r.both.push(rel.clone());
        }
    }
    journal.save(paths)?;
    crate::engine::crash_point("reconcile-journaled");
    crate::replace::move_aside(&out, &aside)?;
    Ok(count(journal))
}

/// Keep both versions of conflicts in a set, checking for identical
/// content once both files are on disk. No path is authorized for replacement.
pub fn begin_merge(
    job: &Job,
    paths: &Paths,
    output: PathBuf,
    keep_archive: bool,
    both: Vec<PathBuf>,
) -> Result<Journal> {
    let choices = crate::replace::Choices {
        keep: Vec::new(),
        both,
    };
    begin_with(
        job,
        paths,
        output,
        keep_archive,
        Some(&choices),
        Start::Merge,
    )
}

#[derive(PartialEq)]
enum Start {
    Normal,
    Leave,
    Shared,
    Merge,
}

fn begin_with(
    job: &Job,
    paths: &Paths,
    output: PathBuf,
    keep_archive: bool,
    replace: Option<&crate::replace::Choices>,
    start: Start,
) -> Result<Journal> {
    let shared = start == Start::Shared;
    let leave_archive = start == Start::Leave;
    // Before anything is written, the record in the profile included.
    if let Some(why) = job.extraction_refusal() {
        bail!("{why}. The archive was not modified");
    }
    if leave_archive {
        if !deletes_archives() {
            bail!(
                "this front end has not said it deletes archives itself \
                 (session::front_end_deletes_archives). Nothing was modified"
            );
        }
        if keep_archive || shared || job.storage.parts().len() > 1 {
            bail!(
                "only a whole archive in one file, extracted in place, can be left for the \
                 caller to delete. Nothing was modified"
            );
        }
    }
    // Only a writable open was checked for where its progress files go.
    if job.storage.is_held() && (!job.storage.held_for_a_run() || paths.identity.is_none()) {
        bail!(
            "{} was opened only to look at it; open it for reading and writing to extract it. \
             Nothing was modified",
            job.storage.primary().display()
        );
    }
    if job.storage.held_read_only() && !keep_archive {
        bail!(
            "{} can't be cut through a handle that only reads; extract it with the archive kept. \
             Nothing was modified",
            job.storage.primary().display()
        );
    }
    // The folder may have changed since the open checked it.
    if job.storage.is_held() {
        check_held_own_files(job, paths, &output)?;
    }
    // Front ends ask earlier; the folder may have changed since.
    job.check_case(&output)?;
    check_destination(&output, false)?;
    let found = match shared {
        true => Vec::new(),
        false => existing(job, &output)?,
    };
    if start == Start::Merge
        && let Some(choices) = replace
    {
        let allowed: HashSet<_> = choices.both.iter().collect();
        if let Some(new) = found.iter().find(|p| !allowed.contains(*p)) {
            bail!(
                "{} appeared after the space check. Check the destination and try again",
                output.join(new).display()
            );
        }
    }
    if let Some(first) = found.first()
        && replace.is_none()
    {
        let what = match found.len() {
            1 => format!("{} already exists", output.join(first).display()),
            n => format!(
                "{} and {} other {} already exist",
                output.join(first).display(),
                n - 1,
                if n == 2 { "file" } else { "files" }
            ),
        };
        bail!(
            "{what}. Existing files are only replaced when that is requested. Move the files or \
             choose another destination. Nothing was modified"
        );
    }
    if job.selection().is_some() && !keep_archive {
        // Truncating would destroy the entries left out.
        bail!(
            "only some entries are selected, and those are extracted only while the archive is \
             kept. Nothing was modified"
        );
    }
    if keep_archive {
        job.storage.protect();
    } else if job.selected_volumes_require_keep() {
        // A job opened to keep the parts skipped identification. Even if
        // a fresh in-place open could identify them, this job cannot cut them.
        bail!("Open the selected volumes for in-place extraction before removing them");
    } else if let Some(why) = job.in_place_refusal() {
        // Front ends say this earlier; this is the last line.
        bail!("{why}. It can be extracted while keeping the archive");
    }
    crate::sfv::check_volumes(&job.storage)?;
    // Whatever the folder: a resume trusts the journal only when this
    // computer recorded starting the extraction (see [`check_output`]), so
    // a run that can't be recorded could never be resumed. A run keeping its
    // journal elsewhere is never resumed, and its record would replace this
    // archive's (see [`Paths::beside_archive`]).
    if paths.beside_archive() {
        let selected = job.storage.selected_volumes().then(|| job.storage.record());
        let ids = if keep_archive {
            None
        } else {
            job.storage
                .check_volume_prefix(job.storage.original_len())?;
            job.storage.volume_bindings()
        };
        let kept_samples = if keep_archive && selected.is_some() {
            job.storage.sample_kept_volumes()?
        } else {
            Vec::new()
        };
        crate::chosen::remember(&paths.archive, &output, selected, ids, kept_samples)?;
    }
    // A choice for a file that has gone since it was made has nothing to
    // keep.
    let found: HashSet<_> = found.into_iter().collect();
    let only_found = |paths: &[PathBuf]| -> Vec<PathBuf> {
        paths
            .iter()
            .filter(|p| found.contains(*p))
            .cloned()
            .collect()
    };
    let replace = replace
        // Remember merge mode even when nothing needs to wait aside.
        // New files can appear while this archive is being extracted.
        .filter(|_| start == Start::Merge || !found.is_empty())
        .map(|c| crate::journal::Replace {
            merge: start == Start::Merge,
            moved: found.is_empty(),
            keep: only_found(&c.keep),
            both: only_found(&c.both),
        });
    let folders = crate::folders::of(&job.units, &output);
    // Looked at before anything is created, and saved with the first
    // journal, so a restore later knows which folders are the run's.
    let made = crate::folders::made(&job.units, &output);
    let mut discard_backups = std::collections::BTreeMap::new();
    if let Some(r) = &replace
        && !r.merge
        && !shared
    {
        let preserved: HashSet<_> = r.keep.iter().chain(&r.both).collect();
        for rel in found {
            if !preserved.contains(&rel) {
                let path = output.join(&rel);
                let id = crate::platform::path_identity(&path)
                    .with_context(|| format!("checking {}", path.display()))?;
                discard_backups.insert(rel, id);
            }
        }
    }
    let plan = Plan {
        rar_initial: if keep_archive {
            None
        } else {
            let mut initial = job.solid_rar_volumes().cloned();
            if let Some(volumes) = &mut initial {
                volumes.bind_initial(&job.storage)?;
            }
            initial
        },
        discard_backups,
        format: job.format_name,
        tail_start: job.tail_start,
        output,
        total_size: job.remaining_size(),
        keep: keep_archive,
        replace,
        case_folders: job.case_folders(),
        case_beyond_ascii: job.case_beyond_ascii(),
        folders,
        only: job.selection().map(<[PathBuf]>::to_vec),
        shared,
        names: job.name_encoding(),
        names_explicit: job.names_explicit(),
        leave_archive,
        renamed: job.renamed.pairs(),
        rename_trailing: job.rename_trailing,
        made,
    };
    // Before the journal, while the archive is whole: a resume is handed
    // a file, and this is what tells it whether that is the archive.
    if job.storage.is_held() {
        // Only an archive about to be cut is written to, with no change,
        // to find out whether the handle may cut it. A kept one is never
        // written to, which would change its times.
        if !keep_archive {
            job.storage.check_cuttable()?;
        }
        HeldIdentity::capture(&job.storage)?.save(paths)?;
        if !keep_archive {
            job.storage.release_held();
        }
    }
    Journal::create(paths, &job.storage, plan)
}

/// Refuses, before anything changes, an extraction that may not save its
/// damaged entries and go on (see [`skip_damaged`]): an archive that never
/// has one to save or where damage can't be told from something else
/// ([`Job::skip_refusal`]), a run that replaces existing files (`replacing`),
/// and a name a damaged entry would be saved under that is taken, in the
/// archive or in `out`.
pub fn check_skip_damaged(job: &Job, out: &Path, replacing: bool) -> Result<()> {
    if let Some(why) = job.skip_refusal() {
        bail!("damaged entries cannot be saved in this extraction: {why}. Nothing was modified");
    }
    if replacing {
        // The file an entry replaces is deleted once the run completes. If
        // the entry came out damaged, nothing whole would take its place.
        bail!(
            "damaged entries cannot be saved in an extraction that replaces existing files: a \
             replaced file would be deleted with only a damaged one in its place. Extract to an \
             empty folder instead. Nothing was modified"
        );
    }
    job.check_damaged_names(out)
}

/// Lets this run save damaged entries and go on, where it would otherwise
/// stop at one: an entry whose data does not decode, or decodes to
/// something else than the archive records, is saved as far as it decoded
/// under its name plus `.damaged`, never under its own name, and the run
/// continues. A solid block goes on past an entry that only fails its
/// checksum; where its decoder fails, the entries after that one cannot be
/// decoded and are lost with nothing saved ([`Job::has_solid_units`] tells
/// a front end to say so before it asks). The run's
/// [`crate::engine::Finished`] lists every one, and a list is left in the
/// output folder.
///
/// An entry is given up on only once its unit failed the same way twice:
/// see [`crate::engine::Run`]. That shows the failure repeats, not where it
/// comes from: a wrong read that the system cached repeats as well.
///
/// With in-place extraction the damaged entry's archive bytes are cut like
/// any other's once its batch commits, so no other program can try them
/// again. That is the person's choice to make, for this run: a front end
/// calls this only when they asked for it, once the journal exists, and a
/// resume that is not asked again stops at damage as before.
///
/// The journal records it, since from here on a `.damaged` file at the path
/// of an entry left to do is the extraction's own, and older builds, which
/// would report such a run as complete without its damaged entries, must
/// refuse it.
pub fn skip_damaged(job: &mut Job, journal: &mut Journal, paths: &Paths) -> Result<()> {
    if !journal.skip_damaged {
        check_skip_damaged(job, &journal.output, journal.replace.is_some())?;
        journal.allow_damaged(paths)?;
    }
    job.allow_skip();
    Ok(())
}

/// Checks the archive's volumes against an `.sfv` file next to it, if present.
pub fn check_sfv(storage: &Storage, cancelled: &dyn Fn() -> bool) -> Result<Option<PathBuf>> {
    crate::sfv::check_volumes_cancellable(storage, cancelled)
}

/// Whether [`check_sfv`] is going to read the volumes against an .sfv
/// file, so a front end can say what the read that follows is for.
pub fn finds_sfv(storage: &Storage) -> bool {
    !storage.sfv_checked() && crate::sfv::find_sfv(storage).is_some()
}

/// Compares the archive's bytes (all volumes joined, in order) with a
/// SHA-256 the person has. Only for an archive not yet started: once it has
/// been cut, its bytes are no longer the ones the hash was made of.
pub fn check_sha256(
    storage: &Storage,
    expected: &crate::sha256::Sha256Sum,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    crate::sha256::check_sha256(storage, expected, cancelled)
}

/// A checksum file next to the archive that lists it (`SHA256SUMS`,
/// `sha256sums.txt`, `<archive>.sha256`), to check with
/// [`ChecksumFile::check`](crate::sha256::ChecksumFile::check) before
/// anything is modified. Like [`check_sha256`], only for an archive not yet
/// started, and only ever a reason to stop.
pub fn find_checksum_file(storage: &Storage) -> Option<crate::sha256::ChecksumFile> {
    crate::sha256::ChecksumFile::find(storage)
}

/// Before continuing a crashed run, deletes what it wrote for batches it
/// never committed.
pub fn clear_uncommitted(
    job: &Job,
    out: &Path,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<()> {
    clear_output(job, out, false, None, stop).map(drop)
}

/// For a restore, what [`clear_uncommitted`] deletes, or for a kept run
/// also its open file (`discard`), with one difference: a file at an
/// entry's own path goes only while it holds the entry's bytes, or what a
/// power cut leaves of them ([`Job::compare_partial`]). The run stopped,
/// so the person may have put a file of their own there since, and
/// nothing but its bytes tells it from the run's. Restore puts
/// the entry back into the archive either way, so a file left loses
/// nothing and one removed is in the archive. Part files and `.damaged`
/// files carry the run's own suffix and go as before. Returns the files
/// left, relative to `out`. Entries are decoded from `compare`, which is
/// `job` or, for a kept archive, the archive with every entry, which can
/// decode a half streamed one from its start.
pub(crate) fn clear_for_restore(
    job: &Job,
    compare: &Job,
    out: &Path,
    discard: bool,
) -> Result<Left> {
    clear_output(job, out, discard, Some(compare), None)
}

/// The files at entries' own paths that [`clear_for_restore`] compares
/// before it removes them, relative to `out`.
pub(crate) fn named_uncommitted(job: &Job, out: &Path, discard: bool) -> Vec<PathBuf> {
    let found = match discard {
        true => job.discarded_output(out),
        false => job.uncommitted(out),
    };
    let entries = file_entries(job);
    found
        .iter()
        .filter_map(|(p, _)| p.strip_prefix(out).ok())
        .filter(|rel| entries.contains(rel))
        .map(Path::to_path_buf)
        .collect()
}

fn file_entries(job: &Job) -> HashSet<&Path> {
    job.units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind == crate::archive::Kind::File)
        .map(|i| i.path.as_path())
        .collect()
}

/// Files a restore left where they are, relative to the output folder.
#[derive(Default)]
pub(crate) struct Left {
    /// They differ from what the extraction wrote there.
    pub changed: Vec<PathBuf>,
    /// They could not be compared with their entries: an encrypted one
    /// with no password given, or a damaged one.
    pub unchecked: Vec<PathBuf>,
}

fn clear_output(
    job: &Job,
    out: &Path,
    discard: bool,
    compare: Option<&Job>,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Left> {
    check_no_links_on_the_way(job, out)?;
    let mut found = if discard {
        job.discarded_output(out)
    } else {
        job.uncommitted(out)
    };
    let mut listed = std::collections::HashMap::new();
    for (p, _) in &found {
        check_spelling(out, p, &mut listed)?;
    }
    // The empty file a rename on FAT or exFAT takes the name with first,
    // left beside its part file by a run that stopped before the rename.
    // It goes with the part, or it would pass for the person's file.
    if job.shared() {
        for item in job.units.iter().flat_map(|u| &u.items) {
            let path = out.join(&item.path);
            if item.kind == crate::archive::Kind::File
                && let Ok(meta) = fs::symlink_metadata(&path)
                && crate::engine::empty_name_left(&path, &meta, item.size)
                && let Ok(id) = crate::platform::meta_identity(&path, &meta)
            {
                let _ = removed_if_same(out, &item.path, &id);
            }
        }
    }
    let mut named = Vec::new();
    if compare.is_some() || !discard {
        let entries = file_entries(job);
        found.retain(|(p, _)| match p.strip_prefix(out) {
            Ok(rel) if entries.contains(rel) => {
                named.push(rel.to_path_buf());
                false
            }
            _ => true,
        });
    }
    // The same file number follows a part to its final name. Only use
    // paths from the archive, never a removal path supplied by a journal.
    let mut parts = HashMap::new();
    if job.merging {
        job.clear_staging(out)?;
        let mut candidates = HashMap::new();
        for item in job.units.iter().flat_map(|u| &u.items) {
            if let Some(record) = job.owned.get(&item.path) {
                let dest = out.join(&item.path);
                candidates.insert(crate::engine::part_path(&dest), record);
                candidates.insert(dest, record);
            }
        }
        for (path, _) in &found {
            let Some(record) = candidates.get(path) else {
                bail!(
                    "{} was not recorded by this extraction. Move it away and run the same command again. Nothing was removed",
                    path.display()
                );
            };
            parts.insert(path.clone(), record.at(path)?);
        }
        for rel in &named {
            if let Some(record) = job.created(rel)? {
                record.at(&out.join(rel))?;
            }
        }
    }
    let checker = compare.unwrap_or(job);
    let (same, unchecked) = if compare.is_some() || !discard {
        same_as_entries_stopping(checker, out, &named, !job.merging, stop)?
    } else {
        (HashMap::new(), Vec::new())
    };
    if compare.is_none() && !discard {
        let mut changed = Vec::new();
        let mut not_checked = Vec::new();
        for rel in &named {
            if !same.contains_key(rel) {
                let path = format!("'{}'", out.join(rel).display());
                if unchecked.contains(rel) {
                    not_checked.push(path);
                } else {
                    changed.push(path);
                }
            }
        }
        let restore_hint = if job.has_resume_point() {
            ""
        } else {
            ", or use Restore to keep changed files"
        };
        let total = changed.len() + not_checked.len();
        if total == 1 {
            let (path, why) = if let Some(p) = changed.first() {
                (
                    p.as_str(),
                    "does not match what this extraction wrote there",
                )
            } else {
                (
                    not_checked[0].as_str(),
                    "could not be compared with the archive",
                )
            };
            bail!(
                "{path} {why}, so resuming would delete it. Move it out of the way (or delete it \
                 if this extraction wrote it) and start the extraction again{restore_hint}. \
                 Nothing was removed"
            );
        }
        if total > 1 {
            let summary = match (changed.is_empty(), not_checked.is_empty()) {
                (false, true) => format!(
                    "{} do not match what this extraction wrote there",
                    format_named(&changed)
                ),
                (true, false) => format!(
                    "{} could not be compared with the archive",
                    format_named(&not_checked)
                ),
                (false, false) => {
                    let verb = if changed.len() == 1 { "does" } else { "do" };
                    format!(
                        "{} {verb} not match what this extraction wrote there, and {} could not be \
                         compared with the archive",
                        format_named(&changed),
                        format_named(&not_checked)
                    )
                }
                (true, true) => unreachable!(),
            };
            bail!(
                "{summary}, so resuming would delete them. Move them out of the way (or delete \
                 them if this extraction wrote them) and start the extraction again{restore_hint}. \
                 Nothing was removed"
            );
        }
    }
    if job.merging {
        for (rel, id) in &same {
            if let Some(record) = job.created(rel)? {
                record.check(&out.join(rel), id)?;
            }
        }
    }
    for (p, _) in found {
        if job.merging {
            let rel = p.strip_prefix(out)?;
            if !removed_if_same(out, rel, &parts[&p])
                .with_context(|| format!("removing stale {}", p.display()))?
            {
                bail!(
                    "{} changed. Move it away and resume extraction",
                    p.display()
                );
            }
            continue;
        }
        fs::remove_file(&p).with_context(|| format!("removing stale {}", p.display()))?;
    }
    let mut left = Left::default();
    if compare.is_some() {
        for rel in named {
            match same.get(&rel) {
                Some(id) if removed_if_same(out, &rel, id).unwrap_or(false) => {}
                _ if unchecked.contains(&rel) => left.unchecked.push(rel),
                _ => left.changed.push(rel),
            }
        }
        return Ok(left);
    }
    for rel in named {
        if let Some(id) = same.get(&rel) {
            let p = out.join(&rel);
            if !removed_if_same(out, &rel, id)
                .with_context(|| format!("removing stale {}", p.display()))?
            {
                bail!(
                    "'{}' changed before it could be removed. Move it out of the way (or \
                     delete it if this extraction wrote it) and start the extraction again",
                    p.display()
                );
            }
        }
    }
    Ok(left)
}

const MAX_NAMED_FILES: usize = 10;

fn format_named(paths: &[String]) -> String {
    if paths.len() <= MAX_NAMED_FILES {
        return paths.join(", ");
    }
    let more = paths.len() - MAX_NAMED_FILES;
    format!("{}, and {more} more", paths[..MAX_NAMED_FILES].join(", "))
}

/// Compares the files at `rels` with their entries via [`Job::compare_partial`].
/// A unit that can't be decoded, such as a damaged one or an encrypted one
/// without its password, puts its unreached files in the second list instead,
/// as not checked. A file not found the same is never removed or written over,
/// so an error here costs nothing but a file left where it is.
pub(crate) fn same_as_entries(
    job: &Job,
    out: &Path,
    rels: &[PathBuf],
    zeroed: bool,
) -> (HashMap<PathBuf, crate::platform::Identity>, Vec<PathBuf>) {
    same_as_entries_stopping(job, out, rels, zeroed, None).unwrap_or_default()
}

fn same_as_entries_stopping(
    job: &Job,
    out: &Path,
    rels: &[PathBuf],
    zeroed: bool,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(HashMap<PathBuf, crate::platform::Identity>, Vec<PathBuf>)> {
    if rels.is_empty() {
        return Ok((HashMap::new(), Vec::new()));
    }
    let all: HashSet<PathBuf> = rels.iter().cloned().collect();
    job.compare_partial(out, &all, zeroed, stop)
}

/// Refuses to delete `path` unless every name from `out` down to it is
/// spelled on disk as in the entry. Where the filesystem folds names,
/// `makefile` also finds a `Makefile` that another program, or another
/// archive, put there after this run began, and that one isn't this run's
/// to delete. Spellings are compared decomposed and nothing else, since
/// HFS+ stores names decomposed whatever they were created as.
fn check_spelling(
    out: &Path,
    path: &Path,
    listed: &mut std::collections::HashMap<PathBuf, std::collections::HashSet<String>>,
) -> Result<()> {
    use unicode_normalization::UnicodeNormalization;
    let spelling = |n: &std::ffi::OsStr| n.to_string_lossy().nfd().collect::<String>();
    let Ok(rel) = path.strip_prefix(out) else {
        return Ok(());
    };
    let mut dir = out.to_path_buf();
    for name in rel.iter() {
        let names = match listed.entry(dir.clone()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(
                fs::read_dir(&dir)
                    .with_context(|| format!("listing {}", dir.display()))?
                    .map(|e| e.map(|e| spelling(&e.file_name())))
                    .collect::<std::io::Result<_>>()
                    .with_context(|| format!("listing {}", dir.display()))?,
            ),
        };
        if !names.contains(&spelling(name)) {
            bail!(
                "{} is spelled differently on disk than in the archive, so it was not made by \
                 this extraction and is left alone. Move it out of the way, then run the command \
                 again",
                dir.join(name).display()
            );
        }
        dir.push(name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use ::zip::write::{SimpleFileOptions, ZipWriter};

    use super::*;

    /// An archive a pack has not finished is refused by its name, in any
    /// case, and the message names the archive it will become. A name whose
    /// lowercase form has another length in bytes used to be cut at the
    /// wrong place, in the middle of a character.
    #[test]
    fn an_unfinished_pack_is_refused_whatever_its_name_holds() {
        for (given, stem) in [
            ("site.zip.hatchzip-packing", "site.zip"),
            ("SITE.ZIP.HATCHZIP-PACKING", "SITE.ZIP"),
            ("\u{212A}日.hatchzip-packing", "\u{212A}日"),
            (
                "\u{130}\u{130}\u{130}.Hatchzip-Packing",
                "\u{130}\u{130}\u{130}",
            ),
            (".hatchzip-packing", ""),
        ] {
            let err = locate(Path::new(given)).err().unwrap().to_string();
            assert!(err.contains("has not finished"), "{given}: {err}");
            assert!(
                err.contains(&format!("pack --restore {stem}` ")),
                "{given}: {err}"
            );
        }
        // Not that suffix: too short, or one that only ends alike.
        for given in ["g", "日", "site.hatchzip-packin", "\u{212A}.zip"] {
            assert!(locate(Path::new(given)).is_ok(), "{given}");
        }
    }

    /// A resume only deletes what is spelled as its entry: a `Makefile` on
    /// disk isn't `makefile`'s, even where the filesystem would find it.
    #[test]
    fn a_resume_leaves_names_spelled_differently_alone() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        fs::create_dir(out.join("Src")).unwrap();
        fs::write(out.join("Src/Makefile"), b"theirs").unwrap();
        fs::write(out.join("Src/caf\u{e9}.txt"), b"ours").unwrap();
        let mut listed = std::collections::HashMap::new();
        assert!(check_spelling(out, &out.join("Src/makefile"), &mut listed).is_err());
        assert!(check_spelling(out, &out.join("src/Makefile"), &mut listed).is_err());
        assert!(check_spelling(out, &out.join("Src/Makefile"), &mut listed).is_ok());
        // HFS+ hands back the decomposed form of what was created composed.
        assert!(check_spelling(out, &out.join("Src/cafe\u{301}.txt"), &mut listed).is_ok());
    }

    /// One compressed file goes next to its archive; a tar under the same
    /// kind of name, and every other archive, gets a folder of its own.
    #[test]
    fn one_compressed_file_is_extracted_next_to_its_archive() {
        let dl = Path::new("/home/me/dl");
        let at = |n: &str, f: &str| default_output_for(&dl.join(n), f);
        assert_eq!(at("game.img.xz", "xz"), dl);
        assert_eq!(at("disk.iso.zst", "zst"), dl);
        assert_eq!(at("dump.sql.gz", "gz"), dl);
        assert_eq!(at("notes.bz2", "bz2"), dl);
        assert_eq!(at("game.tar.gz", "tar.gz"), dl.join("game"));
        assert_eq!(at("backup.xz", "tar.xz"), dl.join("backup.xz-extracted"));
        assert_eq!(at("game.tar.xz", "tar.xz"), dl.join("game"));
        assert_eq!(at("game.zip", "zip"), dl.join("game"));
        assert_eq!(
            default_output_for(Path::new("game.img.xz"), "xz"),
            Path::new(".")
        );
    }

    #[test]
    fn output_folder_drops_the_volume_and_format_suffixes() {
        let name = |n: &str| default_output(Path::new(n));
        assert_eq!(name("game.zip"), Path::new("game"));
        assert_eq!(name("game.7z.001"), Path::new("game"));
        assert_eq!(name("game.part1.rar"), Path::new("game"));
        assert_eq!(name("game.PART02.RAR"), Path::new("game"));
        assert_eq!(name("game.rar"), Path::new("game"));
        assert_eq!(name("game.tar.xz"), Path::new("game"));
        assert_eq!(name("game.txz"), Path::new("game"));
        assert_eq!(name("game.tar.zst"), Path::new("game"));
        assert_eq!(name("game.tzst"), Path::new("game"));
        assert_eq!(name("game.tar.gz"), Path::new("game"));
        assert_eq!(name("game.tgz"), Path::new("game"));
        assert_eq!(name("game.TAZ"), Path::new("game"));
        assert_eq!(name("game.tar.bz2"), Path::new("game"));
        assert_eq!(name("game.tbz2"), Path::new("game"));
        assert_eq!(name("game.tbz"), Path::new("game"));
        assert_eq!(name("game.part.rar"), Path::new("game.part"));
        assert_eq!(name("tool_1.0_all.deb"), Path::new("tool_1.0_all"));
        assert_eq!(name("tool-1.0.x86_64.rpm"), Path::new("tool-1.0.x86_64"));
        assert_eq!(name("disc.ISO"), Path::new("disc"));
        assert_eq!(name("notes.txt"), Path::new("notes.txt-extracted"));
    }

    /// A name that would leave only dots, the folder above or the archive's
    /// own, gets a folder of its own instead.
    #[test]
    fn output_folder_is_never_the_folder_above_or_the_archives_own() {
        let name = |n: &str| default_output(&Path::new("dl").join(n));
        for n in [
            "...zip",
            "..zip",
            ".zip",
            ". .zip",
            "...tar.gz",
            "...7z.001",
            "...part1.rar",
            "..part2.rar",
        ] {
            assert_eq!(
                name(n),
                Path::new("dl").join(format!("{n}-extracted")),
                "{n}"
            );
        }
        assert_eq!(name("...game.zip"), Path::new("dl/...game"));
    }

    /// Eight stored entries, so extracting in place frees the archive entry
    /// by entry and needs far less than keeping it.
    fn sample_zip(dir: &Path) -> PathBuf {
        let path = dir.join("plan.zip");
        let mut w = ZipWriter::new(fs::File::create(&path).unwrap());
        let opts =
            SimpleFileOptions::default().compression_method(::zip::CompressionMethod::Stored);
        for i in 0..8u8 {
            w.start_file(format!("data/{i}.bin"), opts).unwrap();
            w.write_all(&vec![i; 200_000 + usize::from(i)]).unwrap();
        }
        w.finish().unwrap();
        path
    }

    #[test]
    fn keeping_the_archive_plans_for_every_file() {
        let dir = std::env::temp_dir().join(format!("hatchzip-plan-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = sample_zip(&dir);
        let out = dir.join("out");
        let job = Job::open(&archive, false, None, Default::default()).unwrap();
        // Every file in whole blocks of the disk, with its record, and a
        // block each for the output folder and `data` in it.
        let block = fsutil::allocation_unit(&out);
        let files: u64 = job
            .units
            .iter()
            .flat_map(|u| &u.items)
            .map(|i| i.size.next_multiple_of(block) + crate::engine::ENTRY_RECORD)
            .sum::<u64>()
            + 2 * block;
        let tail = job.storage.original_len() - job.tail_start;

        let keep = plan(&job, &out, false, 0, true).unwrap();
        assert!(keep.keep_archive && keep.either);
        // Every file, plus the run's own files: the copy of the index a
        // resume would need, the journal and the journal's temporary copy.
        let alloc = fsutil::Alloc::of(&out);
        let side = job.side_files(&out, true, alloc);
        assert!(side >= alloc.file(tail) + 2 * (alloc.block + crate::engine::ENTRY_RECORD));
        assert_eq!(keep.needed, files + side);
        assert_eq!(keep.normal_needs, keep.needed);
        assert!(!keep.solid_block_bound && !keep.archive_kept_whole);
        // Nothing of the archive comes back; the saved index does.
        assert_eq!(keep.free.saturating_sub(keep.free_after), files);

        let in_place = plan(&job, &out, false, 0, false).unwrap();
        assert!(!in_place.keep_archive);
        assert_eq!(keep.freed, 0);
        assert_eq!(
            in_place.freed,
            job.storage
                .original_len()
                .saturating_sub(in_place.shared - in_place.snapshot)
        );
        let mut tight = plan(&job, &out, false, 0, false).unwrap();
        tight.free = tight.needed;
        assert!(tight.in_place_fits());
        assert_eq!(tight.shortfall(), 0);
        tight.keep_free = 1;
        assert!(!tight.in_place_fits());
        assert_eq!(tight.shortfall(), 1);
        tight.keep_free = u64::MAX;
        assert_eq!(tight.shortfall(), u64::MAX - tight.free);
        assert_eq!(in_place.normal_needs, keep.needed);
        assert_eq!(in_place.in_place_needs, in_place.needed);
        assert_eq!(keep.in_place_needs, in_place.needed);
        assert!(
            in_place.needed < keep.needed / 2,
            "in place {} vs kept {}",
            in_place.needed,
            keep.needed
        );
        drop(job);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A volume that goes missing while a run is under way reads as zeros,
    /// which fail a checksum exactly as damage does. A run allowed to go past
    /// damage must not take that for damage and cut the archive on it: it
    /// stops, with nothing saved as damaged and nothing recorded.
    #[test]
    fn a_volume_that_vanishes_is_never_taken_for_damage() {
        // The same with and without a run that goes past damage: a failed
        // read, which no front end answers by suggesting to go past it.
        for skips in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let whole = sample_zip(dir.path());
            let bytes = fs::read(&whole).unwrap();
            fs::remove_file(&whole).unwrap();
            let cut = bytes.len() / 2;
            let first = dir.path().join("plan.zip.001");
            let second = dir.path().join("plan.zip.002");
            fs::write(&first, &bytes[..cut]).unwrap();
            fs::write(&second, &bytes[cut..]).unwrap();

            let (primary, paths) = locate(&first).unwrap();
            let reads = Arc::default();
            let State::Fresh(mut job, out) =
                open(&primary, &paths, Output::Default, None, true, None, &reads).unwrap()
            else {
                panic!("a new archive opens fresh");
            };
            // Kept, so the index stays readable from the saved tail and only
            // entry data is read from the volume that goes.
            let mut journal = begin(&job, &paths, out.clone(), true, None).unwrap();
            if skips {
                skip_damaged(&mut job, &mut journal, &paths).unwrap();
            }
            assert_eq!(job.skips_damaged(), skips);
            assert_eq!(journal.skip_damaged, skips);
            fs::remove_file(&second).unwrap();

            let stop = std::sync::atomic::AtomicBool::new(false);
            let run = crate::engine::Run {
                job,
                journal,
                paths,
                stop: &stop,
                progress: crate::engine::Progress {
                    on_bytes: Box::new(|_| {}),
                    on_commit: Box::new(|_| {}),
                },
                keep_free: 0,
            };
            let err = match run.execute() {
                Ok(_) => panic!("the run must stop"),
                Err(e) => e,
            };
            assert!(!crate::engine::is_damage(&err), "{err:#}");
            let err = format!("{err:#}");
            assert!(
                err.contains("could not be read while this entry was decoded"),
                "{err}"
            );
            let (primary, paths) = locate(&first).unwrap();
            let (journal, _) = Journal::load(&paths).unwrap();
            assert!(journal.damaged.is_empty());
            assert_eq!(fs::read(&primary).unwrap(), &bytes[..cut]);
            let mut left = Vec::new();
            for entry in fs::read_dir(out.join("data")).into_iter().flatten() {
                left.push(entry.unwrap().file_name().to_string_lossy().into_owned());
            }
            assert!(
                !left.iter().any(|n| n.ends_with(".damaged")),
                "nothing is saved as damaged: {left:?}"
            );
        }
    }

    /// Told before it plans that the run will go past damaged entries, a
    /// job counts its journal with room for one for each file: the path at
    /// its longest, the rest of the record, and the name of every volume.
    #[test]
    fn a_plan_told_of_skipping_damaged_counts_their_room() {
        let dir = std::env::temp_dir().join(format!("hatchzip-skip-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = sample_zip(&dir);
        let (primary, paths) = locate(&archive).unwrap();
        let reads = Arc::default();
        let open_fresh =
            || match open(&primary, &paths, Output::Default, None, false, None, &reads).unwrap() {
                State::Fresh(job, out) => (job, out),
                _ => panic!("a new archive opens fresh"),
            };
        let (plain, out) = open_fresh();
        let (mut skipping, _) = open_fresh();
        skipping.plan_skipping_damaged();
        // Each path as JSON writes it: `"data/0.bin"` is 12 bytes, and on
        // Windows, where the separator is a backslash that JSON escapes, 13.
        let json = |p: &Path| crate::engine::json_len(p);
        let longest = plain
            .units
            .iter()
            .flat_map(|u| &u.items)
            .map(|i| json(&i.path))
            .max();
        let each = longest.unwrap() + 160 + (json(Path::new("plan.zip")) + 4);
        assert_eq!(
            skipping.journal_bound(&out),
            plain.journal_bound(&out) + 8 * each
        );
        // The plan counts the journal and its copy in whole blocks.
        let alloc = fsutil::Alloc::of(&out);
        let blocks = |job: &Job| alloc.file(job.journal_bound(&out));
        assert_eq!(
            plan(&skipping, &out, false, 0, true).unwrap().needed,
            plan(&plain, &out, false, 0, true).unwrap().needed
                + 2 * (blocks(&skipping) - blocks(&plain))
        );
        drop((plain, skipping));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replacement_journal_and_its_temporary_copy_fit_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("many.tar");
        let out = dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let mut tar = ::tar::Builder::new(Vec::new());
        for n in 0..2000 {
            let name = format!("f{n:04}");
            let mut header = ::tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(0);
            tar.append_data(&mut header, &name, &[][..]).unwrap();
            fs::write(out.join(name), []).unwrap();
        }
        fs::write(&archive, tar.into_inner().unwrap()).unwrap();
        let (primary, paths) = locate(&archive).unwrap();
        let State::Fresh(job, out) = open(
            &primary,
            &paths,
            Output::Named(out),
            None,
            false,
            None,
            &Arc::default(),
        )
        .unwrap() else {
            panic!("a new archive opens fresh");
        };
        let alloc = fsutil::Alloc::of(&out);
        let bound = job.journal_bound(&out);
        let fresh = job.side_files(&out, true, alloc);
        let temporary = job.side_files(&out, false, alloc);
        let journal = begin(
            &job,
            &paths,
            out,
            false,
            Some(&crate::replace::Choices::default()),
        )
        .unwrap();
        assert_eq!(journal.discard_backups.len(), 2000);
        let measured = fs::metadata(&paths.journal).unwrap().len();
        assert!(bound >= measured, "{bound} < {measured}");
        assert!(temporary >= alloc.file(measured));
        assert!(fresh >= 2 * temporary);
    }

    /// A resumed job takes its journal as it was loaded, whose lists of
    /// files set aside and folders made are fixed: the files a batch wrote
    /// but never claimed, at the paths of entries left to do, do not count
    /// as more to set aside, as they would for a fresh run.
    #[test]
    fn a_resumed_plan_takes_the_journal_as_it_is() {
        let dir = std::env::temp_dir().join(format!("hatchzip-resumed-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = sample_zip(&dir);
        let (primary, paths) = locate(&archive).unwrap();
        let reads = Arc::default();
        let State::Fresh(job, out) =
            open(&primary, &paths, Output::Default, None, true, None, &reads).unwrap()
        else {
            panic!("a new archive opens fresh");
        };
        let fresh = job.journal_bound(&out);
        let journal = begin(&job, &paths, out.clone(), true, None).unwrap();
        drop(job);
        let resumed = |load: &Paths| {
            let (journal, tail) = Journal::load(load).unwrap();
            Job::resume(&journal, tail, false, None, Default::default()).unwrap()
        };
        let before = resumed(&paths).journal_bound(&out);
        // A batch that was written and never claimed.
        for i in 0..8 {
            let at = out.join(format!("data/{i}.bin"));
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(&at, b"written").unwrap();
        }
        assert_eq!(resumed(&paths).journal_bound(&out), before);
        let len = serde_json::to_vec(&journal).unwrap().len() as u64;
        assert!(before >= len, "{before} < {len}");
        // The journal's own lists stand in for the output's: a fresh job's
        // bound, made before anything was there, is no smaller.
        assert!(fresh >= len, "{fresh} < {len}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Once an extraction that keeps the archive has begun, nothing can
    /// change it, whatever the caller does.
    #[test]
    fn a_kept_archive_refuses_every_change() {
        let dir = std::env::temp_dir().join(format!("hatchzip-protect-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let archive = sample_zip(&dir);
        let before = fs::read(&archive).unwrap();
        let (primary, paths) = locate(&archive).unwrap();
        let reads = Arc::default();
        let State::Fresh(job, out) =
            open(&primary, &paths, Output::Default, None, true, None, &reads).unwrap()
        else {
            panic!("a new archive opens fresh");
        };
        let journal = begin(&job, &paths, out, true, None).unwrap();
        assert!(journal.keep);
        let len = job.storage.original_len();
        assert!(job.storage.set_len(len / 2).is_err());
        assert!(job.storage.punch(0, len / 2).is_err());
        assert!(job.storage.write_at(0, b"PK").is_err());
        assert!(job.storage.cut_to(0).is_err());
        drop(job);
        assert_eq!(fs::read(&archive).unwrap(), before);

        // The journal says so, and a resumed job is protected as well.
        let (journal, tail) = Journal::load(&paths).unwrap();
        let job = Job::resume(&journal, tail, true, None, Default::default()).unwrap();
        assert!(job.storage.set_len(0).is_err());
        assert_eq!(job.units.len(), 8, "nothing is committed yet");
        drop(job);
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(keeps_archive(&journal, false).unwrap());
        assert!(keeps_archive(&journal, true).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn format_named_caps_long_lists() {
        let short: Vec<String> = (1..=3).map(|i| format!("'{i}'")).collect();
        assert_eq!(format_named(&short), "'1', '2', '3'");

        let exact: Vec<String> = (1..=MAX_NAMED_FILES).map(|i| format!("'{i}'")).collect();
        assert_eq!(format_named(&exact), exact.join(", "));

        let long: Vec<String> = (1..=12).map(|i| format!("'{i}'")).collect();
        assert_eq!(
            format_named(&long),
            "'1', '2', '3', '4', '5', '6', '7', '8', '9', '10', and 2 more"
        );
    }

    #[test]
    fn volumes_written_rejects_preexisting_mixed_case_rar_volumes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Pre-existing uppercase Game.R01 alongside written lowercase Game.rar + Game.r00.
        let old_dir = dir.join("old");
        fs::create_dir_all(&old_dir).unwrap();
        let rar = old_dir.join("Game.rar");
        let r00 = old_dir.join("Game.r00");
        let r01 = old_dir.join("Game.R01");
        fs::write(&rar, b"a").unwrap();
        fs::write(&r00, b"b").unwrap();
        fs::write(&r01, b"preexisting").unwrap();
        let mut written = HashSet::from([rar.clone(), r00.clone()]);
        assert!(!volumes_written(&rar, &written));
        written.insert(r01);
        assert!(volumes_written(&rar, &written));

        // Pre-existing uppercase Game.PART3.RAR alongside written Game.part1.rar + Game.part2.rar.
        let part_dir = dir.join("part");
        fs::create_dir_all(&part_dir).unwrap();
        let p1 = part_dir.join("Game.part1.rar");
        let p2 = part_dir.join("Game.part2.rar");
        let p3 = part_dir.join("Game.PART3.RAR");
        fs::write(&p1, b"1").unwrap();
        fs::write(&p2, b"2").unwrap();
        fs::write(&p3, b"preexisting").unwrap();
        let mut written = HashSet::from([p1.clone(), p2.clone()]);
        assert!(!volumes_written(&p1, &written));
        written.insert(p3);
        assert!(volumes_written(&p1, &written));

        // An unrelated ambiguous rollover set in the same folder does not fail another set.
        let num_dir = dir.join("num");
        fs::create_dir_all(&num_dir).unwrap();
        let g1 = num_dir.join("game.zip.001");
        let g2 = num_dir.join("game.zip.002");
        let o1 = num_dir.join("other.zip.001");
        let o0001 = num_dir.join("other.zip.0001");
        let o1000 = num_dir.join("other.zip.1000");
        for p in [&g1, &g2, &o1, &o0001, &o1000] {
            fs::write(p, b"x").unwrap();
        }
        let written = HashSet::from([g1.clone(), g2, o1, o0001, o1000]);
        assert!(volumes_written(&g1, &written));
    }
}
