//! An archive handed over as an open file, as Android hands over a picked
//! document. Nothing may open, read or delete a file by the name it was
//! given: each run renames the archive away right after opening it, and a
//! different file is put at the old name where it matters, so a single
//! access by name shows up as a wrong read or a lost decoy.
//!
//! A held run keeps its progress files in a folder of its own
//! (`Paths::held`), with a record of the file it began on. A later run is
//! handed a file and goes on only when that record says it is the same one:
//! file number, a length the run could have left, and the first bytes. The
//! device number is not compared, since Android's shared storage gives the
//! same file another one after a restart.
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
use hatchzip_core::engine::{self, Outcome, Progress, Run};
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
    // Past one read of the streaming loop (1 MiB), so a streamed entry
    // reaches resume points.
    files.insert("data/big.bin".into(), noise(2_600_000, 1));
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
        Paths::held(&self.name, &self.run)
    }

    fn put_archive(&self, bytes: &[u8]) {
        fs::write(&self.name, bytes).unwrap();
    }
}

/// Opens the archive for reading and writing. The first time it is still
/// at its name, and is renamed away as soon as it is open; after that it is
/// only found where it was moved to, unless `HELD_FILE` hands over another
/// file in its place.
fn open_and_move(l: &Layout) -> File {
    if let Some(other) = std::env::var_os("HELD_FILE") {
        return OpenOptions::new()
            .read(true)
            .write(true)
            .open(other)
            .unwrap();
    }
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
/// is set; or goes on with the extraction its progress files hold, as it
/// began.
fn run_held(l: &Layout) -> anyhow::Result<()> {
    let keep = std::env::var_os("HELD_IN_PLACE").is_none();
    let file = open_and_move(l);
    let paths = l.paths();
    let state = open_held(&file, l, &paths, Output::Named(l.out.clone()), true)?;
    let (job, journal) = match state {
        State::Fresh(job, out) => {
            let plan = session::plan(&job, &out, false, 0, keep)?;
            anyhow::ensure!(plan.fits, "the test archive does not fit");
            if std::env::var_os("HELD_VOUCH").is_some() {
                job.storage.vouch_file_numbers();
            }
            let replace = hatchzip_core::replace::Choices::default();
            let replace = std::env::var_os("HELD_REPLACE").map(|_| &replace);
            let journal = if std::env::var_os("HELD_LEAVE").is_some() {
                session::begin_leaving_archive(&job, &paths, out, replace)?
            } else {
                session::begin(&job, &paths, out, keep, replace)?
            };
            (job, journal)
        }
        State::Resume(job, journal) => {
            println!("resumed");
            session::clear_uncommitted(&job, &journal.output, None)?;
            (job, journal)
        }
        State::Orphan(mut journal) => {
            engine::finish_orphaned(&mut journal, &paths)?;
            println!("finished after the last commit");
            return Ok(());
        }
    };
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

/// The volumes of the split RAR in `dir`, in order.
#[cfg(feature = "rar")]
fn volumes(dir: &Path) -> Vec<PathBuf> {
    (1..=7)
        .map(|i| dir.join(format!("set.part{i}.rar")))
        .collect()
}

/// Extracts the split RAR in the layout's folder in place, or goes on with
/// that: handed over open, or by its path when `HELD_BY_PATH` is set.
#[cfg(feature = "rar")]
fn run_set(l: &Layout) -> anyhow::Result<()> {
    let names = volumes(l.name.parent().unwrap());
    let reads = Arc::new(Reads::default());
    let out = Output::Named(l.out.clone());
    let by_path = std::env::var_os("HELD_BY_PATH").is_some();
    let (state, paths) = if by_path {
        let (primary, paths) = session::locate(&l.name)?;
        let state = session::open(&primary, &paths, out, None, true, None, &reads)?;
        (state, paths)
    } else {
        let open = |p: &PathBuf| OpenOptions::new().read(true).write(true).open(p);
        let first = open(&names[0])?;
        let later = names[1..].iter().map(|p| open(p).ok()).collect();
        let paths = l.paths();
        let state =
            session::open_held_set(&first, later, &names, &paths, out, None, true, None, &reads)?;
        (state, paths)
    };
    let (job, journal) = match state {
        State::Fresh(job, out) => {
            if !by_path {
                job.storage.vouch_file_numbers();
            }
            let journal = session::begin(&job, &paths, out, false, None)?;
            (job, journal)
        }
        State::Resume(job, journal) => {
            session::clear_uncommitted(&job, &journal.output, None)?;
            (job, journal)
        }
        State::Orphan(_) => anyhow::bail!("nothing was left to extract"),
    };
    let run = Run {
        job,
        journal,
        paths,
        stop: &AtomicBool::new(false),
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

/// Gives back what is left of the held archive.
fn restore_held(l: &Layout) -> anyhow::Result<()> {
    let file = open_and_move(l);
    let restored = hatchzip_core::restore::restore_held(&file, &l.name, &l.paths())?;
    println!("restored {} entries", restored.entries);
    Ok(())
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
    // The app, which deletes the archive itself and says so.
    if std::env::var_os("HELD_LEAVE").is_some() {
        session::front_end_deletes_archives();
    }
    let ran = match std::env::var("HELD_MODE").as_deref() {
        Ok("begin-from-a-look") => begin_from_a_look(&l),
        Ok("restore") => restore_held(&l),
        #[cfg(feature = "rar")]
        Ok("set") => run_set(&l),
        #[cfg(feature = "rar")]
        Ok("restore-set-by-path") => {
            hatchzip_core::restore::restore(&l.name, None).map(|_| println!("restored"))
        }
        Ok("finish-emptied") => {
            let file = open_and_move(&l);
            engine::finish_emptied_held(&l.paths(), &file)
        }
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
        .env_remove("HELD_FILE")
        .env_remove("HELD_VOUCH")
        .env_remove("HELD_REPLACE")
        .env_remove("HELD_LEAVE")
        .env_remove("HELD_BY_PATH")
        .env_remove("HATCHZIP_HELD_FILE_NUMBERS")
        .env_remove("HATCHZIP_HELD_CUT_FAILS")
        .env_remove("HATCHZIP_HELD_CHANGE_AFTER_CHECK")
        .env_remove("HATCHZIP_STREAM_STEP")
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

/// Runs the held extraction in children that crash at `point` each time,
/// until one gets to the end, and returns what each said. A decoy at the
/// archive's old name must come through untouched.
fn crash_until_done(root: &Path, l: &Layout, env: &[(&str, &str)], point: &str) -> Vec<String> {
    let mut said_all = Vec::new();
    for _ in 0..200 {
        let mut with = env.to_vec();
        with.push(("HATCHZIP_CRASH_AT", point));
        let out = spawn(root, l, &with);
        if !l.name.exists() {
            fs::write(&l.name, DECOY).unwrap();
        }
        said_all.push(said(&out));
        if out.status.success() {
            return said_all;
        }
        assert!(
            !said(&out).contains("held run failed"),
            "{point}: a run failed instead of crashing:\n{}",
            said(&out)
        );
        assert!(path_side_files(&l.name).is_empty(), "{point}");
    }
    panic!("{point}: the extraction never finished");
}

/// Hands the archive over the first time, renamed away at once. The name
/// gets a decoy, which no later run may touch.
fn first_run(root: &Path, l: &Layout, env: &[(&str, &str)]) -> ProcessOutput {
    let out = spawn(root, l, env);
    fs::write(&l.name, DECOY).unwrap();
    out
}

fn assert_emptied(l: &Layout, point: &str) {
    assert_finished(l, point, true);
}

/// The run is over: no progress files, nothing by the name. `emptied` says
/// whether the run that ended it got to empty the archive itself.
fn assert_finished(l: &Layout, point: &str, emptied: bool) {
    if emptied {
        assert_eq!(
            fs::metadata(&l.away).unwrap().len(),
            0,
            "{point}: the held archive was not emptied"
        );
    }
    assert!(!l.paths().any_exist(), "{point}: progress files were left");
    assert_eq!(
        fs::read(&l.name).unwrap(),
        DECOY,
        "{point}: the decoy changed"
    );
    assert!(path_side_files(&l.name).is_empty(), "{point}");
}

/// A held archive is extracted in place: truncated and punched through the
/// open file, then emptied through it, never deleted by name.
#[test]
fn a_held_archive_is_extracted_in_place() {
    let files = files();
    for (name, bytes) in [("a.zip", zip_bytes(&files)), ("a.tar", tar_bytes(&files))] {
        for stream in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let l = Layout::new(tmp.path(), name);
            l.put_archive(&bytes);
            let mut env = vec![("HATCHZIP_BATCH_ENTRIES", "2"), ("HELD_IN_PLACE", "1")];
            if stream {
                env.push(("HATCHZIP_STREAM_STEP", "65536"));
            }
            assert_ok(&first_run(tmp.path(), &l, &env));
            assert_tree(&l.out, &files);
            assert_emptied(&l, name);
        }
    }
}

/// A held run killed again and again, at every commit step, is taken up by
/// the next run handed the same file, in place, until it is done: the
/// output is whole and the archive emptied. Crashing right after each
/// journal save also leaves a run whose last commit is journaled and whose
/// archive is not yet emptied, which the next run finishes.
#[test]
fn a_crashed_held_run_resumes_in_place() {
    let files = files();
    let points = [
        ("after-extract", "2", false),
        ("after-journal", "0", false),
        ("mid-flush", "2", false),
        ("before-flush", "2", false),
        ("stream-after-journal", "1", true),
        ("stream-after-punch", "1", true),
    ];
    for (name, bytes) in [("a.zip", zip_bytes(&files)), ("a.tar", tar_bytes(&files))] {
        for (point, after, stream) in points {
            let tmp = tempfile::tempdir().unwrap();
            let l = Layout::new(tmp.path(), name);
            l.put_archive(&bytes);
            let mut env = vec![
                ("HATCHZIP_BATCH_ENTRIES", "1"),
                ("HATCHZIP_CRASH_AFTER", after),
                ("HELD_IN_PLACE", "1"),
            ];
            if stream {
                env.push(("HATCHZIP_STREAM_STEP", "65536"));
            }
            let said_all = crash_until_done(tmp.path(), &l, &env, point);
            assert!(said_all.len() > 1, "{name} {point}: the run never crashed");
            assert!(
                said_all.iter().any(|s| s.contains("resumed")),
                "{name} {point}: no run was resumed"
            );
            if point == "after-journal" {
                assert!(
                    said_all
                        .iter()
                        .any(|s| s.contains("finished after the last commit")),
                    "{name} {point}: no run finished after the last commit"
                );
            }
            assert_tree(&l.out, &files);
            // A run that got past its last commit is finished without
            // touching the archive again; the front end deletes it.
            let finished = said_all
                .last()
                .unwrap()
                .contains("finished after the last commit");
            assert_finished(&l, point, !finished);
        }
    }
}

/// A held run that keeps the archive is taken up the same way, and the
/// archive comes through byte for byte.
#[test]
fn a_crashed_kept_held_run_resumes() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    l.put_archive(&bytes);
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AFTER", "2"),
    ];
    let said_all = crash_until_done(tmp.path(), &l, &env, "after-journal");
    assert!(said_all.iter().any(|s| s.contains("resumed")));
    assert_tree(&l.out, &files);
    assert_eq!(
        fs::read(&l.away).unwrap(),
        bytes,
        "the kept archive changed"
    );
    assert!(!l.paths().any_exist());
    assert_eq!(fs::read(&l.name).unwrap(), DECOY);
}

/// Crashes a held in-place run of a ZIP after its third commit, leaving
/// part of the archive cut away and a journal to take up.
fn crashed_in_place(root: &Path, l: &Layout, bytes: &[u8]) {
    l.put_archive(bytes);
    let crashed = first_run(
        root,
        l,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
            ("HELD_IN_PLACE", "1"),
        ],
    );
    assert!(!crashed.status.success(), "the run did not crash");
    assert!(l.paths().exists(), "the journal is missing");
    let left = fs::metadata(&l.away).unwrap().len();
    assert!(
        0 < left && left < bytes.len() as u64,
        "the crashed run cut nothing, or everything"
    );
}

/// Hands `file` over to take up the crashed run, and checks it is refused
/// for `why` with nothing on disk changed.
fn assert_refused(root: &Path, l: &Layout, file: &Path, why: &str) {
    let before = snapshot(root);
    let refused = spawn(root, l, &[("HELD_FILE", file.to_str().unwrap())]);
    assert!(
        !refused.status.success(),
        "{why}: the run was taken up:\n{}",
        said(&refused)
    );
    assert!(
        said(&refused).contains("is not the file this extraction began on")
            && said(&refused).contains(why),
        "unexpected refusal for {why}: {}",
        said(&refused)
    );
    assert_eq!(snapshot(root), before, "{why}: the refusal changed files");
}

/// The run then goes on with the file it began on.
fn assert_resumes(root: &Path, l: &Layout, files: &Files) {
    let done = spawn(root, l, &[]);
    assert_ok(&done);
    assert!(said(&done).contains("resumed"), "{}", said(&done));
    assert_tree(&l.out, files);
    assert_emptied(l, "resume");
}

/// Another file with the same bytes is not the archive: it has another file
/// number, and a run taken up on it would cut a file that may be someone's
/// copy.
#[test]
fn a_held_run_handed_another_file_number_is_refused() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let copy = tmp.path().join("elsewhere").join("copy.bin");
    fs::copy(&l.away, &copy).unwrap();
    assert_refused(tmp.path(), &l, &copy, "its file number is");
    fs::remove_file(&copy).unwrap();
    assert_resumes(tmp.path(), &l, &files);
}

/// The archive is never longer than it began, nor shorter than the journal
/// left it: anything else was changed by another program since.
#[test]
fn a_held_run_handed_a_file_of_another_length_is_refused() {
    let files = files();
    let bytes = zip_bytes(&files);
    for grow in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        crashed_in_place(tmp.path(), &l, &bytes);
        let left = fs::metadata(&l.away).unwrap().len();
        let f = OpenOptions::new().write(true).open(&l.away).unwrap();
        if grow {
            f.set_len(bytes.len() as u64 + 1).unwrap();
        } else {
            f.set_len(1).unwrap();
        }
        drop(f);
        assert_refused(tmp.path(), &l, &l.away.clone(), "its length is");
        if grow {
            // Cut back to what the crash left, it is the archive again.
            OpenOptions::new()
                .write(true)
                .open(&l.away)
                .unwrap()
                .set_len(left)
                .unwrap();
            assert_resumes(tmp.path(), &l, &files);
        }
    }
}

