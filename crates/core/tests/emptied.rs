//! The "emptied" end state, for a front end that deletes the archive itself
//! (`session::begin_leaving_archive`). Every run happens in a child process
//! of this test binary, so a crash point can abort it and the record of the
//! run stays in the test's own state folder.
#![cfg(debug_assertions)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;

use hatchzip_core::engine::{self, Outcome, Progress, Run};
use hatchzip_core::session::{self, Output as Destination, State};

const CHILD: &str = "HATCHZIP_EMPTIED_CHILD";
const ROOT: &str = "HATCHZIP_EMPTIED_ROOT";

/// What the archive in `root` holds: a few files of different sizes, in
/// folders, and an empty one, unless the archive is empty.
fn sources(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    if kind(root) == "empty" {
        return files;
    }
    let mut seed = 0x9e37_79b9_u32;
    for (i, size) in [70_000usize, 1, 4096, 300_000, 0, 12_345, 65_536, 999]
        .into_iter()
        .enumerate()
    {
        let bytes = (0..size)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                // Half of them compress, half don't.
                if i % 2 == 0 {
                    seed as u8
                } else {
                    (seed % 7) as u8
                }
            })
            .collect();
        let dir = if i % 3 == 0 { "a/b" } else { "c" };
        files.insert(PathBuf::from(format!("{dir}/file{i}.bin")), bytes);
    }
    files
}

fn write_zip(root: &Path) {
    let mut zip = zip::ZipWriter::new(fs::File::create(archive(root)).unwrap());
    if kind(root) == "empty" {
        zip.finish().unwrap();
        return;
    }
    // Folder entries with a mode, which are set at the very end.
    for dir in ["a/", "a/b/", "c/"] {
        let options = zip::write::SimpleFileOptions::default().unix_permissions(0o750);
        zip.add_directory(dir, options).unwrap();
    }
    for (i, (name, bytes)) in sources(root).iter().enumerate() {
        let method = if i % 2 == 0 {
            zip::CompressionMethod::Stored
        } else {
            zip::CompressionMethod::Deflated
        };
        let options = zip::write::SimpleFileOptions::default().compression_method(method);
        zip.start_file(name.to_str().unwrap(), options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

fn write_tar(root: &Path) {
    let mut tar = tar::Builder::new(fs::File::create(archive(root)).unwrap());
    for dir in ["a/", "a/b/", "c/"] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o750);
        header.set_mtime(1_700_000_000);
        header.set_size(0);
        tar.append_data(&mut header, dir, std::io::empty()).unwrap();
    }
    for (name, bytes) in sources(root) {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_mtime(1_700_000_000);
        header.set_size(bytes.len() as u64);
        tar.append_data(&mut header, name, bytes.as_slice())
            .unwrap();
    }
    tar.finish().unwrap();
}

/// What the test in `root` extracts: `zip`, `tar` or `empty`, a ZIP with
/// no entries.
fn kind(root: &Path) -> String {
    fs::read_to_string(root.join("kind")).unwrap()
}

fn archive(root: &Path) -> PathBuf {
    let ext = if kind(root) == "tar" { "tar" } else { "zip" };
    root.join("in").join(format!("data.{ext}"))
}

fn output(root: &Path) -> PathBuf {
    root.join("out")
}

fn setup() -> tempfile::TempDir {
    setup_kind("zip")
}

fn setup_kind(kind: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("in")).unwrap();
    fs::write(dir.path().join("kind"), kind).unwrap();
    if kind == "tar" {
        write_tar(dir.path());
    } else {
        write_zip(dir.path());
    }
    dir
}

fn extracted(out: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, dir: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, found);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                found.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut found = BTreeMap::new();
    if out.exists() {
        visit(out, out, &mut found);
    }
    found
}

/// Runs `action` in a child process, aborted at `crash` if given.
fn spawn(root: &Path, action: &str, crash: Option<&str>) -> Output {
    spawn_with(root, action, crash, &[])
}

/// [`spawn`] with more knobs, which win over the defaults.
fn spawn_with(root: &Path, action: &str, crash: Option<&str>, env: &[(&str, &str)]) -> Output {
    let mut run = Command::new(std::env::current_exe().unwrap());
    run.args(["--exact", "child", "--nocapture"])
        .env(CHILD, action)
        .env(ROOT, root)
        .env("HATCHZIP_STATE_DIR", root.join("state"))
        // One batch, so the first commit is the last.
        .env("HATCHZIP_BATCH_ENTRIES", "1000")
        .env_remove("HATCHZIP_CRASH_AT")
        .env_remove("HATCHZIP_CRASH_AFTER");
    if let Some(point) = crash {
        run.env("HATCHZIP_CRASH_AT", point);
    }
    run.envs(env.iter().copied());
    run.output().unwrap()
}

