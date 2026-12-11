//! An archive handed over as an open file, as Android hands over a picked
//! document. Nothing may open, read or delete a file by the name it was
//! given: each run renames the archive away right after opening it, and a
//! different file is put at the old name where it matters, so a single
//! access by name shows up as a wrong read or a lost decoy.
//!
//! Until the journal can tell that a file handed over is the one a run began
//! on, a held archive is only opened fresh and only extracted while it is
//! kept, with its progress files away from its name. The tests below check
//! that it works within those limits and is refused, untouched, outside them.
//!
//! The crash points abort the process, so those runs happen in a child: this
//! test binary run again with `HELD_CHILD` set, which only the `child` test
//! acts on.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output as ProcessOutput};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use hatchzip_core::archive::storage::Reads;
use hatchzip_core::engine::{Outcome, Progress, Run};
use hatchzip_core::journal::Paths;
use hatchzip_core::session::{self, Output, State};

type Files = BTreeMap<String, Vec<u8>>;

const DECOY: &[u8] = b"someone else's file, at the name the archive had";

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn files() -> Files {
    let mut files = Files::new();
    files.insert("data/big.bin".into(), noise(600_000, 1));
    files.insert("data/small.bin".into(), noise(40_000, 2));
    files.insert("notes/empty.txt".into(), Vec::new());
    for i in 0..12 {
        files.insert(
            format!("many/file{i:02}.txt"),
            noise(3_000 + i * 50, 10 + i as u64),
        );
    }
    files
}

fn zip_bytes(files: &Files) -> Vec<u8> {
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};
    let methods = [CompressionMethod::Stored, CompressionMethod::Deflated];
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (i, (name, data)) in files.iter().enumerate() {
        let opts = SimpleFileOptions::default().compression_method(methods[i % 2]);
        w.start_file(name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn tar_bytes(files: &Files) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        b.append_data(&mut h, name, data.as_slice()).unwrap();
    }
    b.into_inner().unwrap()
}

/// Where a test's archive is named, where it really is after the rename,
/// where its progress files go, and where it extracts to.
struct Layout {
    name: PathBuf,
    away: PathBuf,
    out: PathBuf,
    state: PathBuf,
    run: PathBuf,
}

impl Layout {
    fn new(root: &Path, file_name: &str) -> Self {
        fs::create_dir_all(root.join("elsewhere")).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        Self {
            name: root.join(file_name),
            away: root.join("elsewhere").join("renamed.bin"),
            out: root.join("out"),
            state: root.join("state"),
            run: root.join("run"),
        }
    }

    fn from_env(root: &Path) -> Self {
        Self::new(root, &std::env::var("HELD_NAME").unwrap())
    }

    /// Progress files in a folder of their own, as the app keeps them, where
    /// no extraction by path looks.
    fn paths(&self) -> Paths {
        Paths {
            archive: self.name.clone(),
            journal: self.run.join("journal"),
            tail: self.run.join("tail"),
            folders: self.run.join("folders"),
            stub: None,
        }
    }

    fn put_archive(&self, bytes: &[u8]) {
        fs::write(&self.name, bytes).unwrap();
    }
}

/// Opens the archive for reading and writing. The first time it is still
/// at its name, and is renamed away as soon as it is open; after that it is
/// only found where it was moved to.
fn open_and_move(l: &Layout) -> File {
    if l.away.exists() {
        return OpenOptions::new()
            .read(true)
            .write(true)
            .open(&l.away)
            .unwrap();
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&l.name)
        .unwrap();
    fs::rename(&l.name, &l.away).unwrap();
    file
}

fn open_held(
    file: &File,
    l: &Layout,
    paths: &Paths,
    output: Output,
    writable: bool,
) -> anyhow::Result<State> {
    let reads = Arc::new(Reads::default());
    session::open_held(file, &l.name, paths, output, None, writable, None, &reads)
}