/// The same file with other bytes at its start, written over by another
/// program since, is not the archive either: the bytes left are not what
/// the run would extract.
#[test]
fn a_held_run_handed_a_file_with_other_first_bytes_is_refused() {
    let files = files();
    let bytes = zip_bytes(&files);
    // In the prefix kept whole, and past it, where only a fingerprint says.
    for at in [0u64, 200] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        crashed_in_place(tmp.path(), &l, &bytes);
        let flip = |l: &Layout| {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&l.away)
                .unwrap();
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(at)).unwrap();
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0xff;
            f.seek(SeekFrom::Start(at)).unwrap();
            f.write_all(&b).unwrap();
        };
        flip(&l);
        assert_refused(tmp.path(), &l, &l.away.clone(), "its first bytes");
        flip(&l);
        assert_resumes(tmp.path(), &l, &files);
    }
}

/// A file whose device number is not the one recorded is still the
/// archive, when everything else matches: Android's shared storage gives a
/// file another one after a restart. The record of the device is changed
/// here, which is the same as the device changing.
#[test]
fn a_held_run_resumes_when_only_the_device_number_changed() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let at = l.paths().identity.unwrap();
    let mut identity: serde_json::Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    let dev = &mut identity["volume"];
    let other = dev.as_u64().expect("the device number is recorded") + 1;
    *dev = other.into();
    fs::write(&at, serde_json::to_vec(&identity).unwrap()).unwrap();
    assert_resumes(tmp.path(), &l, &files);
}