fn succeeds(root: &Path, action: &str) {
    let out = spawn(root, action, None);
    assert!(
        out.status.success(),
        "{action}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn crashes(root: &Path, action: &str, point: &str) {
    let out = spawn(root, action, Some(point));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Aborted at the point, not failed on the way there: a test that fails
    // exits with 101 and says it panicked.
    assert!(
        !out.status.success() && out.status.code() != Some(101) && !said.contains("panicked"),
        "{action} was to stop at {point}: {said}"
    );
}

/// The journal as written on disk, read without the engine.
fn journal_json(root: &Path) -> serde_json::Value {
    let (_, paths) = session::locate(&archive(root)).unwrap();
    serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap()
}

fn no_progress_files(root: &Path) {
    let (_, paths) = session::locate(&archive(root)).unwrap();
    assert!(!paths.any_exist(), "progress files are left");
    let left: Vec<_> = fs::read_dir(root.join("in"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "left next to the archive: {left:?}");
}

/// The state a run must stop in: every file whole, the archive still at its
/// name with no byte in it, and a journal saying exactly that, in a version
/// older builds refuse.
fn assert_emptied(root: &Path) {
    assert_eq!(extracted(&output(root)), sources(root));
    let archive = archive(root);
    assert_eq!(
        fs::metadata(&archive)
            .expect("the archive is the front end's to delete")
            .len(),
        0
    );
    let journal = journal_json(root);
    assert_eq!(journal["emptied"], true, "{journal}");
    assert_eq!(journal["done"], true, "{journal}");
    assert_eq!(journal["leave_archive"], true, "{journal}");
    assert_eq!(journal["version"], 16, "{journal}");
    let (_, paths) = session::locate(&archive).unwrap();
    assert!(paths.tail.exists(), "the journal can still be loaded");
}

/// The front end's part, then the call that ends the run.
fn delete_and_finish(root: &Path) {
    fs::remove_file(archive(root)).unwrap();
    succeeds(root, "finish");
    no_progress_files(root);
    assert_eq!(extracted(&output(root)), sources(root));
}

#[test]
fn a_run_left_to_its_front_end_stops_at_emptied() {
    for kind in ["zip", "tar", "empty"] {
        let dir = setup_kind(kind);
        let root = dir.path();
        succeeds(root, "start");
        assert_emptied(root);
        // Opening it again finds nothing to do but finish, and changes
        // nothing.
        succeeds(root, "reopen");
        assert_emptied(root);
        delete_and_finish(root);
    }
}

/// From its first journal on, a run left to its front end is version 16,
/// so no older build ever finishes it by deleting the archive by its path.
#[test]
fn a_run_left_to_its_front_end_is_version_16_throughout() {
    for kind in ["zip", "tar"] {
        for point in ["after-extract", "after-journal"] {
            let dir = setup_kind(kind);
            let root = dir.path();
            crashes(root, "start", point);
            let journal = journal_json(root);
            assert_eq!(journal["version"], 16, "{kind} {point}: {journal}");
            assert_eq!(journal["leave_archive"], true, "{kind} {point}: {journal}");
            assert!(
                journal.get("emptied").is_none(),
                "{kind} {point}: {journal}"
            );
        }
    }
}

/// A run without the option writes the journal it always did.
#[test]
fn a_run_without_the_option_writes_no_new_field() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "desktop", "after-extract");
    let journal = journal_json(root);
    assert!(journal["version"].as_u64().unwrap() < 16, "{journal}");
    for field in ["leave_archive", "emptied"] {
        assert!(journal.get(field).is_none(), "{field}: {journal}");
    }
    succeeds(root, "desktop-resume");
    assert!(!archive(root).exists());
    no_progress_files(root);
    assert_eq!(extracted(&output(root)), sources(root));
}

