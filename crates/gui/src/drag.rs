//! Copying or dragging entries out of the contents tree into Explorer,
//! the Finder or a Linux file manager.
//!
//! The entries are extracted the way "Extract selected…" extracts them: by
//! the engine, with the archive kept, so nothing here can change the archive
//! or write outside the folder it is given. What differs is where they go
//! and where the run keeps its journal: a drag never has a journal next to
//! the archive, so it can't be mistaken for a run to resume, and it never
//! starts while one is there.
//!
//! Copy keeps the published paths until the next copy or the app closes.
//! For a drag the platform decides when the extraction runs. On Windows it is
//! when the button is released over a folder that takes the files, into a
//! folder of this process under the system's temporary folder, which the
//! file manager then copies from; those folders go when the app closes. On
//! macOS the Finder asks for each entry once it knows the folder, and the
//! entry is extracted next to it and moved into place. On X11 it is when the
//! button is released over a window that takes the files, and on Wayland as
//! soon as the drag starts, since the compositor tells nobody about the
//! release before the target asks for the files; both into the same kind
//! of folder as on Windows.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use hatchzip_core::archive::{Kind, names::NameEncoding, storage::Reads};
use hatchzip_core::engine::{Outcome, Progress, Run};
use hatchzip_core::journal::Paths;
use hatchzip_core::session::{self, Output, State};

/// Every folder a drag writes has a name starting with this, so a drop of
/// one of them back onto the window can be told apart from a real archive.
const PREFIX: &str = "hatchzip-drag-";

/// What the entries are extracted from.
#[derive(Clone)]
pub struct Source {
    pub archive: PathBuf,
    /// The password the window opened the archive with, if it needed one.
    pub password: Option<String>,
    /// Free space the extraction leaves alone, as for any other.
    pub keep_free: u64,
    /// What the window read the ZIP's names as, which the dragged paths
    /// are in; `None` detects it, as the window did.
    pub names: Option<NameEncoding>,
}

/// One row being dragged: its path inside the archive.
pub struct Dragged {
    pub path: PathBuf,
    /// For the icon and the file type the Finder is promised.
    #[allow(dead_code)]
    pub dir: bool,
}

pub struct Drag {
    pub source: Source,
    pub entries: Vec<Dragged>,
}

impl Drag {
    /// Only the roots the file manager should copy, without their ancestors
    /// or the files already included in a selected folder.
    pub fn paths(&self, work: &Path) -> Vec<PathBuf> {
        self.entries
            .iter()
            .map(|e| extracted(work, &e.path))
            .collect()
    }

    pub fn for_clipboard(&self, stop: &AtomicBool) -> Result<ClipboardFiles> {
        let work = new_work()?;
        let files = ClipboardFiles {
            paths: self.paths(&work),
            work,
        };
        extract_all_until(self, &files.work, stop)?;
        Ok(files)
    }
}

/// Only a successful clipboard write transfers this folder to the window.
/// A failed or cancelled copy leaves the previous clipboard files alone.
#[derive(Debug)]
pub struct ClipboardFiles {
    work: PathBuf,
    pub paths: Vec<PathBuf>,
}

impl Drop for ClipboardFiles {
    fn drop(&mut self) {
        crate::platform::remove_preview_dir(&self.work);
    }
}

/// The disk the entries would go to has no room for them.
#[derive(Debug)]
pub struct NoSpace {
    /// Free space the temporary copy needs, as the plan counted it.
    pub needed: u64,
    pub free: u64,
    pub keep_free: u64,
    /// The folder the temporary copy goes in: the system's temporary
    /// folder, or the one the Finder is dropping into.
    pub folder: PathBuf,
}

impl NoSpace {
    /// How much more free space the copy needs, as the task window counts it.
    pub fn short(&self) -> u64 {
        (self.needed + self.keep_free).saturating_sub(self.free)
    }
}

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use hatchzip_core::engine::human;
        write!(
            f,
            "the temporary copy needs {} free on the drive of {}, which has {}",
            human(self.needed),
            self.folder.display(),
            human(self.free)
        )?;
        if self.keep_free > 0 {
            write!(f, " with {} kept free", human(self.keep_free))?;
        }
        write!(
            f,
            ", so {} more is required. Extract selected… writes straight to the \
             destination without a temporary copy",
            human(self.short())
        )
    }
}

/// The folder a temporary copy in `work` lands in, without the folders this
/// app made for it, which mean nothing to the person reading the error.
fn temporary_location(work: &Path) -> PathBuf {
    work.ancestors()
        .find(|dir| !is_ours(dir) && !is_preview(dir))
        .unwrap_or(work)
        .to_path_buf()
}

fn is_preview(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(c, Component::Normal(name)
            if name.to_str().is_some_and(|n| n.starts_with(crate::open_entry::PREVIEW_PREFIX)))
    })
}

impl std::error::Error for NoSpace {}

static BUSY: AtomicUsize = AtomicUsize::new(0);