fn gz_bytes(files: &Files) -> Vec<u8> {
    use flate2::write::GzEncoder;
    // Not level 1, which zlib-rs writes as one deflate block: a stream
    // resumes only at block ends.
    let mut gz = GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar_bytes(files)).unwrap();
    gz.finish().unwrap()
}

fn journal_json(l: &Layout) -> serde_json::Value {
    serde_json::from_slice(&fs::read(l.paths().journal).unwrap()).unwrap()
}

fn identity_json(l: &Layout) -> serde_json::Value {
    serde_json::from_slice(&fs::read(l.paths().identity.unwrap()).unwrap()).unwrap()
}

fn flip(path: &Path, at: u64) {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(at)).unwrap();
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0xff;
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&b).unwrap();
}

/// Another version of the file that shares the archive's start is not the
/// archive: the bytes just below the cut, sampled at each commit, differ.
#[test]
fn a_held_run_handed_a_file_changed_below_the_cut_is_refused() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let committed = journal_json(&l)["committed_len"].as_u64().unwrap();
    // Past what the prefix's fingerprints cover.
    assert!(committed > 70_000, "the crash left too little: {committed}");
    flip(&l.away, committed - 1);
    assert_refused(tmp.path(), &l, &l.away.clone(), "its bytes at");
    flip(&l.away, committed - 1);
    assert_resumes(tmp.path(), &l, &files);
}

/// A compressed tar is one stream from its first byte, so once its start
/// is freed the prefix says nothing: the sample just past the resume point
/// is what tells the archive from another file. The run is taken up again
/// and again until done.
#[test]
fn a_crashed_held_tar_gz_resumes_and_refuses_another_file() {
    let files = files();
    let bytes = gz_bytes(&files);
    let stream = [
        ("HATCHZIP_STREAM_STEP", "1024"),
        ("HELD_IN_PLACE", "1"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ];

    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.tar.gz");
    l.put_archive(&bytes);
    let said_all = crash_until_done(tmp.path(), &l, &stream, "stream-after-journal");
    assert!(
        said_all.len() > 2,
        "the stream crashed {} times",
        said_all.len() - 1
    );
    assert!(said_all.iter().any(|s| s.contains("resumed")));
    assert_tree(&l.out, &files);
    assert_emptied(&l, "tar.gz");

    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.tar.gz");
    l.put_archive(&bytes);
    let mut env = stream.to_vec();
    env.push(("HATCHZIP_CRASH_AT", "stream-after-journal"));
    assert!(!first_run(tmp.path(), &l, &env).status.success());
    let journal = journal_json(&l);
    assert_eq!(
        journal["resume"]["unit"].as_u64(),
        Some(0),
        "the stream does not start the archive: {journal}"
    );
    let near = identity_json(&l)["near"]["at"].as_u64().expect("no sample");
    flip(&l.away, near);
    assert_refused(tmp.path(), &l, &l.away.clone(), "its bytes at");
    flip(&l.away, near);
    assert_resumes(tmp.path(), &l, &files);
}

/// The file is checked again once the run holds it locked, before anything
/// is cut: here it changes between the two checks, as another run cutting it
/// would change it, and the run, the restore alike, stops with nothing cut.
#[test]
fn a_held_file_changed_before_the_lock_is_refused_under_it() {
    let files = files();
    for mode in ["extract", "restore"] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
        let len = fs::metadata(&l.away).unwrap().len();
        let journal = fs::read(l.paths().journal).unwrap();
        let out = snapshot(&l.out);
        let refused = spawn(
            tmp.path(),
            &l,
            &[
                ("HATCHZIP_HELD_CHANGE_AFTER_CHECK", "0"),
                ("HELD_MODE", mode),
            ],
        );
        assert!(
            !refused.status.success(),
            "{mode}: went on:\n{}",
            said(&refused)
        );
        assert!(
            said(&refused).contains("its first bytes"),
            "{mode}: unexpected refusal: {}",
            said(&refused)
        );
        assert_eq!(fs::metadata(&l.away).unwrap().len(), len, "{mode}: cut");
        assert_eq!(fs::read(l.paths().journal).unwrap(), journal, "{mode}");
        assert_eq!(snapshot(&l.out), out, "{mode}: the output changed");
        flip(&l.away, 0);
        assert_resumes(tmp.path(), &l, &files);
    }
}

/// The journal and the identity record are read again under the lock too:
/// another run may have moved the journal on since they were loaded, and
/// the file is then cut to what that journal says, not this one.
#[test]
fn a_held_journal_moved_on_before_the_lock_is_refused_under_it() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let len = fs::metadata(&l.away).unwrap().len();
    let committed = journal_json(&l)["committed_len"].as_u64().unwrap();
    let refused = spawn(
        tmp.path(),
        &l,
        &[("HATCHZIP_HELD_CHANGE_AFTER_CHECK", "journal")],
    );
    assert!(!refused.status.success(), "went on:\n{}", said(&refused));
    assert!(
        said(&refused).contains("changed while it was being opened"),
        "{}",
        said(&refused)
    );
    assert_eq!(fs::metadata(&l.away).unwrap().len(), len, "cut");
    let mut journal = journal_json(&l);
    journal["committed_len"] = committed.into();
    fs::write(l.paths().journal, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert_resumes(tmp.path(), &l, &files);
}

/// Crashes a held in-place ZIP run right after each journal save until the
/// journal says every unit is out, which leaves the archive not yet emptied.
fn crashed_after_the_last_commit(root: &Path, l: &Layout, bytes: &[u8]) {
    crashed_after_the_last_commit_of(root, l, bytes, true);
}