#[test]
fn finishing_refuses_while_the_archive_holds_bytes() {
    let dir = setup();
    let root = dir.path();
    succeeds(root, "start");
    // Not deleted: an empty file is fine to leave, but not one with data.
    fs::write(archive(root), b"PK\x03\x04 not deleted").unwrap();
    let out = spawn(root, "finish", None);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("is still there"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (_, paths) = session::locate(&archive(root)).unwrap();
    assert!(paths.journal.exists(), "the journal stays");
    fs::remove_file(archive(root)).unwrap();
    succeeds(root, "finish");
    no_progress_files(root);
}

/// Killed once the journal says emptied, before the front end deleted the
/// file: the next run only finishes.
#[test]
fn a_kill_between_emptied_and_deleted_resumes_into_finishing() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "after-emptied");
    assert_emptied(root);
    succeeds(root, "reopen");
    assert_emptied(root);
    delete_and_finish(root);
}

/// Killed after the last commit, before the archive was emptied: the next
/// run empties it and stops at the same place, without deleting it.
#[test]
fn a_kill_after_the_last_commit_resumes_into_emptied() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "after-journal");
    let journal = journal_json(root);
    assert_eq!(journal["done"], true, "{journal}");
    assert_eq!(journal["version"], 16, "{journal}");
    assert!(journal.get("emptied").is_none(), "{journal}");
    assert!(fs::metadata(archive(root)).unwrap().len() > 0);
    succeeds(root, "reopen");
    assert_emptied(root);
    delete_and_finish(root);
}

/// Killed after the last commit, then a hard link to another file put at
/// the archive's name: that file is not cut.
#[test]
fn a_resume_does_not_empty_a_file_with_another_name() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "after-journal");
    let other = root.join("other.bin");
    fs::write(&other, b"not the archive").unwrap();
    fs::remove_file(archive(root)).unwrap();
    fs::hard_link(&other, archive(root)).unwrap();
    let out = spawn(root, "reopen", None);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("has another name"), "{said}");
    assert_eq!(fs::read(&other).unwrap(), b"not the archive");
    assert!(journal_json(root).get("emptied").is_none());
}

/// Killed after the last commit, then another file put at the archive's
/// name while the front end still holds the archive open, as an app holding
/// a descriptor does: the name is never what gets emptied.
#[test]
fn a_resume_empties_the_file_held_open_not_the_one_at_its_name() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "after-journal");
    let held = root.join("held.zip");
    fs::rename(archive(root), &held).unwrap();
    fs::write(archive(root), b"the person's own file").unwrap();
    let said = fails(&spawn(root, "reopen-by-name", None));
    assert!(said.contains("holds open"), "{said}");
    assert_eq!(fs::read(archive(root)).unwrap(), b"the person's own file");
    assert!(journal_json(root).get("emptied").is_none());
    succeeds(root, "reopen-held");
    assert_eq!(fs::read(archive(root)).unwrap(), b"the person's own file");
    assert_eq!(fs::metadata(&held).unwrap().len(), 0);
    assert_eq!(journal_json(root)["emptied"], true);
    assert_eq!(extracted(&output(root)), sources(root));
    // Nor is the other file taken for the deleted archive.
    let said = fails(&spawn(root, "finish", None));
    assert!(said.contains("is still there"), "{said}");
    fs::remove_file(&held).unwrap();
    fs::remove_file(archive(root)).unwrap();
    succeeds(root, "finish");
    no_progress_files(root);
}

/// A front end that holds the archive open finishes with that file, which
/// must be empty, and never looks at the name, which may be another file.
#[test]
fn finishing_held_looks_at_the_file_held_open_not_its_name() {
    let dir = setup();
    let root = dir.path();
    succeeds(root, "start");
    let held = root.join("held.zip");
    fs::rename(archive(root), &held).unwrap();
    fs::write(archive(root), b"the person's own file").unwrap();
    // Not emptied after all: refused.
    fs::write(&held, b"PK").unwrap();
    let said = fails(&spawn(root, "finish-held", None));
    assert!(said.contains("still holds"), "{said}");
    let (_, paths) = session::locate(&archive(root)).unwrap();
    assert!(paths.journal.exists());
    fs::write(&held, b"").unwrap();
    succeeds(root, "finish-held");
    assert!(!paths.any_exist(), "progress files are left");
    assert_eq!(fs::read(archive(root)).unwrap(), b"the person's own file");
    assert_eq!(extracted(&output(root)), sources(root));
}