/// Extracts the held archive, keeping it, or in place when `HELD_IN_PLACE`
/// is set.
fn run_held(l: &Layout) -> anyhow::Result<()> {
    let keep = std::env::var_os("HELD_IN_PLACE").is_none();
    let file = open_and_move(l);
    let paths = l.paths();
    let state = open_held(&file, l, &paths, Output::Named(l.out.clone()), true)?;
    let State::Fresh(job, out) = state else {
        anyhow::bail!("a held open was not fresh");
    };
    let plan = session::plan(&job, &out, false, 0, keep)?;
    anyhow::ensure!(plan.fits, "the test archive does not fit");
    let journal = session::begin(&job, &paths, out, keep, None)?;
    let stop = AtomicBool::new(false);
    let run = Run {
        job,
        journal,
        paths,
        stop: &stop,
        progress: Progress {
            on_bytes: Box::new(|_| {}),
            on_commit: Box::new(|_| {}),
        },
        keep_free: 0,
    };
    match run.execute()? {
        Outcome::Finished(_) => Ok(()),
        Outcome::Paused => anyhow::bail!("paused"),
    }
}

/// Opens the held archive only to look, with its progress files where a
/// run by path would look, and tries to begin an extraction from that.
fn begin_from_a_look(l: &Layout) -> anyhow::Result<()> {
    let file = open_and_move(l);
    let beside = Paths::for_archive(&l.name);
    let state = open_held(&file, l, &beside, Output::Named(l.out.clone()), false)?;
    let State::Fresh(job, out) = state else {
        anyhow::bail!("a held open was not fresh");
    };
    session::begin(&job, &beside, out, true, None)?;
    Ok(())
}

/// Not a test of its own: the body of the child process.
#[test]
fn child() {
    let Some(root) = std::env::var_os("HELD_CHILD") else {
        return;
    };
    let l = Layout::from_env(Path::new(&root));
    let ran = match std::env::var("HELD_MODE").as_deref() {
        Ok("begin-from-a-look") => begin_from_a_look(&l),
        _ => run_held(&l),
    };
    if let Err(e) = ran {
        println!("held run failed: {e:#}");
        std::process::exit(1);
    }
}

fn spawn(root: &Path, l: &Layout, env: &[(&str, &str)]) -> ProcessOutput {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env("HELD_CHILD", root)
        .env("HELD_NAME", l.name.file_name().unwrap())
        .env("HATCHZIP_STATE_DIR", &l.state)
        .env_remove("HATCHZIP_CRASH_AT")
        .env_remove("HATCHZIP_CRASH_AFTER")
        .env_remove("HELD_IN_PLACE")
        .env_remove("HELD_MODE");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn said(out: &ProcessOutput) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_ok(out: &ProcessOutput) {
    assert!(out.status.success(), "child failed:\n{}", said(out));
}

fn assert_tree(out: &Path, files: &Files) {
    for (name, data) in files {
        let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(got == *data, "{name} differs from its source");
    }
}

/// What a run by path would find next to the archive's name.
fn path_side_files(name: &Path) -> Vec<PathBuf> {
    [".hatchzip", ".hatchzip-tail", ".hatchzip-folders"]
        .iter()
        .map(|s| {
            let mut p = name.as_os_str().to_owned();
            p.push(s);
            PathBuf::from(p)
        })
        .filter(|p| p.exists())
        .collect()
}

/// Every file under `dir`, with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
            } else {
                all.insert(p.clone(), fs::read(&p).unwrap());
            }
        }
    }
    all
}

/// A held archive renamed away right after it was opened is extracted
/// through the open file, kept byte for byte, with nothing left by its name.
#[test]
fn a_held_zip_renamed_away_is_extracted_and_kept() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    l.put_archive(&bytes);
    assert_ok(&spawn(tmp.path(), &l, &[("HATCHZIP_BATCH_ENTRIES", "2")]));
    assert_tree(&l.out, &files);
    assert!(!l.name.exists(), "nothing may recreate the archive's name");
    assert_eq!(
        fs::read(&l.away).unwrap(),
        bytes,
        "the kept archive changed"
    );
    assert!(path_side_files(&l.name).is_empty());
    assert!(!l.paths().exists(), "progress files were left behind");
}