/// Held while entries are being extracted for a drop.
pub(crate) struct Busy;

impl Busy {
    pub(crate) fn start() -> Self {
        BUSY.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Entries are being extracted for a drop right now. The extraction only
/// reads the archive, so a run that changes it must wait: on macOS the
/// Finder's request is served on a thread of its own, after the drag ended.
pub fn busy() -> bool {
    BUSY.load(Ordering::SeqCst) > 0
}

/// The folder this process extracts dragged entries into, under the
/// folder the platform keeps them in (the system's temporary folder, unless
/// a sandbox keeps that one from the file manager).
fn root() -> PathBuf {
    crate::platform::drag_temp_dir().join(format!("{PREFIX}{}", process_tag()))
}

/// This process's id and when it started. The id alone is not enough: in
/// a Flatpak every copy of the app has a PID namespace of its own, where it
/// is often 2, and all of them share one cache folder.
fn process_tag() -> &'static str {
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(|| {
        let started = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{}-{started}", std::process::id())
    })
}

/// Whether `path` lies in a folder a drag wrote.
pub fn is_ours(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(name) => name
            .to_str()
            .is_some_and(|n| n.trim_start_matches('.').starts_with(PREFIX)),
        _ => false,
    })
}

/// A new, empty folder for one drag, in this process's folder.
pub fn new_work() -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let work = root().join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
    if work.exists() {
        fs::remove_dir_all(&work).with_context(|| format!("emptying {}", work.display()))?;
    }
    fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    Ok(work)
}

/// Where [`extract`] into `work` puts the entries.
pub fn output(work: &Path) -> PathBuf {
    work.join("out")
}

/// Where `entry` is once [`extract`] into `work` is done, with the
/// system's separators: Explorer takes `a/b` for a name, not a path.
pub fn extracted(work: &Path, entry: &Path) -> PathBuf {
    let mut path = output(work);
    path.extend(entry.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n),
        _ => None,
    }));
    path
}

/// Extracts `entries` from the archive, and everything inside the folders
/// among them, into [`output`] of `work`, keeping the archive. The run's
/// journal goes in `work` too and is gone once it is done.
pub fn extract(source: &Source, entries: &[PathBuf], work: &Path) -> Result<PathBuf> {
    extract_temporary(source, entries, work, false, &AtomicBool::new(false))
}

/// Preview one regular file, without folder selection or link targets.
pub(crate) fn extract_one(
    source: &Source,
    entry: &Path,
    work: &Path,
    stop: &AtomicBool,
) -> Result<PathBuf> {
    extract_temporary(source, &[entry.to_path_buf()], work, true, stop)
}

fn extract_temporary(
    source: &Source,
    entries: &[PathBuf],
    work: &Path,
    one_file: bool,
    stop: &AtomicBool,
) -> Result<PathBuf> {
    if stop.load(Ordering::Acquire) {
        bail!("the temporary extraction stopped");
    }
    let _busy = Busy::start();
    let (primary, beside) = session::locate(&source.archive)?;
    // That run may be shortening the archive, and its journal is what it
    // trusts; a drag must not read the one or touch the other.
    if beside.any_exist() {
        bail!(
            "this archive is partially extracted. Resume or restore it first. Nothing was modified"
        );
    }
    fs::create_dir_all(work).with_context(|| format!("creating {}", work.display()))?;
    let paths = Paths {
        archive: primary.clone(),
        journal: work.join("journal"),
        tail: work.join("tail"),
        folders: work.join("folders"),
        stub: None,
        identity: None,
        state: [work.join("state-0"), work.join("state-1")],
    };
    let reads = Arc::new(Reads::default());
    // Read-only: no lock, so the window's own handle on it stays valid,
    // and nothing in it can be written. The folder is one this app worked
    // out, so it vouches for no journal; with this run's journal kept in
    // `work`, away from the archive, none is recorded as chosen either, and
    // one left in `work` by a crash is refused rather than resumed.
    // Only a preview can ask for a password. A drag uses the one the
    // window already has, without opening a dialog during a drop.
    let archive_name = primary
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut asker = crate::password::Asker::new(&archive_name);
    let (state, used) = session::open_encrypted_noting(
        &primary,
        &paths,
        Output::Computed(output(work)),
        Some(entries),
        false,
        source.password.clone(),
        source.names,
        session::Volumes::default(),
        &reads,
        |wrong| {
            if !one_file || stop.load(Ordering::Acquire) {
                return None;
            }
            asker.ask(wrong)
        },
        |_, _| {},
    )?;
    if let Some(p) = &used {
        asker.proven(p);
    }
    let State::Fresh(job, out) = state else {
        bail!(
            "this archive is partially extracted. Resume or restore it first. Nothing was modified"
        );
    };
    if one_file {
        let selected: Vec<_> = job.units.iter().flat_map(|unit| &unit.items).collect();
        if let Some(problem) = not_one_file(&entries[0], &selected) {
            bail!(problem);
        }
    }
    let plan = session::plan(&job, &out, false, source.keep_free, true)?;
    if !plan.fits {
        return Err(NoSpace {
            needed: plan.needed,
            free: plan.free,
            keep_free: plan.keep_free,
            folder: temporary_location(work),
        }
        .into());
    }
    if stop.load(Ordering::Acquire) {
        bail!("the temporary extraction stopped");
    }
    let journal = session::begin(&job, &paths, out.clone(), true, None)?;
    let run = Run {
        job,
        journal,
        paths,
        stop,
        progress: Progress {
            on_bytes: Box::new(|_| {}),
            on_commit: Box::new(|_| {}),
        },
        keep_free: source.keep_free,
    };
    match run.execute()? {
        Outcome::Finished(_) => Ok(out),
        Outcome::Paused => bail!("the temporary extraction stopped"),
    }
}