/// `restore` is a front end too: one that never said it deletes archives
/// itself leaves such a run alone.
#[test]
fn restore_refuses_a_run_left_to_its_app() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "after-extract");
    let (_, paths) = session::locate(&archive(root)).unwrap();
    let archive_before = fs::read(archive(root)).unwrap();
    let journal_before = fs::read(&paths.journal).unwrap();
    let said = fails(&spawn(root, "desktop-restore", None));
    assert!(said.contains("app that started it"), "{said}");
    assert_eq!(fs::read(archive(root)).unwrap(), archive_before);
    assert_eq!(fs::read(&paths.journal).unwrap(), journal_before);
    succeeds(root, "reopen");
    assert_emptied(root);
    delete_and_finish(root);
}

/// A journal with entries left is never emptied as a finished run, even
/// handed straight to the finish.
#[test]
fn a_run_with_entries_left_is_not_finished_as_orphaned() {
    let dir = setup();
    let root = dir.path();
    let first = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    let out = spawn_with(root, "start", Some("after-journal"), &first);
    assert!(!out.status.success() && out.status.code() != Some(101));
    assert!(
        journal_json(root).get("done").is_none(),
        "more than one commit"
    );
    let (_, paths) = session::locate(&archive(root)).unwrap();
    let archive_before = fs::read(archive(root)).unwrap();
    let journal_before = fs::read(&paths.journal).unwrap();
    let said = fails(&spawn(root, "orphan-not-done", None));
    assert!(said.contains("entries left"), "{said}");
    assert_eq!(fs::read(archive(root)).unwrap(), archive_before);
    assert_eq!(fs::read(&paths.journal).unwrap(), journal_before);
    succeeds(root, "reopen");
    assert_emptied(root);
    delete_and_finish(root);
}

/// Killed while the folders and links are made at the end, which a resume
/// does again before it empties the archive.
#[test]
fn a_kill_before_the_folders_resumes_into_emptied() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "before-folders");
    succeeds(root, "reopen");
    assert_emptied(root);
    delete_and_finish(root);
}

/// Without the option nothing changes: the engine deletes the archive and
/// every progress file itself.
#[test]
fn a_run_without_the_option_deletes_the_archive() {
    let dir = setup();
    let root = dir.path();
    succeeds(root, "desktop");
    assert!(!archive(root).exists());
    no_progress_files(root);
    assert_eq!(extracted(&output(root)), sources(root));
}

/// Only an emptied run is finished this way.
#[test]
fn finishing_refuses_a_run_that_is_not_emptied() {
    let dir = setup();
    let root = dir.path();
    crashes(root, "start", "after-extract");
    let out = spawn(root, "finish", None);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("is not emptied"), "{said}");
    let (_, paths) = session::locate(&archive(root)).unwrap();
    assert!(paths.journal.exists());
    assert!(fs::metadata(archive(root)).unwrap().len() > 0);
}

/// Killed after the front end deleted the file, before it finished: the
/// next start finds the archive gone and still only finishes.
#[test]
fn a_kill_after_the_deletion_resumes_into_finishing() {
    let dir = setup();
    let root = dir.path();
    succeeds(root, "start");
    fs::remove_file(archive(root)).unwrap();
    succeeds(root, "reopen");
    assert_eq!(journal_json(root)["emptied"], true);
    assert_eq!(extracted(&output(root)), sources(root));
    succeeds(root, "finish");
    no_progress_files(root);
}

/// A front end that deletes the archive holds one file, so a set of
/// volumes is refused before anything is touched.
#[test]
fn a_set_of_volumes_is_not_left_to_the_front_end() {
    let dir = setup();
    let root = dir.path();
    let whole = archive(root);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let cut = bytes.len() / 2;
    fs::write(root.join("in").join("data.zip.001"), &bytes[..cut]).unwrap();
    fs::write(root.join("in").join("data.zip.002"), &bytes[cut..]).unwrap();
    let out = spawn(root, "split", None);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(root.join("in").join("data.zip.001")).unwrap(),
        &bytes[..cut]
    );
    assert_eq!(
        fs::read(root.join("in").join("data.zip.002")).unwrap(),
        &bytes[cut..]
    );
    let left: Vec<_> = fs::read_dir(root.join("in")).unwrap().collect();
    assert_eq!(left.len(), 2, "only the two parts are there");
    no_record(root);
}

/// Nothing in the profile records a run that never began.
fn no_record(root: &Path) {
    let state = root.join("state");
    // No folder is no record; anything else must be readable.
    if !state.exists() {
        return;
    }
    let records: Vec<_> = fs::read_dir(state)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(records.is_empty(), "recorded: {records:?}");
}