/// A held run killed mid-way leaves the archive as it was and its progress
/// where only it looks. Opening it again is refused with nothing touched,
/// since nothing can tell yet that the file handed over is the same one; and
/// an extraction by path of the file now at the old name never takes up the
/// held run's journal.
#[test]
fn a_crashed_held_run_is_refused_not_resumed() {
    let files = files();
    for point in ["after-extract", "after-journal", "mid-flush"] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        let bytes = zip_bytes(&files);
        l.put_archive(&bytes);
        let crashed = spawn(
            tmp.path(),
            &l,
            &[
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AT", point),
                ("HATCHZIP_CRASH_AFTER", "3"),
            ],
        );
        assert!(!crashed.status.success(), "{point} should have crashed");
        assert!(l.paths().exists(), "{point}: the journal is missing");
        assert_eq!(
            fs::read(&l.away).unwrap(),
            bytes,
            "{point}: archive changed"
        );

        fs::write(&l.name, DECOY).unwrap();
        let before = snapshot(tmp.path());
        let again = spawn(tmp.path(), &l, &[]);
        assert!(!again.status.success(), "{point}: a held run was resumed");
        assert!(
            said(&again).contains("cannot yet continue"),
            "{point}: unexpected refusal: {}",
            said(&again)
        );
        assert_eq!(
            snapshot(tmp.path()),
            before,
            "{point}: the refusal changed files"
        );
        assert!(path_side_files(&l.name).is_empty(), "{point}");

        // Only looking at it still works, and leaves the progress alone.
        let file = open_and_move(&l);
        let looked = open_held(&file, &l, &l.paths(), Output::Named(l.out.clone()), false);
        assert!(
            matches!(looked, Ok(State::Fresh(..))),
            "{point}: a look was refused"
        );
        drop((looked, file));
        assert_eq!(
            snapshot(tmp.path()),
            before,
            "{point}: the look changed files"
        );
    }
}

/// Extracting a held archive in place is refused before anything is written:
/// a crash would leave it cut with nothing able to continue it.
#[test]
fn a_held_archive_is_not_extracted_in_place() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    l.put_archive(&bytes);
    let refused = spawn(tmp.path(), &l, &[("HELD_IN_PLACE", "1")]);
    assert!(
        !refused.status.success(),
        "a held archive was extracted in place"
    );
    assert!(
        said(&refused).contains("only extract such an archive while keeping it"),
        "unexpected refusal: {}",
        said(&refused)
    );
    assert_eq!(fs::read(&l.away).unwrap(), bytes);
    assert!(!l.paths().exists());
    assert!(!l.out.exists() || fs::read_dir(&l.out).unwrap().next().is_none());
}

/// A held run's progress files must not be where a run by path looks, or
/// that run would take them up for whatever file is at the name; and a held
/// archive has no folder of its own to extract next to.
#[test]
fn a_held_open_needs_its_own_progress_folder_and_a_named_output() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let file = open_and_move(&l);
    let beside = Paths::for_archive(&l.name);
    let refused = open_held(&file, &l, &beside, Output::Named(l.out.clone()), true)
        .err()
        .expect("progress files next to the name were taken");
    assert!(format!("{refused:#}").contains("kept apart"), "{refused:#}");
    for (journal, tail, folders) in [
        ("a.zip.hatchzip", "tail", "folders"),
        ("journal", "a.zip.hatchzip-tail", "folders"),
        ("journal", "tail", "other.zip.HATCHZIP-FOLDERS"),
    ] {
        let named_like = Paths {
            journal: l.run.join(journal),
            tail: l.run.join(tail),
            folders: l.run.join(folders),
            ..l.paths()
        };
        assert!(
            open_held(&file, &l, &named_like, Output::Named(l.out.clone()), true).is_err(),
            "{journal} {tail} {folders} were taken"
        );
    }
    let refused = open_held(&file, &l, &l.paths(), Output::Default, true)
        .err()
        .expect("an output folder next to the name was taken");
    assert!(
        format!("{refused:#}").contains("name the folder"),
        "{refused:#}"
    );
    assert!(!beside.exists() && !l.paths().exists());
    // Looking needs a named folder too: none is worked out from the name.
    assert!(open_held(&file, &l, &beside, Output::Default, false).is_err());
    assert!(matches!(
        open_held(&file, &l, &beside, Output::Named(l.out.clone()), false),
        Ok(State::Fresh(..))
    ));
}

