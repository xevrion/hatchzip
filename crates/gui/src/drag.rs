//! Dragging entries out of the contents tree into Explorer or the Finder.
//!
//! The entries are extracted the way "Extract selected…" extracts them: by
//! the engine, with the archive kept, so nothing here can change the archive
//! or write outside the folder it is given. What differs is where they go
//! and where the run keeps its journal: a drag never has a journal next to
//! the archive, so it can't be mistaken for a run to resume, and it never
//! starts while one is there.
//!
//! The platform code decides when the extraction runs. On Windows it is
//! when the button is released over a folder that takes the files, into a
//! folder of this process under the system's temporary folder, which the
//! file manager then copies from; those folders go when the app closes. On
//! macOS the Finder asks for each entry once it knows the folder, and the
//! entry is extracted next to it and moved into place.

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

/// The disk the entries would go to has no room for them.
#[derive(Debug)]
pub struct NoSpace;

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("there is not enough free space for the temporary extraction")
    }
}

impl std::error::Error for NoSpace {}

static BUSY: AtomicUsize = AtomicUsize::new(0);

/// Held while entries are being extracted for a drop.
struct Busy;

impl Busy {
    fn start() -> Self {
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

/// The folder this process extracts dragged entries into, under the system's
/// temporary folder.
fn root() -> PathBuf {
    std::env::temp_dir().join(format!("{PREFIX}{}", std::process::id()))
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
#[allow(dead_code)] // Only the platforms that extract before the drop use it.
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
    };
    let reads = Arc::new(Reads::default());
    // Read-only: no lock, so the window's own handle on it stays valid,
    // and nothing in it can be written. The folder is one this app worked
    // out, so it vouches for no journal; with this run's journal kept in
    // `work`, away from the archive, none is recorded as chosen either, and
    // one left in `work` by a crash is refused rather than resumed.
    // Only a preview can ask for a password. A drag uses the one the
    // window already has, without opening a dialog during a drop.
    let (state, _) = session::open_encrypted_noting(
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
            let archive_name = primary.file_name().unwrap_or_default().to_string_lossy();
            crate::password::ask(&archive_name, wrong)
        },
        |_, _| {},
    )?;
    let State::Fresh(job, out) = state else {
        bail!(
            "this archive is partially extracted. Resume or restore it first. Nothing was modified"
        );
    };
    if one_file {
        let mut selected = job.units.iter().flat_map(|unit| &unit.items);
        if !selected
            .next()
            .is_some_and(|item| item.path == entries[0] && matches!(item.kind, Kind::File))
            || selected.next().is_some()
        {
            bail!("the selection does not identify exactly one regular file");
        }
    }
    let plan = session::plan(&job, &out, false, source.keep_free, true)?;
    if !plan.fits {
        return Err(NoSpace.into());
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

/// Extracts the dragged entries into `work` and checks that each is where
/// the file manager was told it would be.
#[allow(dead_code)] // Only the platforms that extract before the drop use it.
pub fn extract_all(drag: &Drag, work: &Path) -> Result<()> {
    let entries: Vec<PathBuf> = drag.entries.iter().map(|e| e.path.clone()).collect();
    extract(&drag.source, &entries, work)?;
    for e in &drag.entries {
        let path = extracted(work, &e.path);
        if !path.exists() {
            bail!("{} was not extracted", e.path.display());
        }
    }
    Ok(())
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
    let work = parent.join(format!(
        ".{PREFIX}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = extract(source, &[entry.to_path_buf()], &work)
        .and_then(|_| move_into_place(&extracted(&work, entry), dest));
    let cleaned = fs::remove_dir_all(&work);
    // The extraction's error is the one to show: a failed cleanup usually
    // follows from it, and a hidden folder is not worth hiding it for.
    result?;
    cleaned.with_context(|| format!("removing {}", work.display()))
}

/// Moves an extracted entry into `dest`, refusing if something took the path
/// while the extraction ran. The Finder chooses the path before the request
/// reaches this process, and on macOS a rename replaces whatever is there
/// without a word, so the path is checked again right before the move.
fn move_into_place(from: &Path, dest: &Path) -> Result<()> {
    // A dangling symlink counts: moving over it would put a file where the
    // Finder is showing a link.
    if dest.symlink_metadata().is_ok() {
        bail!("{} already exists", dest.display());
    }
    fs::rename(from, dest)
        .with_context(|| format!("moving {} to {}", from.display(), dest.display()))
}

/// Removes this process's folder of dragged entries. Called when the app
/// closes: the file manager may still be copying from it until then.
pub fn cleanup() {
    let _ = fs::remove_dir_all(root());
}

/// Removes old temporary drag and preview folders left by an interrupted run.
pub fn clean_stale() {
    clean_stale_in(&std::env::temp_dir(), Duration::from_secs(24 * 60 * 60));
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
            let _ = fs::remove_dir_all(&path);
        }
    }
}

#[cfg(test)]
mod tests {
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
    fn state_dir() -> PathBuf {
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
    fn extracted_paths_use_the_systems_separators() {
        let work = Path::new("w");
        let mut expected = output(work);
        expected.push("a");
        expected.push("b.txt");
        assert_eq!(extracted(work, Path::new("a/b.txt")), expected);
    }
}