/// What a child that failed said.
fn fails(out: &Output) -> String {
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{said}");
    assert!(!said.contains("panicked"), "{said}");
    said
}

/// A front end that has not said it deletes archives itself never starts
/// such a run.
#[test]
fn a_front_end_must_say_it_deletes_archives() {
    let dir = setup();
    let root = dir.path();
    let before = fs::read(archive(root)).unwrap();
    let said = fails(&spawn(root, "start-no-opt-in", None));
    assert!(said.contains("front_end_deletes_archives"), "{said}");
    assert_eq!(fs::read(archive(root)).unwrap(), before);
    let (_, paths) = session::locate(&archive(root)).unwrap();
    assert!(!paths.any_exist(), "progress files were written");
    no_record(root);
}

/// The command line and the desktop app, which never said they delete
/// archives themselves, refuse such a run at every stage, looking or
/// extracting, and change nothing; the app that started it then goes on.
#[test]
fn other_front_ends_refuse_a_run_left_to_its_app() {
    for point in ["after-extract", "after-journal", "after-emptied"] {
        let dir = setup();
        let root = dir.path();
        crashes(root, "start", point);
        let (_, paths) = session::locate(&archive(root)).unwrap();
        let archive_before = fs::read(archive(root)).unwrap();
        let journal_before = fs::read(&paths.journal).unwrap();
        for action in ["desktop-open", "desktop-check"] {
            let said = fails(&spawn(root, action, None));
            assert!(
                said.contains("app that started it"),
                "{point} {action}: {said}"
            );
            assert_eq!(
                fs::read(archive(root)).unwrap(),
                archive_before,
                "{point} {action}"
            );
            assert_eq!(
                fs::read(&paths.journal).unwrap(),
                journal_before,
                "{point} {action}"
            );
        }
        succeeds(root, "reopen");
        assert_emptied(root);
        delete_and_finish(root);
    }
}

/// Only a deleted archive, or an empty file at its name, is finished.
#[test]
fn finishing_refuses_what_is_not_a_deleted_archive() {
    let dir = setup();
    let root = dir.path();
    succeeds(root, "start");
    fs::remove_file(archive(root)).unwrap();
    fs::create_dir(archive(root)).unwrap();
    let said = fails(&spawn(root, "finish", None));
    assert!(said.contains("is still there"), "{said}");
    let (_, paths) = session::locate(&archive(root)).unwrap();
    assert!(paths.journal.exists());
    fs::remove_dir(archive(root)).unwrap();
    succeeds(root, "finish");
    no_progress_files(root);
}

/// A hard link made to the archive while the run goes on: the end of the
/// run refuses before it cuts anything, so the other name keeps what is
/// left, and the run can go on once it is gone.
#[test]
fn a_hard_link_made_during_the_run_is_not_emptied() {
    let dir = setup();
    let root = dir.path();
    // A stub in front of the first entry, as a self-extractor has, is what
    // the last commit leaves and only the end of the run cuts.
    let mut bytes = b"MZ pretend this is a self-extracting exe stub".repeat(30);
    let stub = bytes.len() as u64;
    bytes.extend(fs::read(archive(root)).unwrap());
    fs::write(archive(root), bytes).unwrap();
    let first = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    let out = spawn_with(root, "start", Some("after-journal"), &first);
    assert!(!out.status.success() && out.status.code() != Some(101));
    assert!(
        journal_json(root).get("done").is_none(),
        "more than one commit"
    );
    let other = root.join("other-name.zip");
    fs::hard_link(archive(root), &other).unwrap();
    let left = fs::metadata(&other).unwrap().len();
    assert!(left > 0);
    let said = fails(&spawn(root, "reopen", None));
    assert!(said.contains("another hard link"), "{said}");
    assert_eq!(
        fs::metadata(&other).unwrap().len(),
        stub,
        "the other name was emptied"
    );
    assert!(journal_json(root).get("emptied").is_none());
    fs::remove_file(&other).unwrap();
    succeeds(root, "reopen");
    assert_emptied(root);
    delete_and_finish(root);
}