/// Why the items the archive gave for `entry` can't be opened as one file,
/// or `None` when they can.
fn not_one_file(entry: &Path, selected: &[&hatchzip_core::archive::Item]) -> Option<String> {
    let name = entry.display();
    match selected {
        [item] if item.path == entry => match item.kind {
            Kind::File => None,
            Kind::Dir => Some(format!("{name} is a folder; only a file can be opened")),
            Kind::Symlink | Kind::HardLink(_) | Kind::FileCopy(_) => Some(format!(
                "{name} is a link; open the file it points to instead"
            )),
        },
        [] => Some(format!("{name} is not a file in this archive")),
        _ => Some(format!(
            "{name} matches {} entries in the archive, so it can't be opened as one file. \
             Use Extract selected… instead",
            selected.len()
        )),
    }
}

/// Extracts the dragged entries into `work` and checks that each is where
/// the file manager was told it would be.
#[allow(dead_code)] // Only the platforms that extract before the drop use it.
pub fn extract_all(drag: &Drag, work: &Path) -> Result<()> {
    extract_all_until(drag, work, &AtomicBool::new(false))
}

/// [`extract_all`], given up once `stop` is set: a drag that ends with no
/// drop needs nothing it was extracting.
pub fn extract_all_until(drag: &Drag, work: &Path, stop: &AtomicBool) -> Result<()> {
    let entries: Vec<PathBuf> = drag.entries.iter().map(|e| e.path.clone()).collect();
    extract_temporary(&drag.source, &entries, work, false, stop)?;
    for e in &drag.entries {
        missing(&e.path, &extracted(work, &e.path))?;
    }
    Ok(())
}

/// Fails, saying why, when `entry` is not at `path` after its extraction.
fn missing(entry: &Path, path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    let name = entry.display();
    match fs::read_link(path) {
        // There, but `exists` follows the link to nothing.
        Ok(target) => bail!(
            "{name} is a link to {}, which is not among the extracted files, so there is \
             nothing to drop. Drag what it points to as well, or use Extract selected…",
            target.display()
        ),
        Err(e) => bail!(
            "{name} is not in {} after its extraction ({e}). Security software may have \
             removed it; try again, or use Extract selected…",
            path.parent().unwrap_or(path).display()
        ),
    }
}

/// Writes `entry` to `dest`, a path that does not exist yet, as the Finder
/// asks for a file promise: extracts it into a hidden folder next to `dest`,
/// on the same disk, then moves it into place and removes the folder.
#[allow(dead_code)] // Only the platforms with file promises use it.
pub fn write_promise(source: &Source, entry: &Path, dest: &Path) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if dest.symlink_metadata().is_ok() {
        bail!("{} already exists", dest.display());
    }
    let Some(parent) = dest.parent() else {
        bail!("{} has no folder to go in", dest.display());
    };
    let name = format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let work = parent.join(format!(".{PREFIX}{name}"));
    let record = Record::new(&drop_records(), &name, &work)?;
    let result = extract(source, &[entry.to_path_buf()], &work)
        .and_then(|_| move_into_place(&extracted(&work, entry), dest));
    let cleaned = fs::remove_dir_all(&work);
    if cleaned.is_ok() {
        record.remove();
    }
    // The extraction's error is the one to show: a failed cleanup usually
    // follows from it, and a hidden folder is not worth hiding it for.
    result?;
    cleaned.with_context(|| format!("removing {}", work.display()))
}

/// Where a drop into a Finder folder notes the hidden folder it works in,
/// one file per drop. A quit or a crash mid-drop leaves the folder, as big
/// as the entry, where the person can't see it; the next start removes it.
fn drop_records() -> PathBuf {
    std::env::temp_dir().join("hatchzip-drops")
}

/// The note of one drop's folder, locked while the drop runs so the next
/// start can tell it from one whose process is gone.
struct Record {
    file: fs::File,
    path: PathBuf,
}