/// A held archive opened only to look was never checked for where its
/// progress files go, so no extraction begins from it: one that did could
/// write a journal next to the name, for whatever file is there to take up.
#[test]
fn no_extraction_begins_from_a_held_archive_opened_to_look() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    l.put_archive(&bytes);
    let refused = spawn(tmp.path(), &l, &[("HELD_MODE", "begin-from-a-look")]);
    assert!(!refused.status.success(), "an extraction began from a look");
    assert!(
        said(&refused).contains("opened only to look"),
        "unexpected refusal: {}",
        said(&refused)
    );
    assert!(path_side_files(&l.name).is_empty());
    assert!(snapshot(&l.state).is_empty(), "a record was written");
    assert_eq!(fs::read(&l.away).unwrap(), bytes);
}

/// A name that says the archive is one part of a split set is refused: the
/// other parts are only found by path, and extracting one alone would leave
/// the rest.
#[test]
fn a_held_volume_of_a_split_set_is_refused() {
    let files = files();
    for name in [
        "backup.tar.001",
        "backup.tar.002",
        "game.z01",
        "game.part1.rar",
        "game.part2.rar",
        "game.r00",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), name);
        let bytes = tar_bytes(&files);
        l.put_archive(&bytes);
        let file = open_and_move(&l);
        for writable in [false, true] {
            let refused = open_held(
                &file,
                &l,
                &l.paths(),
                Output::Named(l.out.clone()),
                writable,
            )
            .err()
            .unwrap_or_else(|| panic!("{name} was opened"));
            assert!(
                format!("{refused:#}").contains("part of a split archive"),
                "{name}: {refused:#}"
            );
        }
        assert_eq!(fs::read(&l.away).unwrap(), bytes);
    }
}

/// Checksum files are looked for next to an archive by its name. A held
/// archive's name is no place to look, so a manifest there is never read.
#[test]
fn a_held_archive_finds_no_checksum_file_by_its_name() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let file = open_and_move(&l);
    fs::write(
        tmp.path().join("a.zip.sha256"),
        format!("{}  a.zip\n", "0".repeat(64)),
    )
    .unwrap();
    fs::write(tmp.path().join("a.zip.sfv"), "a.zip 00000000\n").unwrap();
    let State::Fresh(job, _) =
        open_held(&file, &l, &l.paths(), Output::Named(l.out.clone()), false).unwrap()
    else {
        panic!("not fresh");
    };
    assert!(session::find_checksum_file(&job.storage).is_none());
    assert_eq!(session::check_sfv(&job.storage, &|| false).unwrap(), None);
}

/// A second run on the same held archive is refused while the first holds
/// it, as one by path would be: whether it was opened again or is a copy of
/// the same descriptor, which shares the first one's `flock`.
#[test]
fn a_held_archive_is_locked_while_open() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let paths = l.paths();
    let open = |file: &File| open_held(file, &l, &paths, Output::Named(l.out.clone()), true);
    let first = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&l.name)
        .unwrap();
    let held = open(&first).unwrap();
    for second in [
        first.try_clone().unwrap(),
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&l.name)
            .unwrap(),
    ] {
        let refused = open(&second).err().expect("a second run was let in");
        assert!(
            format!("{refused:#}").contains("in use"),
            "unexpected refusal: {refused:#}"
        );
    }
    drop(held);
    // The lock goes with the run, not with the caller's descriptor: another
    // program may lock the file again, and so may a copy of the first one.
    assert_lockable(&l.name);
    let again = first.try_clone().unwrap();
    assert!(open(&again).is_ok());
}

/// Whether a new opening of `path` can take a lock on all of it, which
/// fails while any run still holds the file.
fn assert_lockable(path: &Path) {
    let other = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    other
        .try_lock()
        .unwrap_or_else(|e| panic!("{} is still locked: {e:?}", path.display()));
}

/// A held open that fails after taking the lock, here on a file that is no
/// archive, lets go of it at once, though the caller keeps the file open.
#[test]
fn a_failed_held_open_lets_go_of_the_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&noise(10_000, 3));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&l.name)
        .unwrap();
    assert!(open_held(&file, &l, &l.paths(), Output::Named(l.out.clone()), true).is_err());
    assert_lockable(&l.name);
    drop(file);
}