/// The entry point of every child process; does nothing in the parent.
#[test]
fn child() {
    let Ok(action) = std::env::var(CHILD) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    // Only the front end that starts such runs says so; the command line
    // and the desktop app never do.
    if !action.starts_with("desktop") && action != "start-no-opt-in" {
        session::front_end_deletes_archives();
    }
    if action == "split" {
        let (primary, paths) = session::locate(&root.join("in").join("data.zip.001")).unwrap();
        let reads = Default::default();
        let destination = Destination::Named(output(&root));
        let state = session::open(&primary, &paths, destination, None, true, None, &reads);
        let State::Fresh(job, out) = state.unwrap() else {
            panic!("a new set opens fresh");
        };
        let err = session::begin_leaving_archive(&job, &paths, out, None)
            .err()
            .expect("a set is refused");
        assert!(format!("{err:#}").contains("one file"), "{err:#}");
        assert!(!paths.any_exist());
        return;
    }
    let (primary, paths) = session::locate(&archive(&root)).unwrap();
    let ended = |done: anyhow::Result<()>| {
        if let Err(e) = done {
            println!("{e:#}");
            std::process::exit(1);
        }
    };
    let held = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("held.zip"))
            .unwrap()
    };
    match action.as_str() {
        "finish" => return ended(engine::finish_emptied(&paths)),
        "finish-held" => return ended(engine::finish_emptied_held(&paths, &held())),
        "desktop-restore" => {
            return ended(hatchzip_core::restore::restore(&primary, None).map(|_| ()));
        }
        "orphan-not-done" => {
            // A caller that hands over a journal with entries left, as
            // nothing in the engine does.
            let (mut journal, _) = hatchzip_core::journal::Journal::load(&paths).unwrap();
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(archive(&root))
                .unwrap();
            let done = engine::finish_orphaned_leaving(&mut journal, &paths, &file);
            return ended(done.map(|_| ()));
        }
        _ => {}
    }
    let reads = Default::default();
    // An error a front end would show ends the child the same way.
    let refused = |e: anyhow::Error| -> ! {
        println!("{e:#}");
        std::process::exit(1)
    };
    let state = session::open(
        &primary,
        &paths,
        Destination::Named(output(&root)),
        None,
        action != "desktop-check",
        None,
        &reads,
    )
    .unwrap_or_else(|e| refused(e));
    if action == "desktop-check" {
        return;
    }
    let (job, journal) = match state {
        State::Fresh(job, out) => {
            assert!(
                matches!(action.as_str(), "start" | "desktop" | "start-no-opt-in"),
                "{action}"
            );
            let journal = if action == "desktop" {
                session::begin(&job, &paths, out, false, None)
            } else {
                session::begin_leaving_archive(&job, &paths, out, None)
            };
            (job, journal.unwrap_or_else(|e| refused(e)))
        }
        State::Resume(job, journal) => {
            assert!(
                matches!(action.as_str(), "reopen" | "desktop-resume"),
                "{action}"
            );
            session::clear_uncommitted(&job, &journal.output, None).unwrap();
            (job, journal)
        }
        State::Orphan(mut journal) => {
            assert!(
                matches!(action.as_str(), "reopen" | "reopen-held" | "reopen-by-name"),
                "{action}"
            );
            if journal.emptied {
                // The front end's part: anything else that opens it, as the
                // command line and the desktop app do, is told whose it is
                // instead of reporting an extraction that finished.
                let err = engine::finish_orphaned(&mut journal, &paths)
                    .err()
                    .expect("an emptied run is not finished here");
                assert!(format!("{err:#}").contains("left for the app"), "{err:#}");
                return;
            }
            if action == "reopen-by-name" {
                engine::finish_orphaned(&mut journal, &paths).unwrap_or_else(|e| refused(e));
                panic!("a run left to its front end is not finished by name");
            }
            // The archive as the front end holds it open, which is what a
            // run killed after its last commit empties.
            let held = if action == "reopen-held" {
                root.join("held.zip")
            } else {
                archive(&root)
            };
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(held)
                .unwrap();
            engine::finish_orphaned_leaving(&mut journal, &paths, &file)
                .unwrap_or_else(|e| refused(e));
            assert!(journal.emptied);
            return;
        }
    };
    let outcome = Run {
        job,
        journal,
        paths,
        stop: &AtomicBool::new(false),
        progress: Progress {
            on_bytes: Box::new(|_| {}),
            on_commit: Box::new(|_| {}),
        },
        keep_free: 0,
    }
    .execute()
    .unwrap_or_else(|e| refused(e));
    assert!(matches!(outcome, Outcome::Finished(_)));
}