fn crashed_after_the_last_commit_of(root: &Path, l: &Layout, bytes: &[u8], in_place: bool) {
    l.put_archive(bytes);
    let mut env = vec![
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    if in_place {
        env.push(("HELD_IN_PLACE", "1"));
    }
    for _ in 0..100 {
        let out = spawn(root, l, &env);
        if !l.name.exists() {
            fs::write(&l.name, DECOY).unwrap();
        }
        assert!(!out.status.success(), "the run finished:\n{}", said(&out));
        if journal_json(l)["done"] == serde_json::Value::Bool(true) {
            return;
        }
    }
    panic!("the journal never got to its last commit");
}

/// Past its last commit a held run is finished without cutting or emptying
/// the archive, whatever file it is handed: nothing is left of the archive
/// to tell it from another file closely enough. Another file is still
/// refused, and left alone.
#[test]
fn a_held_run_past_its_last_commit_is_finished_without_cutting() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_after_the_last_commit(tmp.path(), &l, &zip_bytes(&files));
    let left = fs::read(&l.away).unwrap();

    let other = tmp.path().join("elsewhere").join("other.bin");
    fs::write(&other, &left).unwrap();
    assert_refused(tmp.path(), &l, &other, "its file number is");
    assert_eq!(fs::read(&other).unwrap(), left, "another file was changed");
    fs::remove_file(&other).unwrap();

    let done = spawn(tmp.path(), &l, &[]);
    assert_ok(&done);
    assert!(
        said(&done).contains("finished after the last commit"),
        "{}",
        said(&done)
    );
    assert_eq!(
        fs::read(&l.away).unwrap(),
        left,
        "the finish changed the archive"
    );
    assert_tree(&l.out, &files);
    assert_finished(&l, "done", false);
}

/// A crashed held run gives back what is left of the archive through the
/// file it began on: a ZIP of the entries still to do, which any tool
/// opens, and nothing left of the run.
#[test]
fn a_held_run_is_restored() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    crashed_in_place(tmp.path(), &l, &bytes);
    let copy = tmp.path().join("elsewhere").join("copy.bin");
    fs::copy(&l.away, &copy).unwrap();
    let before = snapshot(tmp.path());
    let refused = spawn(
        tmp.path(),
        &l,
        &[
            ("HELD_MODE", "restore"),
            ("HELD_FILE", copy.to_str().unwrap()),
        ],
    );
    assert!(!refused.status.success(), "another file was restored");
    assert!(
        said(&refused).contains("its file number is"),
        "{}",
        said(&refused)
    );
    assert_eq!(snapshot(tmp.path()), before);
    fs::remove_file(&copy).unwrap();

    assert_ok(&spawn(tmp.path(), &l, &[("HELD_MODE", "restore")]));
    assert!(!l.paths().any_exist(), "progress files were left");
    assert_eq!(fs::read(&l.name).unwrap(), DECOY);
    let mut zip = zip::ZipArchive::new(File::open(&l.away).unwrap()).unwrap();
    let mut back = 0;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let name = entry.name().unwrap().to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
        assert_eq!(files[&name], data, "{name} came back wrong");
        assert!(!l.out.join(&name).exists(), "{name} is in both");
        back += 1;
    }
    assert!(back > 0 && back < files.len(), "{back} entries came back");
    for name in files.keys() {
        if !l.out.join(name).exists() {
            assert!(zip.by_name(name).is_ok(), "{name} is lost");
        }
    }
}

/// A held run whose archive can't be handed over again has its progress
/// dropped. The files already out stay, and nothing else is touched.
#[test]
fn a_leftover_held_journal_is_discarded() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let archive = fs::read(&l.away).unwrap();
    let out = snapshot(&l.out);
    assert!(!out.is_empty());
    assert!(session::discard_held(&Paths::for_archive(&l.name)).is_err());
    session::discard_held(&l.paths()).unwrap();
    assert!(!l.paths().any_exist());
    assert_eq!(fs::read(&l.away).unwrap(), archive);
    assert_eq!(snapshot(&l.out), out);
    assert_eq!(fs::read(&l.name).unwrap(), DECOY);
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

/// A held archive opened only for reading (a document another app shared)
/// is held for a run that keeps it, never for one in place: that is refused
/// before anything is written.
#[test]
fn a_held_archive_opened_read_only_is_only_kept() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let before = fs::read(&l.name).unwrap();
    let file = File::open(&l.name).unwrap();
    let paths = l.paths();
    let Ok(State::Fresh(job, out)) =
        open_held(&file, &l, &paths, Output::Named(l.out.clone()), true)
    else {
        panic!("a read-only handle was not taken for a kept run");
    };
    let why = job.in_place_refusal().expect("offered in place read only");
    assert!(why.contains("so it is kept"), "unexpected reason: {why}");
    let refused = session::begin(&job, &paths, out, false, None)
        .err()
        .expect("began in place through a read-only handle");
    assert!(
        // begin's own refusal, not something later that also mentions it.
        format!("{refused:#}").contains("can't be cut through a handle that only reads"),
        "unexpected refusal: {refused:#}"
    );
    assert_eq!(fs::read(&l.name).unwrap(), before);
    assert!(!paths.exists());
    drop(job);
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

/// A held RAR is read by UnRAR through the handle, never by its name, which
/// may be someone else's file by now: here nothing is at the name at all.
/// A build without UnRAR, or one whose UnRAR takes only paths (Windows),
/// refuses it before anything is touched.
#[test]
fn a_held_rar_is_read_through_its_handle() {
    use hatchzip_core::archive::{RAR_HELD, RAR_SUPPORTED};
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/rar/rar5-extras/set.rar");
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "set.rar");
    fs::copy(&fixture, &l.away).unwrap();
    let before = fs::read(&l.away).unwrap();
    if RAR_SUPPORTED && RAR_HELD {
        // Kept, as run_held extracts without HELD_IN_PLACE.
        run_held(&l).unwrap();
        assert!(!l.name.exists());
        assert_eq!(fs::read(&l.away).unwrap(), before);
        assert_eq!(
            fs::read(l.out.join("game/config/settings.ini")).unwrap(),
            b"volume=7\n".repeat(2_000)
        );
        return;
    }
    let file = open_and_move(&l);
    let paths = l.paths();
    let expected = if RAR_SUPPORTED {
        "only open by its path"
    } else {
        "does not include RAR support"
    };
    for writable in [false, true] {
        let refused = open_held(&file, &l, &paths, Output::Named(l.out.clone()), writable)
            .err()
            .expect("a held RAR was opened");
        assert!(
            format!("{refused:#}").contains(expected),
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
    // Only the run folder's lock, which a writable open takes first.
    let left: Vec<_> = fs::read_dir(&l.run)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["lock"], "progress files were written");

    // Nor onto the names they are written through, and only those.
    for (entry, refused) in [
        ("tail.tmp", true),
        ("identity.tmp", true),
        ("journalist.txt", false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        let mut onto = Files::new();
        onto.insert(entry.into(), noise(1_000, 9));
        l.put_archive(&zip_bytes(&onto));
        let file = open_and_move(&l);
        let opened = open_held(&file, &l, &l.paths(), Output::Named(l.run.clone()), true);
        match refused {
            true => assert!(
                opened
                    .err()
                    .is_some_and(|e| format!("{e:#}").contains("the archive's own files")),
                "{entry} was opened"
            ),
            false => assert!(opened.is_ok(), "{entry} was refused"),
        }
    }
}

/// The offsets the units of a ZIP start at, lowest first.
fn zip_starts(bytes: &[u8]) -> Vec<u64> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let mut starts: Vec<u64> = (0..z.len())
        .map(|i| z.by_index_raw(i).unwrap().header_start())
        .collect();
    starts.sort_unstable();
    starts
}