impl Record {
    fn new(dir: &Path, name: &str, work: &Path) -> Result<Self> {
        let path = dir.join(name);
        let file = (|| {
            fs::create_dir_all(dir)?;
            let mut file = fs::File::create(&path)?;
            file.lock()?;
            std::io::Write::write_all(&mut file, work.to_string_lossy().as_bytes())?;
            file.sync_all()?;
            Ok::<_, std::io::Error>(file)
        })()
        .with_context(|| format!("noting the drop's folder in {}", path.display()))?;
        Ok(Self { file, path })
    }

    fn remove(self) {
        // Closed first: Windows won't delete a file that is open.
        drop(self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Removes the folders of drops whose process quit before it could, as
/// noted in `records`. A note still locked belongs to a running drop. A
/// folder goes only if its name is the one this app gave it for that note
/// and it holds nothing but what an extraction puts there.
fn clean_drops_in(records: &Path) {
    let Ok(read) = fs::read_dir(records) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(mut file) = fs::File::open(&path) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        // Read through the locked handle: on Windows the lock keeps every
        // other handle out, this process's included.
        let mut work = String::new();
        if std::io::Read::read_to_string(&mut file, &mut work).is_err() {
            continue;
        }
        let work = PathBuf::from(work);
        let expected = format!(".{PREFIX}{}", entry.file_name().to_string_lossy());
        let ours = work.is_absolute()
            && work.file_name().is_some_and(|n| *n == *expected)
            && only_our_layout(&work);
        // A note whose folder could not be removed stays for the next start.
        if ours && fs::remove_dir_all(&work).is_err() {
            continue;
        }
        drop(file);
        let _ = fs::remove_file(&path);
    }
}

/// Whether `work` is a real folder holding only what [`extract`] writes.
fn only_our_layout(work: &Path) -> bool {
    const OURS: [&str; 4] = ["out", "journal", "tail", "folders"];
    if !work.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let Ok(read) = fs::read_dir(work) else {
        return false;
    };
    read.into_iter().all(|e| {
        e.is_ok_and(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            OURS.iter()
                .any(|o| name == *o || name.strip_suffix(".tmp") == Some(o))
        })
    })
}

/// Moves an extracted entry into `dest`, refusing if something took the path
/// while the extraction ran. The Finder chooses the path before the request
/// reaches this process, and on macOS a plain rename replaces whatever is
/// there without a word, so the move itself refuses a name already taken,
/// a dangling link included.
fn move_into_place(from: &Path, dest: &Path) -> Result<()> {
    match crate::platform::rename_no_replace(from, dest) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("{} already exists", dest.display())
        }
        moved => moved.with_context(|| format!("moving {} to {}", from.display(), dest.display())),
    }
}

/// Removes this process's folder of dragged entries. Called when the app
/// closes: the file manager may still be copying from it until then.
pub fn cleanup() {
    crate::platform::remove_preview_dir(&root());
}

/// Removes old temporary drag and preview folders left by an interrupted run.
pub fn clean_stale() {
    let day = Duration::from_secs(24 * 60 * 60);
    clean_stale_in(&std::env::temp_dir(), day);
    let drags = crate::platform::drag_temp_dir();
    if drags != std::env::temp_dir() {
        clean_stale_in(&drags, day);
    }
    clean_drops_in(&drop_records());
}