/// A held archive opened only for reading can't be held for a run, and is
/// refused before anything is written.
#[test]
fn a_held_archive_opened_read_only_is_refused_for_writing() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let before = fs::read(&l.name).unwrap();
    let file = File::open(&l.name).unwrap();
    let paths = l.paths();
    let refused = open_held(&file, &l, &paths, Output::Named(l.out.clone()), true)
        .err()
        .expect("a read-only handle was taken for writing");
    assert!(
        format!("{refused:#}").contains("reading and writing"),
        "unexpected refusal: {refused:#}"
    );
    assert_eq!(fs::read(&l.name).unwrap(), before);
    assert!(!paths.exists());
    assert!(matches!(
        open_held(&file, &l, &paths, Output::Named(l.out.clone()), false),
        Ok(State::Fresh(..))
    ));
}

/// A handle opened for appending would put every write at the end, whatever
/// offset it names, so it is refused before anything is written.
#[test]
fn a_held_archive_opened_for_appending_is_refused() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let before = fs::read(&l.name).unwrap();
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .open(&l.name)
        .unwrap();
    let paths = l.paths();
    assert!(
        open_held(&file, &l, &paths, Output::Named(l.out.clone()), true).is_err(),
        "a handle opened for appending was taken"
    );
    assert_eq!(fs::read(&l.name).unwrap(), before);
    assert!(!paths.exists());
}

/// UnRAR opens archives only by name, so a held RAR is refused before
/// anything reads the file at that name, which may be someone else's.
#[test]
fn a_held_rar_is_refused() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/rar/rar5-extras/set.rar");
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "set.rar");
    fs::copy(&fixture, &l.away).unwrap();
    let before = fs::read(&l.away).unwrap();
    let file = open_and_move(&l);
    let paths = l.paths();
    for writable in [false, true] {
        let refused = open_held(&file, &l, &paths, Output::Named(l.out.clone()), writable)
            .err()
            .expect("a held RAR was opened");
        assert!(
            format!("{refused:#}").contains("only open by its path"),
            "unexpected refusal: {refused:#}"
        );
    }
    assert_eq!(fs::read(&l.away).unwrap(), before);
    assert!(!paths.exists());
}

/// What tells a file was written to: its length, its time of modification,
/// and on Unix its time of change.
fn times(path: &Path) -> (u64, std::time::SystemTime, Option<(i64, i64)>) {
    let meta = fs::metadata(path).unwrap();
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.ctime(), meta.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let changed = None;
    (meta.len(), meta.modified().unwrap(), changed)
}

/// A kept archive is not written to at all, not even with its own length:
/// a program still downloading it would lose what it wrote meanwhile, and
/// its times would say it changed.
#[test]
fn a_held_run_leaves_the_archive_times_alone() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    fs::write(&l.away, &bytes).unwrap();
    let before = times(&l.away);
    // Past the coarsest file time there is, so a write would show.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_ok(&spawn(tmp.path(), &l, &[]));
    assert_tree(&l.out, &files);
    assert_eq!(fs::read(&l.away).unwrap(), bytes);
    assert_eq!(times(&l.away), before, "the held archive was written to");
}

/// The archive itself and the run's own progress files are never a place to
/// extract to, even when the output folder holds them: a replaced file is
/// moved aside and deleted at the end, which would take the archive or the
/// journal with it. A held archive is told by what it is, not its name.
#[test]
fn a_held_archive_is_not_extracted_onto_itself_or_its_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let mut onto = Files::new();
    onto.insert("renamed.bin".into(), noise(1_000, 7));
    onto.insert("journal".into(), noise(1_000, 8));
    l.put_archive(&zip_bytes(&onto));
    let file = open_and_move(&l);
    let bytes = fs::read(&l.away).unwrap();
    // The archive sits in the output folder under the name of an entry.
    let folder = l.away.parent().unwrap().to_path_buf();
    let refused = open_held(&file, &l, &l.paths(), Output::Named(folder.clone()), true)
        .err()
        .expect("an extraction onto the archive itself was opened");
    assert!(
        format!("{refused:#}").contains("the archive's own files"),
        "unexpected refusal: {refused:#}"
    );
    // The journal would be at an entry's path in the output folder.
    let refused = open_held(&file, &l, &l.paths(), Output::Named(l.run.clone()), true)
        .err()
        .expect("an extraction onto its own journal was opened");
    assert!(
        format!("{refused:#}").contains("the archive's own files"),
        "unexpected refusal: {refused:#}"
    );
    assert_eq!(fs::read(&l.away).unwrap(), bytes);
    assert!(fs::read_dir(&l.run).unwrap().next().is_none());
}