/// The last commit has nothing near the cut left to sample, as with a ZIP
/// whose first entry starts it. Killed between the record and the journal
/// save it goes before, the run left the journal before it, which still
/// needs the sample it had: a file changed just below that cut is refused.
#[test]
fn the_sample_before_the_last_commit_stands_until_it_lands() {
    let files = files();
    let bytes = zip_bytes(&files);
    let starts = zip_starts(&bytes);
    assert_eq!(starts[0], 0);
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&bytes);
    // One commit a run, until only the first entry is left.
    let one = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "held-noted"),
        ("HATCHZIP_CRASH_AFTER", "1"),
        ("HELD_IN_PLACE", "1"),
    ];
    for _ in 0..100 {
        let out = spawn(tmp.path(), &l, &one);
        if !l.name.exists() {
            fs::write(&l.name, DECOY).unwrap();
        }
        assert!(!out.status.success(), "the run finished:\n{}", said(&out));
        if journal_json(&l)["committed_len"].as_u64() == Some(starts[1]) {
            break;
        }
    }
    assert_eq!(journal_json(&l)["committed_len"].as_u64(), Some(starts[1]));
    let last = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "held-noted"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    assert!(!spawn(tmp.path(), &l, &last).status.success());
    assert_eq!(journal_json(&l)["done"], serde_json::Value::Null);
    let below = starts[1] - 1;
    assert!(below > 70_000, "past the prefix's fingerprints");
    flip(&l.away, below);
    assert_refused(tmp.path(), &l, &l.away.clone(), "its bytes at");
    flip(&l.away, below);
    assert_resumes(tmp.path(), &l, &files);
}

/// A second name for the archive would be cut with it: a run taken up is
/// refused while the archive has one, and goes on once it is gone.
#[test]
fn a_held_run_handed_a_hard_linked_archive_is_refused() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let link = tmp.path().join("elsewhere").join("second-name.bin");
    fs::hard_link(&l.away, &link).unwrap();
    assert_refused(tmp.path(), &l, &l.away.clone(), "another hard link");
    fs::remove_file(&link).unwrap();
    assert_resumes(tmp.path(), &l, &files);
}

/// Where file numbers may change after a remount, a run taken up could
/// never tell its archive again, so nothing is extracted in place there,
/// nor where the file system can't say, unless the front end vouches for
/// the storage. Keeping the archive is always allowed.
#[test]
fn a_held_archive_is_extracted_in_place_only_where_file_numbers_last() {
    let files = files();
    let bytes = zip_bytes(&files);
    for (numbers, vouch, in_place, expected) in [
        ("lost", false, true, Some("FAT or exFAT")),
        ("lost", true, true, Some("FAT or exFAT")),
        ("unknown", false, true, Some("does not say")),
        ("unknown", true, true, None),
        ("lost", false, false, None),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        l.put_archive(&bytes);
        let mut env = vec![("HATCHZIP_HELD_FILE_NUMBERS", numbers)];
        if vouch {
            env.push(("HELD_VOUCH", "1"));
        }
        if in_place {
            env.push(("HELD_IN_PLACE", "1"));
        }
        let out = spawn(tmp.path(), &l, &env);
        let case = format!("{numbers} vouched={vouch} in_place={in_place}");
        match expected {
            Some(why) => {
                assert!(!out.status.success(), "{case}: extracted");
                assert!(said(&out).contains(why), "{case}: {}", said(&out));
                assert_eq!(fs::read(&l.away).unwrap(), bytes, "{case}: changed");
                assert!(!l.paths().any_exist(), "{case}: progress written");
            }
            None => {
                assert_ok(&out);
                assert_tree(&l.out, &files);
            }
        }
    }
}

/// A handle that is refused the cut is found out before anything is
/// recorded; a kept archive is never asked, since it is never written to.
#[test]
fn a_held_archive_that_cannot_be_cut_is_refused_before_anything() {
    let files = files();
    let bytes = zip_bytes(&files);
    for in_place in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.zip");
        l.put_archive(&bytes);
        let mut env = vec![("HATCHZIP_HELD_CUT_FAILS", "1")];
        if in_place {
            env.push(("HELD_IN_PLACE", "1"));
        }
        let out = spawn(tmp.path(), &l, &env);
        if in_place {
            assert!(!out.status.success(), "extracted in place");
            assert!(said(&out).contains("cannot be shortened"), "{}", said(&out));
            assert!(!l.paths().any_exist(), "progress written");
            assert!(!l.out.exists() || snapshot(&l.out).is_empty());
        } else {
            assert_ok(&out);
            assert_tree(&l.out, &files);
        }
        assert_eq!(fs::read(&l.away).unwrap(), bytes);
    }
}

/// Past the last commit the finish checks the file again under the lock
/// too, and stops, with nothing done, if it changed since the first check.
#[test]
fn a_held_finish_checks_the_file_under_the_lock() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_after_the_last_commit(tmp.path(), &l, &zip_bytes(&files));
    let near = identity_json(&l)["near"]["at"]
        .as_u64()
        .expect("the sample from before the last commit is gone");
    let at = near.to_string();
    let before = snapshot(tmp.path());
    let refused = spawn(
        tmp.path(),
        &l,
        &[("HATCHZIP_HELD_CHANGE_AFTER_CHECK", at.as_str())],
    );
    assert!(!refused.status.success(), "finished:\n{}", said(&refused));
    assert!(
        said(&refused).contains("its bytes at"),
        "{}",
        said(&refused)
    );
    flip(&l.away, near);
    assert_eq!(snapshot(tmp.path()), before, "the refusal changed files");
    let done = spawn(tmp.path(), &l, &[]);
    assert_ok(&done);
    assert!(said(&done).contains("finished after the last commit"));
    assert_tree(&l.out, &files);
    assert_finished(&l, "finish", false);
}

/// A held run's progress is never taken up by an open by path, which would
/// neither check the file nor know not to open it by name.
#[test]
fn a_held_run_is_not_taken_up_by_path() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let before = snapshot(tmp.path());
    let reads = Arc::new(Reads::default());
    for writable in [true, false] {
        let refused = session::open(
            &l.away,
            &l.paths(),
            Output::Named(l.out.clone()),
            None,
            writable,
            None,
            &reads,
        )
        .err()
        .expect("a held run was taken up by path");
        assert!(
            format!("{refused:#}").contains("only goes on with the file it is handed"),
            "{refused:#}"
        );
    }
    assert_eq!(snapshot(tmp.path()), before);
    assert_resumes(tmp.path(), &l, &files);
}

/// Dropping a held run's progress puts back a file it replaced whose entry
/// was not out yet, and leaves what was extracted.
#[test]
fn a_discarded_held_run_puts_back_what_it_replaced() {
    let files = files();
    let bytes = zip_bytes(&files);
    // Extracted last, from the archive's start.
    let first = {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.clone())).unwrap();
        let mut by_start: Vec<(u64, String)> = (0..z.len())
            .map(|i| {
                let e = z.by_index_raw(i).unwrap();
                (e.header_start(), e.name().unwrap().to_string())
            })
            .collect();
        by_start.sort();
        by_start[0].1.clone()
    };
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&bytes);
    let mine = b"the person's own file, which the run replaces".to_vec();
    fs::create_dir_all(l.out.join(&first).parent().unwrap()).unwrap();
    fs::write(l.out.join(&first), &mine).unwrap();
    let crashed = first_run(
        tmp.path(),
        &l,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
            ("HELD_IN_PLACE", "1"),
            ("HELD_REPLACE", "1"),
        ],
    );
    assert!(!crashed.status.success(), "{}", said(&crashed));
    assert!(!l.out.join(&first).exists(), "the file was not set aside");

    let discarded = session::discard_held(&l.paths()).unwrap();
    assert_eq!(discarded.set_aside, 0);
    assert!(!l.paths().any_exist());
    assert_eq!(fs::read(l.out.join(&first)).unwrap(), mine, "not put back");
}