fn clean_stale_in(dir: &Path, age: Duration) {
    let Ok(read) = fs::read_dir(dir) else { return };
    let ours = root();
    for entry in read.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let preview = name.starts_with(crate::open_entry::PREVIEW_PREFIX);
        let named = name.starts_with(PREFIX) || preview;
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() >= age);
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if named
            && old
            && is_dir
            && path != ours
            && (!preview || crate::open_entry::preview_is_unlocked(&path))
        {
            crate::platform::remove_preview_dir(&path);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(dir: &Path) -> PathBuf {
        let path = dir.join("game.zip");
        let mut w = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        w.add_directory("game/", opts).unwrap();
        w.add_directory("game/data/", opts).unwrap();
        w.start_file("game/readme.txt", opts).unwrap();
        w.write_all(b"hello\n").unwrap();
        for i in 0..3u8 {
            w.start_file(format!("game/data/{i}.bin"), opts).unwrap();
            w.write_all(&vec![i; 10_000]).unwrap();
        }
        w.finish().unwrap();
        path
    }

    /// Where the engine notes the folders extractions were started in while
    /// these tests run, away from the profile of whoever runs them.
    pub(crate) fn state_dir() -> PathBuf {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let dir = std::env::temp_dir().join(format!("hatchzip-drag-tests-{}", std::process::id()));
        // SAFETY: set once, before any test of this binary reads it.
        ONCE.call_once(|| unsafe { std::env::set_var("HATCHZIP_STATE_DIR", &dir) });
        dir
    }

    /// Whether a record of a chosen folder names a path in `dir`.
    fn recorded_in(dir: &Path) -> bool {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        fs::read_dir(state_dir())
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| fs::read_to_string(e.path()).is_ok_and(|t| t.contains(&name)))
    }

    fn source(archive: &Path) -> Source {
        Source {
            archive: archive.to_path_buf(),
            password: None,
            keep_free: 0,
            names: None,
        }
    }

    #[test]
    fn clipboard_paths_are_the_selected_roots_and_the_archive_is_kept() {
        state_dir();
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let before = fs::read(&archive).unwrap();
        let mut drag = Drag {
            source: source(&archive),
            entries: vec![
                Dragged {
                    path: "game/readme.txt".into(),
                    dir: false,
                },
                Dragged {
                    path: "game/data".into(),
                    dir: true,
                },
            ],
        };
        let stop = AtomicBool::new(false);
        let copy = drag.for_clipboard(&stop).unwrap();
        let files = &copy.paths;
        assert_eq!(files.len(), 2);
        assert!(files[0].ends_with("game/readme.txt"));
        assert!(files[1].ends_with("game/data"));
        assert_eq!(fs::read(&files[0]).unwrap(), b"hello\n");
        for i in 0..3u8 {
            assert_eq!(
                fs::read(files[1].join(format!("{i}.bin"))).unwrap(),
                vec![i; 10_000]
            );
        }
        drag.source.keep_free = u64::MAX / 2;
        assert!(drag.for_clipboard(&stop).unwrap_err().is::<NoSpace>());
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert!(!session::locate(&archive).unwrap().1.any_exist());
        let work = copy.work.clone();
        assert!(is_ours(&work));
        assert!(
            files[0].exists(),
            "the failed copy leaves the previous one usable"
        );
        drop(copy);
        assert!(!work.exists());
    }

    #[test]
    fn extracts_only_the_dragged_entries_and_keeps_the_archive() {
        state_dir();
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let before = fs::read(&archive).unwrap();
        let work = dir.path().join(format!("{PREFIX}test"));
        let drag = Drag {
            source: source(&archive),
            entries: vec![
                Dragged {
                    path: "game/readme.txt".into(),
                    dir: false,
                },
                Dragged {
                    path: "game/data".into(),
                    dir: true,
                },
            ],
        };
        extract_all(&drag, &work).unwrap();
        assert_eq!(
            fs::read(extracted(&work, Path::new("game/readme.txt"))).unwrap(),
            b"hello\n"
        );
        for i in 0..3u8 {
            assert_eq!(
                fs::read(extracted(&work, Path::new(&format!("game/data/{i}.bin")))).unwrap(),
                vec![i; 10_000]
            );
        }
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "the archive is untouched"
        );
        let (_, beside) = session::locate(&archive).unwrap();
        assert!(!beside.exists(), "no journal next to the archive");
        for side in ["journal", "tail", "folders"] {
            assert!(!work.join(side).exists(), "{side} is removed");
        }
        assert!(is_ours(&extracted(&work, Path::new("game/readme.txt"))));
        assert!(!is_ours(&archive));
        // A record of the drag's folder would vouch for a journal planted
        // next to the archive that names it.
        assert!(!recorded_in(dir.path()), "no folder is recorded as chosen");
    }

    /// A stored ZIP holding one file whose name is `name` as given, without
    /// the UTF-8 flag: `あ.txt` in CP932, which says too little to be
    /// detected and reads as `éá.txt` in CP437.
    fn legacy_zip(dir: &Path) -> PathBuf {
        let (name, data) = (b"\x82\xa0.txt", b"hiragana");
        let mut fixed = Vec::new();
        for v in [20u16, 0, 0, 0, 0x21] {
            fixed.extend_from_slice(&v.to_le_bytes());
        }
        fixed.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(name.len() as u16).to_le_bytes());
        fixed.extend_from_slice(&0u16.to_le_bytes());
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&fixed);
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        let start = out.len() as u32;
        let mut central = b"PK\x01\x02".to_vec();
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&fixed);
        central.extend_from_slice(&[0; 6]);
        central.extend_from_slice(&0x20u32.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(name);
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let path = dir.join("legacy.zip");
        fs::write(&path, out).unwrap();
        path
    }

    /// The rows dragged are names as the window read them, so the drag
    /// reads the archive's names the same way.
    #[test]
    fn a_drag_reads_names_in_the_encoding_picked() {
        state_dir();
        let dir = tempfile::tempdir().unwrap();
        let archive = legacy_zip(dir.path());
        let picked = Source {
            names: Some(NameEncoding::Cp932),
            ..source(&archive)
        };
        let work = dir.path().join(format!("{PREFIX}picked"));
        extract(&picked, &["あ.txt".into()], &work).unwrap();
        assert_eq!(
            fs::read(extracted(&work, Path::new("あ.txt"))).unwrap(),
            b"hiragana"
        );
        // Detected, the same row is CP437, and the Japanese one is no entry.
        let work = dir.path().join(format!("{PREFIX}detected"));
        assert!(extract(&source(&archive), &["あ.txt".into()], &work).is_err());
        let work = dir.path().join(format!("{PREFIX}detected-cp437"));
        extract(&source(&archive), &["éá.txt".into()], &work).unwrap();
        assert_eq!(
            fs::read(extracted(&work, Path::new("éá.txt"))).unwrap(),
            b"hiragana"
        );
    }

    #[test]
    fn a_drag_with_no_pick_keeps_valid_utf8_in_a_detected_zip() {
        state_dir();
        let dir = tempfile::tempdir().unwrap();
        // \xD6\xD0\xCE\xC4 is GBK for 中文 (triggers GBK detection).
        // \xC4\xBF\xC2\xBC is both valid UTF-8 ("Ŀ¼") and GBK ("目录").
        let gbk_dir: &[u8] = b"\xd6\xd0\xce\xc4/b.txt";
        let ambiguous: &[u8] = b"\xc4\xbf\xc2\xbc/a.txt";
        // Build with exact matching lengths (10 bytes each) so offsets stay intact.
        let mut raw = Vec::new();
        {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut raw));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.start_file("0123456789", opts).unwrap();
            std::io::Write::write_all(&mut w, b"gbk").unwrap();
            w.start_file("abcdefghij", opts).unwrap();
            std::io::Write::write_all(&mut w, b"amb").unwrap();
            w.finish().unwrap();
        }
        assert_eq!(gbk_dir.len(), 10);
        assert_eq!(ambiguous.len(), 10);
        for (old, new) in [(b"0123456789", gbk_dir), (b"abcdefghij", ambiguous)] {
            let mut replaced = 0;
            for i in 0..=raw.len() - old.len() {
                if &raw[i..i + old.len()] == old {
                    raw[i..i + old.len()].copy_from_slice(new);
                    replaced += 1;
                }
            }
            assert_eq!(replaced, 2);
        }
        let archive = dir.path().join("detected-gbk.zip");
        fs::write(&archive, raw).unwrap();

        let work = dir.path().join(format!("{PREFIX}auto"));
        extract(&source(&archive), &["Ŀ¼/a.txt".into()], &work).unwrap();
        assert_eq!(
            fs::read(extracted(&work, Path::new("Ŀ¼/a.txt"))).unwrap(),
            b"amb"
        );

        let explicit = Source {
            names: Some(NameEncoding::Gbk),
            ..source(&archive)
        };
        let work = dir.path().join(format!("{PREFIX}explicit"));
        extract(&explicit, &["目录/a.txt".into()], &work).unwrap();
        assert_eq!(
            fs::read(extracted(&work, Path::new("目录/a.txt"))).unwrap(),
            b"amb"
        );
    }

    #[test]
    fn a_journal_left_in_the_work_folder_is_not_resumed() {
        state_dir();
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let work = dir.path().join("work");
        extract(&source(&archive), &["game/readme.txt".into()], &work).unwrap();
        // As a run that crashed would leave it, with the entry still to do.
        let paths = Paths {
            archive: session::locate(&archive).unwrap().0,
            journal: work.join("journal"),
            tail: work.join("tail"),
            folders: work.join("folders"),
            stub: None,
            identity: None,
            state: [work.join("state-0"), work.join("state-1")],
        };
        let state = session::open(
            &paths.archive,
            &paths,
            Output::Computed(output(&work)),
            None,
            false,
            None,
            &Arc::new(Reads::default()),
        )
        .unwrap();
        let State::Fresh(job, out) = state else {
            panic!("nothing was left to resume");
        };
        fs::remove_dir_all(&out).unwrap();
        session::begin(&job, &paths, out, true, None).unwrap();
        let err = extract(&source(&archive), &["game/readme.txt".into()], &work).unwrap_err();
        assert!(err.to_string().contains("no record"), "{err:#}");
        assert!(work.join("journal").exists(), "the journal is left alone");
        assert!(!output(&work).exists(), "nothing was extracted");
    }

    #[test]
    fn a_promise_moves_the_entry_into_place_and_leaves_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let before = fs::read(&archive).unwrap();
        let dest_dir = dir.path().join("Desktop");
        fs::create_dir(&dest_dir).unwrap();
        let dest = dest_dir.join("data");
        write_promise(&source(&archive), Path::new("game/data"), &dest).unwrap();
        assert_eq!(fs::read(dest.join("1.bin")).unwrap(), vec![1; 10_000]);
        let names: Vec<_> = fs::read_dir(&dest_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["data"], "the hidden folder is gone");
        assert_eq!(fs::read(&archive).unwrap(), before);
        // Never over something already there.
        let err = write_promise(&source(&archive), Path::new("game/data"), &dest).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err:#}");
        assert_eq!(fs::read(dest.join("1.bin")).unwrap(), vec![1; 10_000]);
    }

    #[test]
    fn a_file_that_appears_after_the_extraction_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("extracted.txt");
        fs::write(&from, b"dragged\n").unwrap();
        // As if something wrote the path the Finder was promised while the
        // entry was being extracted.
        let dest = dir.path().join("promised.txt");
        fs::write(&dest, b"in the way\n").unwrap();
        let err = move_into_place(&from, &dest).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err:#}");
        assert_eq!(fs::read(&dest).unwrap(), b"in the way\n");
        assert_eq!(fs::read(&from).unwrap(), b"dragged\n");
    }

    #[test]
    fn a_drop_folder_left_by_a_process_gone_is_removed_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let records = dir.path().join("records");
        let dest = dir.path().join("Desktop");
        fs::create_dir(&dest).unwrap();
        let folder = |name: &str| {
            let work = dest.join(format!(".{PREFIX}{name}"));
            fs::create_dir_all(output(&work).join("game")).unwrap();
            fs::write(output(&work).join("game/big.bin"), b"partial").unwrap();
            fs::write(work.join("journal"), b"{}").unwrap();
            fs::write(work.join("tail.tmp"), b"").unwrap();
            work
        };
        // Left by a crash: the note's lock went with its process.
        let gone = folder("11-0");
        drop(Record::new(&records, "11-0", &gone).unwrap());
        // Still being extracted by a running process.
        let live = folder("12-0");
        let running = Record::new(&records, "12-0", &live).unwrap();
        // A note naming a folder that isn't the one it was made for.
        let other = folder("13-0");
        drop(Record::new(&records, "14-0", &other).unwrap());
        // The right name, but holding something an extraction never writes.
        let mixed = folder("15-0");
        fs::write(mixed.join("notes.txt"), b"mine").unwrap();
        drop(Record::new(&records, "15-0", &mixed).unwrap());
        let unrelated = dest.join("Photos");
        fs::create_dir(&unrelated).unwrap();
        drop(Record::new(&records, "16-0", &unrelated).unwrap());

        clean_drops_in(&records);
        assert!(!gone.exists(), "the crashed drop's folder is removed");
        assert!(!records.join("11-0").exists(), "and its note");
        assert!(live.exists(), "a running drop is left alone");
        assert!(other.exists(), "a folder of another name is left alone");
        assert!(mixed.exists(), "a folder with other files is left alone");
        assert!(unrelated.exists(), "a folder that isn't ours is left alone");
        for name in ["14-0", "15-0", "16-0"] {
            assert!(!records.join(name).exists(), "a note of no use goes");
        }
        // Once its drop is done, the running one cleans up after itself.
        fs::remove_dir_all(&live).unwrap();
        running.remove();
        assert!(!records.join("12-0").exists());
    }

    #[test]
    fn a_finished_drop_leaves_no_note() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let dest = dir.path().join("readme.txt");
        write_promise(&source(&archive), Path::new("game/readme.txt"), &dest).unwrap();
        let mine = format!("{}-", std::process::id());
        let left: Vec<_> = fs::read_dir(drop_records())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&mine))
            .filter(|e| {
                fs::read_to_string(e.path())
                    .is_ok_and(|t| t.contains(&*dir.path().to_string_lossy()))
            })
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn the_move_itself_never_replaces_what_is_at_the_drop_target() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("extracted");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a.txt"), b"dragged\n").unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"in the way\n").unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        for dest in [&file, &folder] {
            let err = crate::platform::rename_no_replace(&from, dest).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists, "{err}");
        }
        assert_eq!(fs::read(&file).unwrap(), b"in the way\n");
        assert_eq!(
            fs::read_dir(&folder).unwrap().count(),
            0,
            "the folder is untouched"
        );
        assert_eq!(fs::read(from.join("a.txt")).unwrap(), b"dragged\n");
        let dest = dir.path().join("free");
        crate::platform::rename_no_replace(&from, &dest).unwrap();
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"dragged\n");
        assert!(!from.exists());
    }

    #[test]
    fn an_entry_not_in_the_archive_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let work = dir.path().join("work");
        assert!(extract(&source(&archive), &["../outside".into()], &work).is_err());
        assert!(extract(&source(&archive), &["missing".into()], &work).is_err());
        assert!(!dir.path().join("outside").exists());
    }

    #[test]
    fn a_partially_extracted_archive_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let (_, beside) = session::locate(&archive).unwrap();
        fs::write(&beside.journal, b"{}").unwrap();
        let err = extract(&source(&archive), &["game".into()], &dir.path().join("w")).unwrap_err();
        assert!(err.to_string().contains("partially extracted"), "{err:#}");
        assert_eq!(fs::read(&beside.journal).unwrap(), b"{}");
    }

    #[test]
    fn stale_folders_go_and_recent_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join(format!("{PREFIX}1"));
        let preview = dir
            .path()
            .join(format!("{}1", crate::open_entry::PREVIEW_PREFIX));
        let active = dir
            .path()
            .join(format!("{}2", crate::open_entry::PREVIEW_PREFIX));
        let other = dir.path().join("unrelated");
        fs::create_dir(&stale).unwrap();
        fs::create_dir(&preview).unwrap();
        fs::create_dir(&active).unwrap();
        let active_lock = crate::open_entry::lock_preview(&active).unwrap();
        let readonly = preview.join("copy.txt");
        fs::write(&readonly, "temporary preview").unwrap();
        crate::platform::mark_preview_readonly(&readonly).unwrap();
        let nested_dir = preview.join("nested");
        fs::create_dir(&nested_dir).unwrap();
        let nested_readonly = nested_dir.join("inner.txt");
        fs::write(&nested_readonly, "nested preview").unwrap();
        crate::platform::mark_preview_readonly(&nested_readonly).unwrap();
        fs::create_dir(&other).unwrap();
        clean_stale_in(dir.path(), Duration::from_secs(3600));
        assert!(stale.exists(), "recent");
        assert!(preview.exists(), "recent preview");
        assert!(other.exists());
        clean_stale_in(dir.path(), Duration::ZERO);
        assert!(!stale.exists());
        assert!(
            !preview.exists(),
            "stale preview, including its read-only copy"
        );
        assert!(other.exists(), "only the app's folders go");
        assert!(active.exists(), "an older preview can still be open");
        drop(active_lock);
        clean_stale_in(dir.path(), Duration::ZERO);
        assert!(!active.exists(), "a preview left after exit is removable");
    }

    #[test]
    fn no_space_says_how_much_where_and_what_to_use_instead() {
        let temp = std::env::temp_dir();
        let work = temp.join(format!("{PREFIX}1")).join("0");
        let folder = temporary_location(&work);
        assert_eq!(folder, temp, "the app's own folders are left out");
        let err = NoSpace {
            needed: 3_000_000_000,
            free: 1_000_000_000,
            keep_free: 500_000_000,
            folder,
        };
        assert_eq!(err.short(), 2_500_000_000);
        let text = err.to_string();
        for part in [
            "3.0 GB free",
            // As the folder prints, which drops the separator the
            // system's temporary folder may end with.
            &format!("on the drive of {}, which has", err.folder.display()),
            "which has 1.0 GB with 500.0 MB kept free",
            "2.5 GB more is required",
            "Extract selected… writes straight to the destination without a temporary copy",
        ] {
            assert!(text.contains(part), "{part:?} in {text:?}");
        }
        // A Finder drop extracts next to where it goes.
        let dest = Path::new("Desktop");
        assert_eq!(
            temporary_location(&dest.join(format!(".{PREFIX}1-0"))),
            dest
        );
        let preview = temp.join(format!("{}x", crate::open_entry::PREVIEW_PREFIX));
        assert_eq!(temporary_location(&preview), temp);
    }

    #[test]
    fn a_drag_too_big_for_the_disk_is_refused_with_the_amounts() {
        state_dir();
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let work = dir.path().join(format!("{PREFIX}full"));
        let huge = Source {
            keep_free: u64::MAX / 4,
            ..source(&archive)
        };
        let err = extract(&huge, &["game".into()], &work).unwrap_err();
        let space = err.downcast_ref::<NoSpace>().expect("a NoSpace");
        assert_eq!(space.folder, dir.path());
        assert!(space.needed > 0 && space.short() > 0, "{space:?}");
        assert!(!output(&work).exists(), "nothing was extracted");
    }

    #[test]
    fn a_preview_says_why_the_entry_is_not_one_file() {
        use hatchzip_core::archive::Item;
        let item = |path: &str, kind| Item {
            path: path.into(),
            size: 0,
            kind,
            mode: None,
            mtime: None,
        };
        let entry = Path::new("a/b");
        let file = item("a/b", Kind::File);
        assert_eq!(not_one_file(entry, &[&file]), None);
        let says = |items: &[&Item]| not_one_file(entry, items).unwrap();
        assert_eq!(
            says(&[&item("a/b", Kind::Dir)]),
            "a/b is a folder; only a file can be opened"
        );
        assert_eq!(
            says(&[&item("a/b", Kind::Symlink)]),
            "a/b is a link; open the file it points to instead"
        );
        assert_eq!(says(&[]), "a/b is not a file in this archive");
        assert!(
            says(&[&file, &file]).starts_with("a/b matches 2 entries in the archive"),
            "{}",
            says(&[&file, &file])
        );
    }

    #[test]
    fn an_entry_missing_after_the_extraction_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there.txt");
        fs::write(&there, b"x").unwrap();
        missing(Path::new("there.txt"), &there).unwrap();
        let err = missing(Path::new("gone.txt"), &dir.path().join("gone.txt")).unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with("gone.txt is not in "), "{text}");
        assert!(text.contains("after its extraction ("), "{text}");
        assert!(text.contains("Extract selected…"), "{text}");
    }

    #[test]
    fn extracted_paths_use_the_systems_separators() {
        let work = Path::new("w");
        let mut expected = output(work);
        expected.push("a");
        expected.push("b.txt");
        assert_eq!(extracted(work, Path::new("a/b.txt")), expected);
    }
}