/// A discard waits for no run: while one holds the progress folder it is
/// refused, with nothing removed.
#[test]
fn a_held_run_in_use_is_not_discarded() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let file = open_and_move(&l);
    let state = open_held(&file, &l, &l.paths(), Output::Named(l.out.clone()), true).unwrap();
    let refused = session::discard_held(&l.paths()).expect_err("progress in use was discarded");
    assert!(format!("{refused:#}").contains("in use"), "{refused:#}");
    assert!(l.paths().exists());
    drop(state);
    session::discard_held(&l.paths()).unwrap();
    assert!(!l.paths().any_exist());
}

fn sevenz_bytes(files: &Files) -> Vec<u8> {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    for (name, data) in files {
        w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
            .unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// A restore that wrote a 7z's new start header and was killed before it
/// checked the result left the archive's first bytes rewritten. The bytes
/// it saved come back for the comparison, so the file is still the archive,
/// and running the restore again completes it.
#[test]
fn a_held_7z_restore_killed_after_writing_is_completed() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.7z");
    l.put_archive(&sevenz_bytes(&files));
    let crashed = first_run(
        tmp.path(),
        &l,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
            ("HELD_IN_PLACE", "1"),
        ],
    );
    assert!(!crashed.status.success(), "{}", said(&crashed));
    let killed = spawn(
        tmp.path(),
        &l,
        &[
            ("HELD_MODE", "restore"),
            ("HATCHZIP_CRASH_AT", "restore-written"),
        ],
    );
    assert!(!killed.status.success(), "{}", said(&killed));
    assert!(
        journal_json(&l)["restoring"].is_array(),
        "the restore was not caught mid-way"
    );
    assert_ok(&spawn(tmp.path(), &l, &[("HELD_MODE", "restore")]));
    assert!(!l.paths().any_exist(), "progress files were left");
    let mut restored = sevenz_rust2::ArchiveReader::new(
        File::open(&l.away).unwrap(),
        sevenz_rust2::Password::empty(),
    )
    .unwrap();
    let mut back = 0;
    restored
        .for_each_entries(|entry, reader| {
            let mut data = Vec::new();
            reader.read_to_end(&mut data)?;
            assert_eq!(
                files[entry.name()],
                data,
                "{} came back wrong",
                entry.name()
            );
            back += 1;
            Ok(true)
        })
        .unwrap();
    assert!(back > 0 && back < files.len(), "{back} entries came back");
}

/// A kept archive is never cut, finished or not: past the last commit of a
/// run that kept it, a file shorter than the archive was is not it.
#[test]
fn a_kept_held_run_past_its_last_commit_needs_the_whole_archive() {
    let files = files();
    let bytes = zip_bytes(&files);
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_after_the_last_commit_of(tmp.path(), &l, &bytes, false);
    assert_eq!(fs::read(&l.away).unwrap(), bytes);
    OpenOptions::new()
        .write(true)
        .open(&l.away)
        .unwrap()
        .set_len(bytes.len() as u64 - 1)
        .unwrap();
    let why = format!(
        "its length is {} bytes, not {} bytes",
        bytes.len() - 1,
        bytes.len()
    );
    assert_refused(tmp.path(), &l, &l.away.clone(), &why);
}

/// The bytes a commit is about to cut are sampled with it. Killed between
/// the journal save and the cut, the file still holds them, and one that
/// holds others there is not the archive: cutting it would lose them.
#[test]
fn a_held_file_changed_just_above_the_cut_is_refused() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let committed = journal_json(&l)["committed_len"].as_u64().unwrap();
    assert!(
        fs::metadata(&l.away).unwrap().len() > committed,
        "the crash came after the cut"
    );
    flip(&l.away, committed);
    assert_refused(tmp.path(), &l, &l.away.clone(), "past its cut");
    flip(&l.away, committed);
    assert_resumes(tmp.path(), &l, &files);
}

/// A run killed after its cut left the file at the cut. One that is longer
/// now, as a newer download put at the same file number would be when it
/// starts as the archive did, is not what the run left: going on would cut
/// it back to the old length.
#[test]
fn a_held_file_grown_past_the_cut_is_refused() {
    let files = files();
    let bytes = zip_bytes(&files);
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&bytes);
    let crashed = first_run(
        tmp.path(),
        &l,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-extract"),
            ("HATCHZIP_CRASH_AFTER", "2"),
            ("HELD_IN_PLACE", "1"),
        ],
    );
    assert!(!crashed.status.success(), "the run did not crash");
    let committed = journal_json(&l)["committed_len"].as_u64().unwrap();
    assert_eq!(
        fs::metadata(&l.away).unwrap().len(),
        committed,
        "the crash came before the cut"
    );
    // The same start, then other bytes, as long as the archive was.
    let mut grown = fs::read(&l.away).unwrap();
    grown.extend(noise((bytes.len() as u64 - committed) as usize, 99));
    fs::write(&l.away, &grown).unwrap();
    assert_refused(tmp.path(), &l, &l.away.clone(), "past its cut");
    OpenOptions::new()
        .write(true)
        .open(&l.away)
        .unwrap()
        .set_len(committed)
        .unwrap();
    assert_resumes(tmp.path(), &l, &files);
}

/// Emptying the archive at the end of a run empties every name it has. A
/// second name made while the run went on is someone's copy: the archive is
/// left as the last cut left it, and the copy keeps what is there.
#[test]
fn a_held_archive_linked_during_the_run_is_not_emptied() {
    let files = files();
    // A stub in front of the first entry, as a self-extractor has, which
    // the last cut leaves for the emptying.
    let stub = noise(4_096, 77);
    let mut bytes = stub.clone();
    bytes.extend(zip_bytes(&files));
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&bytes);
    let file = open_and_move(&l);
    let paths = l.paths();
    let State::Fresh(job, out) =
        open_held(&file, &l, &paths, Output::Named(l.out.clone()), true).unwrap()
    else {
        panic!("not fresh");
    };
    let journal = session::begin(&job, &paths, out, false, None).unwrap();
    let link = tmp.path().join("elsewhere").join("second-name.bin");
    fs::hard_link(&l.away, &link).unwrap();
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
    let refused = run.execute().err().expect("the archive was emptied");
    assert!(
        format!("{refused:#}").contains("another hard link"),
        "{refused:#}"
    );
    assert_tree(&l.out, &files);
    assert_eq!(fs::read(&link).unwrap(), stub, "the copy was emptied");
}

/// While a restore is under way, what lies above the cut is the index it
/// appends, recorded before it began. A file handed over then that holds
/// other bytes there is not the archive, and nothing is written to it.
#[test]
fn a_held_file_changed_above_the_cut_during_a_restore_is_refused() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_in_place(tmp.path(), &l, &zip_bytes(&files));
    let killed = spawn(
        tmp.path(),
        &l,
        &[
            ("HELD_MODE", "restore"),
            ("HATCHZIP_CRASH_AT", "restore-appended"),
        ],
    );
    assert!(!killed.status.success(), "{}", said(&killed));
    let journal = journal_json(&l);
    assert!(
        journal["restoring"].is_array(),
        "the restore was not caught"
    );
    let committed = journal["committed_len"].as_u64().unwrap();
    assert!(fs::metadata(&l.away).unwrap().len() > committed);
    flip(&l.away, committed);
    let before = snapshot(tmp.path());
    for mode in ["restore", "extract"] {
        let refused = spawn(
            tmp.path(),
            &l,
            &[("HELD_MODE", mode), ("HELD_FILE", l.away.to_str().unwrap())],
        );
        assert!(!refused.status.success(), "{mode}: went on");
        assert!(
            said(&refused).contains("past its cut"),
            "{mode}: {}",
            said(&refused)
        );
        assert_eq!(snapshot(tmp.path()), before, "{mode}: changed files");
    }
    flip(&l.away, committed);
    assert_ok(&spawn(tmp.path(), &l, &[("HELD_MODE", "restore")]));
    assert!(!l.paths().any_exist());
}

/// A split RAR handed over open whose restore was killed goes on, although
/// the restore wrote over the main header of a later volume, which its
/// identity record covers. `restore_held` refuses split sets, so no run
/// leaves this yet: what a kill leaves is taken from the same set extracted
/// and restored by its path.
#[cfg(feature = "rar")]
#[test]
fn a_held_rar_set_whose_restore_was_killed_resumes() {
    if !hatchzip_core::archive::RAR_HELD {
        return;
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/rar/rar5");
    let whole = tempfile::tempdir().unwrap();
    let copied = |root: &Path| {
        for (from, to) in volumes(&fixture).iter().zip(volumes(root)) {
            fs::copy(from, to).unwrap();
        }
        Layout::new(root, "set.part1.rar")
    };
    let l = copied(whole.path());
    assert_ok(&spawn(whole.path(), &l, &[("HELD_MODE", "set")]));
    let expected = snapshot(&l.out);
    let expected: BTreeMap<_, _> = expected
        .iter()
        .map(|(p, data)| (p.strip_prefix(&l.out).unwrap(), data))
        .collect();
    assert!(!expected.is_empty());

    for appended in [true, false] {
        let (held, twin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (l, t) = (copied(held.path()), copied(twin.path()));
        let crash = [
            ("HELD_MODE", "set"),
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "5"),
        ];
        let killed = spawn(held.path(), &l, &crash);
        assert!(!killed.status.success(), "{}", said(&killed));
        let by_path = [&crash[..], &[("HELD_BY_PATH", "1")]].concat();
        let killed = spawn(twin.path(), &t, &by_path);
        assert!(!killed.status.success(), "{}", said(&killed));
        let killed = spawn(
            twin.path(),
            &t,
            &[
                ("HELD_MODE", "restore-set-by-path"),
                ("HATCHZIP_CRASH_AT", "restore-appended"),
            ],
        );
        assert!(!killed.status.success(), "{}", said(&killed));

        let journal_at = session::locate(&t.name).unwrap().1.journal;
        let restoring: serde_json::Value =
            serde_json::from_slice(&fs::read(journal_at).unwrap()).unwrap();
        let mut journal = journal_json(&l);
        let committed = journal["committed_len"].as_u64().unwrap();
        assert_eq!(restoring["committed_len"], committed);
        let undo = &restoring["restoring"];
        let patched = undo[0][0].as_u64().expect("the restore patched nothing");
        let first_len = journal["parts"][0][1].as_u64().unwrap();
        assert!(patched > first_len, "a later volume was to be patched");
        journal["restoring"] = undo.clone();
        fs::write(l.paths().journal, journal.to_string()).unwrap();
        let mut start = 0;
        for (i, (to, from)) in volumes(held.path())
            .iter()
            .zip(volumes(twin.path()))
            .enumerate()
        {
            let mut bytes = fs::read(from).unwrap_or_default();
            if !appended {
                bytes.truncate(committed.saturating_sub(start) as usize);
            }
            // Written over, so the file keeps its number.
            fs::write(to, bytes).unwrap();
            start += journal["parts"][i][1].as_u64().unwrap();
        }

        // A byte the restore did not write still tells the volume apart.
        let part = volumes(held.path())
            .into_iter()
            .rfind(|p| fs::metadata(p).unwrap().len() > 0)
            .unwrap();
        flip(&part, 100);
        let refused = spawn(held.path(), &l, &[("HELD_MODE", "set")]);
        assert!(
            said(&refused).contains("its first bytes are not the ones"),
            "{}",
            said(&refused)
        );
        flip(&part, 100);

        assert_ok(&spawn(held.path(), &l, &[("HELD_MODE", "set")]));
        let got = snapshot(&l.out);
        let got: BTreeMap<_, _> = got
            .iter()
            .map(|(p, data)| (p.strip_prefix(&l.out).unwrap(), data))
            .collect();
        assert!(got == expected, "appended: {appended}");
    }
}

/// Kills an in-place held run that leaves its archive to the app after its
/// `after` commit, and puts the decoy at the name.
fn crashed_leaving(root: &Path, l: &Layout, bytes: &[u8], after: &str) {
    l.put_archive(bytes);
    let out = spawn(
        root,
        l,
        &[
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", after),
            ("HELD_IN_PLACE", "1"),
            ("HELD_LEAVE", "1"),
        ],
    );
    assert!(!out.status.success(), "the run finished:\n{}", said(&out));
    if !l.name.exists() {
        fs::write(&l.name, DECOY).unwrap();
    }
    assert_eq!(journal_json(l)["version"], 16, "{}", journal_json(l));
}

/// The app's end of a held run left to it: the journal says emptied, the
/// file it holds is empty, and the decoy at the name is untouched. Then it
/// finishes through that file.
fn assert_left_emptied_then_finished(root: &Path, l: &Layout, files: &Files) {
    assert_tree(&l.out, files);
    assert_eq!(fs::metadata(&l.away).unwrap().len(), 0, "not emptied");
    let j = journal_json(l);
    assert_eq!(j["emptied"], true, "{j}");
    assert_eq!(fs::read(&l.name).unwrap(), DECOY, "the decoy changed");
    let finished = spawn(
        root,
        l,
        &[("HELD_MODE", "finish-emptied"), ("HELD_LEAVE", "1")],
    );
    assert_ok(&finished);
    assert_finished(l, "finish", true);
}

/// One xz block holding the whole tar, as `xz -T1` writes it.
fn one_block_tar_xz(files: &Files) -> Vec<u8> {
    let mut w =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(0)).unwrap();
    w.write_all(&tar_bytes(files)).unwrap();
    w.finish().unwrap()
}

/// A held one-block .tar.xz is freed from inside its block, and a run that
/// crashed after a point inside it is taken up by the next run handed the
/// same file: the journal it loaded must compare equal to the one on the
/// disk, which does not record where the snapshot file is.
#[test]
fn a_crashed_held_one_block_tar_xz_resumes_from_inside_its_block() {
    let files = files();
    let bytes = one_block_tar_xz(&files);
    for point in ["stream-after-journal", "stream-after-punch"] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.tar.xz");
        l.put_archive(&bytes);
        let env = [
            ("HATCHZIP_CRASH_AFTER", "1"),
            ("HELD_IN_PLACE", "1"),
            ("HATCHZIP_STREAM_STEP", "65536"),
        ];
        let said_all = crash_until_done(tmp.path(), &l, &env, point);
        assert!(said_all.len() > 1, "{point}: the run never crashed");
        assert!(
            said_all.iter().any(|s| s.contains("resumed")),
            "{point}: no run was resumed"
        );
        assert_tree(&l.out, &files);
        let finished = said_all
            .last()
            .unwrap()
            .contains("finished after the last commit");
        assert_finished(&l, point, !finished);
    }
}

/// Left to the app, a point inside the block is journaled as version 18,
/// which 0.2.0 (which reads 16) refuses, and the run resumes from it.
#[test]
fn a_held_one_block_tar_xz_left_to_its_app_journals_version_18_and_resumes() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.tar.xz");
    l.put_archive(&one_block_tar_xz(&files));
    let env = [
        ("HELD_IN_PLACE", "1"),
        ("HELD_LEAVE", "1"),
        ("HATCHZIP_STREAM_STEP", "65536"),
    ];
    let mut crash = env.to_vec();
    crash.extend([
        ("HATCHZIP_CRASH_AT", "stream-after-punch"),
        ("HATCHZIP_CRASH_AFTER", "1"),
    ]);
    let crashed = first_run(tmp.path(), &l, &crash);
    assert!(!crashed.status.success(), "{}", said(&crashed));
    let j = journal_json(&l);
    assert_eq!(j["version"], 18, "{j}");
    assert!(j["resume"]["stream"]["inside"].is_object(), "{j}");
    assert_ok(&spawn(tmp.path(), &l, &env));
    assert_left_emptied_then_finished(tmp.path(), &l, &files);
}

/// One zstd frame holding the whole tar, as the `zstd` CLI writes it, with
/// a small window so points inside it come often.
fn one_frame_tar_zst(files: &Files) -> Vec<u8> {
    let mut e = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    e.window_log(17).unwrap();
    e.include_checksum(true).unwrap();
    e.write_all(&tar_bytes(files)).unwrap();
    e.finish().unwrap()
}

/// A held one-frame .tar.zst is freed from inside its frame, and a run that
/// crashed after a point inside it is taken up by the next run handed the
/// same file: the journal it loaded, the frame's XXH64 state among it, must
/// compare equal to the one on the disk.
#[test]
fn a_crashed_held_one_frame_tar_zst_resumes_from_inside_its_frame() {
    let files = files();
    let bytes = one_frame_tar_zst(&files);
    for point in ["stream-after-journal", "stream-after-punch"] {
        let tmp = tempfile::tempdir().unwrap();
        let l = Layout::new(tmp.path(), "a.tar.zst");
        l.put_archive(&bytes);
        let env = [
            ("HATCHZIP_CRASH_AFTER", "1"),
            ("HELD_IN_PLACE", "1"),
            ("HATCHZIP_STREAM_STEP", "65536"),
        ];
        let said_all = crash_until_done(tmp.path(), &l, &env, point);
        assert!(said_all.len() > 1, "{point}: the run never crashed");
        assert!(
            said_all.iter().any(|s| s.contains("resumed")),
            "{point}: no run was resumed"
        );
        assert_tree(&l.out, &files);
        let finished = said_all
            .last()
            .unwrap()
            .contains("finished after the last commit");
        assert_finished(&l, point, !finished);
    }
}

/// A held run that leaves the archive to the app stops at emptied, the
/// archive emptied through the file it holds.
#[test]
fn a_held_run_left_to_its_app_stops_at_emptied() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&zip_bytes(&files));
    let run = spawn(
        tmp.path(),
        &l,
        &[("HELD_IN_PLACE", "1"), ("HELD_LEAVE", "1")],
    );
    assert_ok(&run);
    fs::write(&l.name, DECOY).unwrap();
    assert_left_emptied_then_finished(tmp.path(), &l, &files);
}

/// Killed after its last commit, a held run left to the app is emptied
/// through the file it is handed again and checked as the one it began on,
/// never through the name.
#[test]
fn a_held_run_left_to_its_app_killed_after_its_last_commit_is_emptied_through_its_file() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    let bytes = zip_bytes(&files);
    // Every unit is one commit; the last one is the run's last.
    let mut after = 0;
    loop {
        let root = tempfile::tempdir().unwrap();
        let probe = Layout::new(root.path(), "a.zip");
        crashed_leaving(root.path(), &probe, &bytes, &after.to_string());
        if journal_json(&probe)["done"] == serde_json::Value::Bool(true) {
            break;
        }
        after += 1;
        assert!(after < 100, "the journal never got to its last commit");
    }
    crashed_leaving(tmp.path(), &l, &bytes, &after.to_string());
    assert_eq!(journal_json(&l)["done"], true);
    let done = spawn(tmp.path(), &l, &[("HELD_LEAVE", "1")]);
    assert_ok(&done);
    assert!(
        said(&done).contains("finished after the last commit"),
        "{}",
        said(&done)
    );
    assert_left_emptied_then_finished(tmp.path(), &l, &files);
}

/// A front end that never said it deletes archives itself neither goes on
/// with a held run left to the app nor restores it, and changes nothing.
#[test]
fn a_held_run_left_to_its_app_is_refused_elsewhere() {
    let files = files();
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    crashed_leaving(tmp.path(), &l, &zip_bytes(&files), "0");
    let before = snapshot(tmp.path());
    for mode in [&[][..], &[("HELD_MODE", "restore")][..]] {
        let refused = spawn(tmp.path(), &l, mode);
        assert!(!refused.status.success(), "{mode:?}:\n{}", said(&refused));
        assert!(
            said(&refused).contains("app that started it"),
            "{mode:?}: {}",
            said(&refused)
        );
        assert_eq!(snapshot(tmp.path()), before, "{mode:?}: changed files");
    }
    let resumed = spawn(tmp.path(), &l, &[("HELD_LEAVE", "1")]);
    assert_ok(&resumed);
    assert_left_emptied_then_finished(tmp.path(), &l, &files);
}

/// A ZIP of links to files, with a file last, so the first unit a run
/// extracts on its own holds no link.
#[cfg(unix)]
fn linked_zip(files: &Files) -> Vec<u8> {
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for name in files.keys() {
        w.add_symlink(format!("{name}.link"), "../x", SimpleFileOptions::default())
            .unwrap();
    }
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in files {
        w.start_file(name, stored).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// The record of an archive handed over open is written before the journal
/// at each commit. When the disk is too full for it after a batch of
/// several units, the batch is taken back with its links, so the next
/// commit claims none of them, and the run ends with every link made once
/// (#424).
#[cfg(unix)]
#[test]
fn a_held_record_the_disk_cannot_hold_takes_the_batch_back() {
    let mut files = Files::new();
    for i in 0..4 {
        files.insert(format!("data/f{i}.bin"), noise(20_000, 30 + i as u64));
    }
    let tmp = tempfile::tempdir().unwrap();
    let l = Layout::new(tmp.path(), "a.zip");
    l.put_archive(&linked_zip(&files));
    let crashed = first_run(
        tmp.path(),
        &l,
        &[
            ("HELD_IN_PLACE", "1"),
            ("HATCHZIP_JOURNAL_FULL_ABOVE", "1"),
            ("HATCHZIP_JOURNAL_FULL_AT", "held"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
        ],
    );
    assert!(!crashed.status.success(), "{}", said(&crashed));
    // The first commit after the batch was taken back: the last file alone.
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&l.paths().journal).unwrap()).unwrap();
    assert_eq!(journal["links"], serde_json::json!([]), "{journal}");
    assert_ok(&spawn(tmp.path(), &l, &[("HELD_IN_PLACE", "1")]));
    assert_tree(&l.out, &files);
    for name in files.keys() {
        let link = l.out.join(format!("{name}.link"));
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("../x"), "{name}");
    }
    assert_emptied(&l, "after the record failed");
}
