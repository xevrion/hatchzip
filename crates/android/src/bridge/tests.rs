use std::fs::OpenOptions;
use std::io::Write;
use std::time::{Duration, Instant};

use super::*;

const URI: &str = "content://com.android.providers.downloads.documents/document/msf%3A42";

/// A ZIP of `count` files with distinct contents, and those contents.
fn make_zip(path: &Path, count: usize) -> Vec<(String, Vec<u8>)> {
    let mut w = zip::ZipWriter::new(File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut files = Vec::new();
    for i in 0..count {
        let name = format!("dir{}/file{i}.txt", i % 7);
        let body: Vec<u8> = (0..(512 + i * 13)).map(|n| (n * 31 + i) as u8).collect();
        w.start_file(name.as_str(), opts).unwrap();
        w.write_all(&body).unwrap();
        files.push((name, body));
    }
    w.finish().unwrap();
    files
}

fn open_rw(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

fn wait(bridge: &Bridge, run: &str) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = bridge.progress(run);
        if s.state != RunState::Running {
            return s;
        }
        assert!(Instant::now() < deadline, "the run never ended");
        thread::sleep(Duration::from_millis(10));
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    archive: PathBuf,
    parent: PathBuf,
    bridge: Bridge,
}

fn setup(count: usize) -> (Setup, Vec<(String, Vec<u8>)>) {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("picked.zip");
    let files = make_zip(&archive, count);
    let parent = dir.path().join("Download").join("HatchZip");
    let mut bridge = Bridge::new(dir.path().join("state"));
    bridge.in_place = true;
    (
        Setup {
            archive,
            parent,
            bridge,
            _dir: dir,
        },
        files,
    )
}

#[test]
fn extracts_a_held_archive_and_reports_progress() {
    let (s, files) = setup(40);
    let original = fs::read(&s.archive).unwrap();
    // The name is all the bridge knows of the document: it has no path.
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "Holiday photos.zip", false)
        .unwrap();
    assert_eq!(opened.size, original.len() as u64);

    let out = s.parent.join("Holiday photos");
    let plan = s.bridge.plan(opened.handle, &out, None).unwrap();
    assert_eq!(plan.output_dir, out);
    assert!(plan.needed > 0 && plan.free > 0);
    // Looking writes nothing.
    assert!(!s.bridge.state_dir.join(RUNS).exists());

    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert_eq!(end.files_total, files.len() as u64);
    assert_eq!(end.files_done, end.files_total);
    assert_eq!(end.bytes_done, end.bytes_total);
    let sum: u64 = files.iter().map(|f| f.1.len() as u64).sum();
    assert_eq!(end.bytes_total, sum);
    // Not on primary storage: the archive is kept.
    assert_eq!(end.bytes_freed, 0);
    assert!(!end.archive_emptied);

    for (name, body) in &files {
        let got = fs::read(plan.output_dir.join(name)).unwrap();
        assert_eq!(&got, body, "{name}");
    }
    assert_eq!(fs::read(&s.archive).unwrap(), original);
    // A finished run is not offered to continue.
    assert!(s.bridge.list_runs().is_empty());

    s.bridge.finish(&run).unwrap();
    assert!(!s.bridge.run_dir(&run).exists());
    assert_eq!(s.bridge.progress(&run).state, RunState::Failed);
    s.bridge.release(opened.handle);
    assert_eq!(
        s.bridge.plan(opened.handle, &out, None).unwrap_err().kind,
        ErrorKind::Internal
    );
}

#[test]
fn a_paused_run_is_listed_and_restore_forgets_it() {
    // Enough entries that the run is still going when it is asked to stop.
    let (s, _) = setup(3000);
    let original = fs::read(&s.archive).unwrap();
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "big.zip", false)
        .unwrap();
    let out = s.parent.join("big");
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    s.bridge.cancel(&run);
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
    assert!(end.files_done < end.files_total);
    // Only a finished run can be finished.
    assert_eq!(s.bridge.finish(&run).unwrap_err().kind, ErrorKind::Internal);

    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].run, run);
    assert_eq!(listed[0].document_uri, URI);
    assert_eq!(listed[0].display_name, "big.zip");
    assert_eq!(listed[0].output_dir, out);
    assert_eq!(listed[0].bytes_total, original.len() as u64);
    assert!(listed[0].bytes_done <= listed[0].bytes_total);

    // The run keeps the folder it began in, whatever the app asks.
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "big.zip", false)
        .unwrap();
    let elsewhere = s.parent.join("big (2)");
    assert_eq!(
        s.bridge
            .plan(again.handle, &elsewhere, None)
            .unwrap()
            .output_dir,
        out
    );
    // The run goes on with the archive handed over again.
    let resumed = s.bridge.start(again.handle, &elsewhere, None).unwrap();
    assert_eq!(resumed, run);
    s.bridge.cancel(&run);
    let end = wait(&s.bridge, &run);
    assert!(
        matches!(end.state, RunState::Paused | RunState::Finished),
        "{:?}",
        end.error
    );
    assert!(!elsewhere.exists(), "the run moved to another folder");

    // Restored with the archive open: the core checks it is the same file.
    s.bridge.restore(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
    assert!(!s.bridge.run_dir(&run).exists());
    assert_eq!(fs::read(&s.archive).unwrap(), original);
    assert_eq!(
        s.bridge.restore(&run).unwrap_err().kind,
        ErrorKind::Internal
    );
}

#[test]
fn refuses_what_is_not_a_regular_file() {
    let (s, _) = setup(1);
    let folder = File::open(s.archive.parent().unwrap()).unwrap();
    let e = s.bridge.open(folder, URI, "folder.zip", false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotInPlace);
}

#[test]
fn refuses_a_descriptor_it_may_not_read_through_as_a_file() {
    let (s, _) = setup(1);
    let write_only = OpenOptions::new().write(true).open(&s.archive).unwrap();
    let e = s
        .bridge
        .open(write_only, URI, "picked.zip", false)
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotInPlace);
    let append = OpenOptions::new()
        .read(true)
        .append(true)
        .open(&s.archive)
        .unwrap();
    let e = s.bridge.open(append, URI, "picked.zip", false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotInPlace);
}

#[test]
fn progress_is_answered_while_another_call_is_busy() {
    let (s, _) = setup(1);
    // As if a plan or start were reading the archive.
    let _busy = lock(&s.bridge.changing);
    let archives = lock(&s.bridge.archives);
    let (tx, rx) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let snapshot = s.bridge.progress("nothing");
            s.bridge.cancel("nothing");
            tx.send(snapshot.state).unwrap();
        });
        let state = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(state, RunState::Failed);
    });
    drop(archives);
}

#[test]
fn passes_on_the_core_refusals() {
    let (s, _) = setup(1);
    fs::write(&s.archive, b"not an archive at all").unwrap();
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "broken.zip", false)
        .unwrap();
    let e = s
        .bridge
        .plan(opened.handle, &s.parent.join("broken"), None)
        .unwrap_err();
    assert_ne!(e.kind, ErrorKind::Internal);
    assert!(!e.message.is_empty());
    assert!(
        s.bridge
            .start(opened.handle, &s.parent.join("broken"), None)
            .is_err()
    );
    // A refused start leaves no run behind.
    assert!(s.bridge.list_runs().is_empty());
}

#[test]
fn checks_the_chosen_folder_before_anything_is_written() {
    let (s, _) = setup(3);
    // A file where the archive has the folder dir0.
    let out = s.parent.join("picked");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("dir0"), b"someone else's").unwrap();
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "picked.zip", false)
        .unwrap();
    let e = s.bridge.plan(opened.handle, &out, None).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused, "{}", e.message);
    let e = s.bridge.start(opened.handle, &out, None).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused, "{}", e.message);
    assert!(s.bridge.list_runs().is_empty());
    assert_eq!(fs::read(out.join("dir0")).unwrap(), b"someone else's");
}

#[test]
fn one_document_is_one_run() {
    assert_eq!(run_key(URI), run_key(URI));
    assert_ne!(run_key(URI), run_key("content://other/document/1"));
    assert_eq!(run_key(URI).len(), 16);
}

#[test]
fn typed_core_errors_carry_a_detail_code() {
    use hatchzip_core::archive::{NameRefused, PasswordNeeded};
    let e = anyhow::Error::new(PasswordNeeded).context("opening photos.zip");
    let b = BridgeError::from_core(&e);
    assert_eq!(b.detail, Some(Detail::PasswordNeeded));
    assert_eq!(
        b.message,
        "opening photos.zip: this archive is password protected"
    );
    let e = anyhow::Error::new(NameRefused(anyhow::anyhow!("a:b"), None));
    assert_eq!(BridgeError::from_core(&e).detail, Some(Detail::RefusedName));
    assert_eq!(
        BridgeError::from_core(&anyhow::anyhow!("other")).detail,
        None
    );

    let short = fits(session::SpacePlan {
        needed: 10,
        free: 4,
        keep_free: 0,
        fits: false,
        free_after: 0,
        keep_archive: false,
        normal_needs: 10,
        in_place_needs: 10,
        either: true,
        reclaims: true,
        solid_block_bound: false,
        archive_kept_whole: false,
    })
    .unwrap_err();
    assert_eq!(
        crate::jni_api::answer::<()>(Err(short)),
        r#"{"err":{"detail":{"code":"noSpace","more":6},"kind":"NotEnoughSpace","message":"the extraction needs 10 bytes free and 4 are. Nothing was modified"}}"#
    );
}

#[test]
fn answers_in_the_shape_the_app_reads() {
    let ok = crate::jni_api::answer(Ok(Opened { handle: 3, size: 9 }));
    assert_eq!(ok, r#"{"ok":{"handle":3,"size":9}}"#);
    let err =
        crate::jni_api::answer::<()>(Err(BridgeError::new(ErrorKind::NotEnoughSpace, "full")));
    assert_eq!(err, r#"{"err":{"kind":"NotEnoughSpace","message":"full"}}"#);
    let snap = serde_json::to_value(Snapshot {
        state: RunState::Paused,
        bytes_done: 1,
        bytes_total: 2,
        files_done: 3,
        files_total: 4,
        bytes_freed: 5,
        archive_emptied: true,
        archive_inode: 7,
        archive_left: false,
        error: None,
    })
    .unwrap();
    assert_eq!(snap["state"], "Paused");
    assert_eq!(snap["bytesDone"], 1);
    assert_eq!(snap["filesTotal"], 4);
    assert_eq!(snap["bytesFreed"], 5);
    assert_eq!(snap["archiveEmptied"], true);
    assert_eq!(snap["archiveInode"], 7);
    assert_eq!(snap["archiveLeft"], false);
    assert_eq!(
        serde_json::to_value(Restored::Forgotten).unwrap(),
        "Forgotten"
    );
}

/// Starts a run of `name` into `out` and asks it to stop at once.
fn start_and_pause(s: &Setup, name: &str, out: &Path, primary: bool) -> (Opened, String) {
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, name, primary)
        .unwrap();
    let run = s.bridge.start(opened.handle, out, None).unwrap();
    s.bridge.cancel(&run);
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
    (opened, run)
}

fn assert_extracted(out: &Path, files: &[(String, Vec<u8>)]) {
    for (name, body) in files {
        let got = fs::read(out.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&got, body, "{name}");
    }
}

#[test]
fn extracts_in_place_on_primary_storage() {
    let (s, files) = setup(40);
    let original = fs::metadata(&s.archive).unwrap().len();
    let out = s.parent.join("in place");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "in place.zip", true)
        .unwrap();
    let kept_plan = {
        let other = tempfile::tempdir().unwrap();
        let copy = other.path().join("copy.zip");
        fs::copy(&s.archive, &copy).unwrap();
        let o = s
            .bridge
            .open(open_rw(&copy), "content://copy", "copy.zip", false)
            .unwrap();
        let p = s
            .bridge
            .plan(o.handle, &other.path().join("copy"), None)
            .unwrap();
        s.bridge.release(o.handle);
        p
    };
    let plan = s.bridge.plan(opened.handle, &out, None).unwrap();
    // In place needs room for about a batch, not for every file.
    assert!(plan.needed < kept_plan.needed, "{plan:?} {kept_plan:?}");

    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_eq!(end.bytes_freed, original);
    assert_eq!(end.files_done, files.len() as u64);
    assert_extracted(&out, &files);
    // Emptied through the descriptor; deleting the document is the app's.
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), 0);
    s.bridge.finish(&run).unwrap();
    assert!(!s.bridge.run_dir(&run).exists());
    s.bridge.release(opened.handle);
}

#[test]
fn a_paused_in_place_run_resumes_from_the_same_document() {
    let (s, files) = setup(3000);
    let original = fs::metadata(&s.archive).unwrap().len();
    let out = s.parent.join("resumed");
    let (opened, run) = start_and_pause(&s, "resumed.zip", &out, true);
    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].bytes_total, original);
    // As after the app was killed: the document is opened again.
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "resumed.zip", true)
        .unwrap();
    assert_eq!(
        s.bridge.plan(again.handle, &out, None).unwrap().output_dir,
        out
    );
    assert_eq!(s.bridge.start(again.handle, &out, None).unwrap(), run);
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_extracted(&out, &files);
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), 0);
    s.bridge.finish(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
}

#[test]
fn a_paused_kept_run_resumes_and_leaves_the_archive_alone() {
    let (s, files) = setup(3000);
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("kept");
    let (opened, run) = start_and_pause(&s, "kept.zip", &out, false);
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "kept.zip", false)
        .unwrap();
    s.bridge.start(again.handle, &out, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(!end.archive_emptied);
    assert_extracted(&out, &files);
    assert_eq!(fs::read(&s.archive).unwrap(), original);
}

#[test]
fn restoring_an_in_place_run_gives_back_what_is_left() {
    let (s, files) = setup(3000);
    let out = s.parent.join("restored");
    let (opened, run) = start_and_pause(&s, "restored.zip", &out, true);
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "restored.zip", true)
        .unwrap();
    assert_eq!(s.bridge.restore(&run).unwrap(), Restored::Rebuilt);
    assert!(s.bridge.list_runs().is_empty());
    assert!(!s.bridge.run_dir(&run).exists());
    s.bridge.release(again.handle);

    // What is left is a normal archive again: kept or extracted, every
    // file it gives matches, and with the first run's files it is all of
    // them.
    let rest = s.parent.join("rest");
    let opened = s
        .bridge
        .open(
            open_rw(&s.archive),
            "content://again",
            "restored.zip",
            false,
        )
        .unwrap();
    let run = s.bridge.start(opened.handle, &rest, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    let mut seen = 0;
    for (name, body) in &files {
        let first = out.join(name);
        let second = rest.join(name);
        if second.exists() {
            assert_eq!(&fs::read(&second).unwrap(), body, "{name}");
            seen += 1;
        } else {
            assert_eq!(&fs::read(&first).unwrap(), body, "{name}");
            seen += 1;
        }
    }
    assert_eq!(seen, files.len());
}

/// The bridge as built, not as the other tests set it: a document on
/// primary storage is extracted in place.
#[test]
fn the_bridge_as_built_extracts_in_place_on_primary_storage() {
    let (mut s, files) = setup(10);
    s.bridge.in_place = IN_PLACE;
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("off");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "off.zip", true)
        .unwrap();
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied, "{end:?}");
    assert_eq!(end.bytes_freed, original.len() as u64);
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), 0);
    assert_extracted(&out, &files);
}

/// Review item 1: a kept run whose document changed is forgotten, not
/// stuck: the identity check refuses the file handed over, and since the
/// run never touched its archive, dropping the progress loses nothing.
#[test]
fn a_kept_run_whose_document_changed_is_forgotten() {
    let (s, _) = setup(3000);
    let out = s.parent.join("changed");
    let (opened, run) = start_and_pause(&s, "changed.zip", &out, false);
    s.bridge.release(opened.handle);
    // Edited at the same URI: no longer the file the run began on.
    let mut f = OpenOptions::new().append(true).open(&s.archive).unwrap();
    f.write_all(b"appended by another app").unwrap();
    drop(f);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "changed.zip", false)
        .unwrap();
    assert_eq!(s.bridge.restore(&run).unwrap(), Restored::Forgotten);
    assert!(s.bridge.list_runs().is_empty());
    assert!(!s.bridge.run_dir(&run).exists());
    s.bridge.release(again.handle);
}

/// Restoring a kept run with no archive open drops its progress.
#[test]
fn a_kept_run_without_its_document_is_forgotten() {
    let (s, _) = setup(3000);
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("gone");
    let (opened, run) = start_and_pause(&s, "gone.zip", &out, false);
    s.bridge.release(opened.handle);
    assert_eq!(s.bridge.restore(&run).unwrap(), Restored::Forgotten);
    assert!(s.bridge.list_runs().is_empty());
    assert_eq!(fs::read(&s.archive).unwrap(), original);
}

/// Review item 5: an in-place run whose document is gone can be removed.
#[test]
fn an_in_place_run_without_its_document_is_forgotten_only_when_asked() {
    let (s, _) = setup(3000);
    let out = s.parent.join("cut");
    let (opened, run) = start_and_pause(&s, "cut.zip", &out, true);
    s.bridge.release(opened.handle);
    // Restore never drops it: the archive may only be out of reach (a
    // grant lost, the file moved), and moving it back would save it.
    let refused = s.bridge.restore(&run).unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Refused, "{}", refused.message);
    assert_eq!(s.bridge.list_runs().len(), 1);
    // The app asks the person, who says it is gone.
    fs::remove_file(&s.archive).unwrap();
    s.bridge.forget(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
    assert!(!s.bridge.run_dir(&run).exists());
    assert_eq!(s.bridge.forget(&run).unwrap_err().kind, ErrorKind::Internal);
}

/// Review item 2: on storage whose file numbers the system can't vouch for
/// (FUSE), the plan must count on extracting in place, as start does. The
/// knob is read from the environment, so this runs in a child of its own
/// and no other test sees it.
#[test]
fn the_plan_vouches_for_primary_storage_as_start_does() {
    let child = run_child(
        "bridge::tests::child_plans_where_file_numbers_are_unknown",
        &[
            ("BRIDGE_CHILD_PLAN", "1"),
            ("HATCHZIP_HELD_FILE_NUMBERS", "unknown"),
        ],
    );
    assert!(
        child.status.success(),
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("planned in place"));
}

/// The child of [`the_plan_vouches_for_primary_storage_as_start_does`].
#[test]
fn child_plans_where_file_numbers_are_unknown() {
    if std::env::var_os("BRIDGE_CHILD_PLAN").is_none() {
        return;
    }
    assert_eq!(
        std::env::var("HATCHZIP_HELD_FILE_NUMBERS").as_deref(),
        Ok("unknown")
    );
    let (s, _) = setup(40);
    let kept = {
        let o = s
            .bridge
            .open(open_rw(&s.archive), "content://kept", "kept.zip", false)
            .unwrap();
        let p = s
            .bridge
            .plan(o.handle, &s.parent.join("kept"), None)
            .unwrap();
        s.bridge.release(o.handle);
        p
    };
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "fuse.zip", true)
        .unwrap();
    let out = s.parent.join("fuse");
    let plan = s.bridge.plan(opened.handle, &out, None).unwrap();
    // Unvouched, the core refuses in place there and the plan is the kept one.
    assert!(
        plan.needed < kept.needed,
        "planned as kept: {plan:?} {kept:?}"
    );
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    println!("planned in place");
}

/// Review item 3: the app is told which file was emptied while the bridge
/// still holds it, so it deletes the document only if it is that file.
#[test]
fn an_emptied_archive_is_named_by_its_file_number() {
    let (s, _) = setup(10);
    let out = s.parent.join("numbered");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "numbered.zip", true)
        .unwrap();
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    s.bridge.release(opened.handle);
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    let meta = fs::metadata(&s.archive).unwrap();
    assert_eq!(meta.len(), 0);
    assert!(end.archive_emptied && !end.archive_left);
    assert_eq!(
        end.archive_inode,
        std::os::unix::fs::MetadataExt::ino(&meta)
    );
}

/// Review item 4: a run that finished before the app forgot it is listed
/// after a restart, with the emptied file's number, until it is finished,
/// and a new run of the same document does not inherit its folder.
#[test]
fn a_finished_run_the_app_never_forgot_is_listed_after_a_restart() {
    let (s, _) = setup(10);
    let out = s.parent.join("restart");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "restart.zip", true)
        .unwrap();
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    assert_eq!(wait(&s.bridge, &run).state, RunState::Finished);

    // The process dies before the app deletes the document. Nothing but the
    // missing journal marks the run as finished, so there is no window in
    // which a kill hides it.
    let restarted = Bridge::new(s.bridge.state_dir.clone());
    let listed = restarted.list_runs();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(listed[0].finished && listed[0].started);
    assert!(listed[0].in_place);
    assert_eq!(listed[0].document_uri, URI);
    let other = s.parent.join("someplace else");
    assert_eq!(restarted.output_for(&run, &other), other);
    restarted.finish(&run).unwrap();
    assert!(restarted.list_runs().is_empty());
    assert!(!restarted.run_dir(&run).exists());
}

#[test]
fn only_a_finished_run_can_be_finished() {
    let (s, _) = setup(1);
    assert_eq!(
        s.bridge.finish("0000000000000000").unwrap_err().kind,
        ErrorKind::Internal
    );
}

/// Runs this test binary again with `env`, running only `child`, which a
/// crash point is expected to stop.
fn run_child(child: &str, env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", child, "--nocapture", "--test-threads=1"]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// The child of [`a_run_past_its_last_commit_is_finished_by_start`]: one
/// in-place run until a crash point stops it. Does nothing in a normal run.
#[test]
fn child_runs_until_it_crashes() {
    let (Some(archive), Some(state), Some(out)) = (
        std::env::var_os("BRIDGE_CHILD_ARCHIVE"),
        std::env::var_os("BRIDGE_CHILD_STATE"),
        std::env::var_os("BRIDGE_CHILD_OUT"),
    ) else {
        return;
    };
    let primary = std::env::var_os("BRIDGE_CHILD_KEEP").is_none();
    let mut bridge = Bridge::new(PathBuf::from(state));
    bridge.in_place = true;
    let opened = bridge
        .open(open_rw(Path::new(&archive)), URI, "orphan.zip", primary)
        .unwrap();
    let run = bridge.start(opened.handle, Path::new(&out), None).unwrap();
    let end = wait(&bridge, &run);
    panic!("the run ended {:?} without crashing", end.state);
}

/// Runs a child until a run of the archive is stopped right after its last
/// commit was journaled.
fn crash_past_the_last_commit(s: &Setup, out: &Path, keep: bool) {
    let state = s.bridge.state_dir.clone();
    let journal = state.join(RUNS).join(run_key(URI)).join("journal");
    let mut env = vec![
        ("BRIDGE_CHILD_ARCHIVE", s.archive.to_str().unwrap()),
        ("BRIDGE_CHILD_STATE", state.to_str().unwrap()),
        ("BRIDGE_CHILD_OUT", out.to_str().unwrap()),
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "0"),
    ];
    if keep {
        env.push(("BRIDGE_CHILD_KEEP", "1"));
    }
    for _ in 0..50 {
        let child = run_child("bridge::tests::child_runs_until_it_crashes", &env);
        assert!(
            !child.status.success(),
            "the child finished:\n{}",
            String::from_utf8_lossy(&child.stdout)
        );
        let j: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        if j["done"] == serde_json::Value::Bool(true) {
            return;
        }
    }
    panic!("the journal never got to its last commit");
}

/// The orphan branch of start, and `Slot::finished`: a run killed after its
/// last commit was journaled is finished without cutting the archive again.
#[test]
fn a_run_past_its_last_commit_is_finished_by_start() {
    let (s, files) = setup(6);
    let out = s.parent.join("orphan");
    crash_past_the_last_commit(&s, &out, false);

    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "orphan.zip", true)
        .unwrap();
    let plan = s.bridge.plan(opened.handle, &out, None).unwrap();
    assert_eq!(plan.needed, 0);
    assert_eq!(plan.output_dir, out);
    assert!(!plan.archive_kept_whole);
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = s.bridge.progress(&run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    let left = fs::metadata(&s.archive).unwrap().len();
    // Past its last commit the archive is not cut again: what it still holds
    // stays, and only an empty file is reported as emptied.
    assert_eq!(end.archive_emptied, left == 0);
    assert_eq!(end.archive_left, left > 0);
    assert_extracted(&out, &files);
    assert!(!s.bridge.paths(&run, "orphan.zip").journal.exists());
    s.bridge.finish(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
}

/// Review item 6: a kept run past its last commit plans as kept.
#[test]
fn a_kept_run_past_its_last_commit_plans_as_kept() {
    let (s, files) = setup(6);
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("kept orphan");
    crash_past_the_last_commit(&s, &out, true);
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "orphan.zip", false)
        .unwrap();
    let plan = s.bridge.plan(opened.handle, &out, None).unwrap();
    assert_eq!(plan.needed, 0);
    assert!(plan.archive_kept_whole);
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = s.bridge.progress(&run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(!end.archive_emptied && !end.archive_left);
    assert_eq!(fs::read(&s.archive).unwrap(), original);
    assert_extracted(&out, &files);
}

/// An in-place run whose document changed is not dropped behind the
/// person's back: the refusal comes back, and the run stays listed.
#[test]
fn an_in_place_run_whose_document_changed_is_not_forgotten() {
    let (s, _) = setup(3000);
    let out = s.parent.join("changed in place");
    let (opened, run) = start_and_pause(&s, "changed.zip", &out, true);
    s.bridge.release(opened.handle);
    let mut f = OpenOptions::new().append(true).open(&s.archive).unwrap();
    f.write_all(b"appended by another app").unwrap();
    drop(f);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "changed.zip", true)
        .unwrap();
    let refused = s.bridge.restore(&run).unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Refused, "{}", refused.message);
    assert_eq!(s.bridge.list_runs().len(), 1);
    s.bridge.release(again.handle);
}

/// Review item 3: a run whose record was written but whose journal is not
/// there (killed while starting, or as the core finished, before anything
/// marked it) is listed as finished, can be finished, and lends nobody its
/// folder.
#[test]
fn a_record_without_a_journal_is_a_finished_run() {
    let (s, _) = setup(1);
    let key = run_key(URI);
    let dir = s.bridge.run_dir(&key);
    write_record(
        &dir,
        &Record {
            uri: URI.into(),
            name: "old.zip".into(),
            output: s.parent.join("old"),
            keep: false,
            started: false,
        },
    )
    .unwrap();
    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(listed[0].finished && listed[0].in_place);
    // Killed before the journal: the app says nothing was changed, not
    // that the run finished.
    assert!(!listed[0].started);
    let chosen = s.parent.join("new");
    assert_eq!(s.bridge.output_for(&key, &chosen), chosen);
    s.bridge.finish(&key).unwrap();
    assert!(!dir.exists());
}

/// A record from before `started` existed is of a run that began.
#[test]
fn an_old_record_is_of_a_run_that_began() {
    let record: Record =
        serde_json::from_str(r#"{"uri":"u","name":"a.zip","output":"/o","keep":false}"#).unwrap();
    assert!(record.started);
}

/// A run that failed after the core dropped its journal is listed as
/// finished, and finish ends it instead of refusing a run it listed so.
#[test]
fn a_failed_run_without_its_journal_can_be_finished() {
    let (s, _) = setup(5);
    let out = s.parent.join("failed");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "failed.zip", true)
        .unwrap();
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    assert_eq!(wait(&s.bridge, &run).state, RunState::Finished);
    *lock(&s.bridge.slot(&run).unwrap().end) = (
        RunState::Failed,
        Some(BridgeError::new(ErrorKind::Io, "failed at the end")),
        Ended::default(),
    );
    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(listed[0].finished && listed[0].started);
    s.bridge.finish(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
    s.bridge.release(opened.handle);
}

/// Like [`make_zip`], with every entry AES encrypted under `password`.
fn make_encrypted_zip(path: &Path, count: usize, password: &str) -> Vec<(String, Vec<u8>)> {
    let mut w = zip::ZipWriter::new(File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .with_aes_encryption(zip::AesMode::Aes256, password);
    let mut files = Vec::new();
    for i in 0..count {
        let name = format!("dir{}/file{i}.txt", i % 7);
        let body: Vec<u8> = (0..(512 + i * 13)).map(|n| (n * 31 + i) as u8).collect();
        w.start_file(name.as_str(), opts).unwrap();
        w.write_all(&body).unwrap();
        files.push((name, body));
    }
    w.finish().unwrap();
    files
}

/// Every file under `dir`, read whole.
fn every_file(dir: &Path) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(every_file(&path));
        } else if let Ok(bytes) = fs::read(&path) {
            out.push(bytes);
        }
    }
    out
}

#[test]
fn asks_for_the_password_again_after_a_wrong_one_and_after_a_restart() {
    const PASSWORD: &str = "correct horse battery";
    let (s, _) = setup(0);
    let files = make_encrypted_zip(&s.archive, 3000, PASSWORD);
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("secret");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "secret.zip", true)
        .unwrap();

    // No password, then a wrong one: refused by the plan and by start,
    // before anything is written or cut.
    let e = s.bridge.plan(opened.handle, &out, None).unwrap_err();
    assert_eq!(e.kind, ErrorKind::PasswordNeeded, "{}", e.message);
    let e = s
        .bridge
        .plan(opened.handle, &out, Some("wrong"))
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert!(
        !e.message.contains("wrong"),
        "the message repeats the password"
    );
    let e = s
        .bridge
        .start(opened.handle, &out, Some("wrong"))
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert!(s.bridge.list_runs().is_empty());
    assert!(!out.exists());
    assert_eq!(fs::read(&s.archive).unwrap(), original);

    // The right one plans and starts.
    let plan = s.bridge.plan(opened.handle, &out, Some(PASSWORD)).unwrap();
    assert!(!plan.archive_kept_whole);
    let run = s.bridge.start(opened.handle, &out, Some(PASSWORD)).unwrap();
    s.bridge.cancel(&run);
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
    s.bridge.release(opened.handle);

    // Nothing the app keeps holds the password.
    for bytes in every_file(&s.bridge.state_dir) {
        assert!(
            !bytes
                .windows(PASSWORD.len())
                .any(|w| w == PASSWORD.as_bytes()),
            "a state file holds the password"
        );
    }

    // As after the app was killed: a new bridge, the document opened again.
    // The paused run needs the password again, and goes on with it.
    let bridge = Bridge {
        in_place: true,
        ..Bridge::new(s.bridge.state_dir.clone())
    };
    assert_eq!(bridge.list_runs().len(), 1);
    let again = bridge
        .open(open_rw(&s.archive), URI, "secret.zip", true)
        .unwrap();
    let e = bridge.plan(again.handle, &out, None).unwrap_err();
    assert_eq!(e.kind, ErrorKind::PasswordNeeded, "{}", e.message);
    let e = bridge.start(again.handle, &out, Some("wrong")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert_eq!(bridge.list_runs().len(), 1);
    assert_eq!(
        bridge
            .plan(again.handle, &out, Some(PASSWORD))
            .unwrap()
            .output_dir,
        out
    );
    assert_eq!(
        bridge.start(again.handle, &out, Some(PASSWORD)).unwrap(),
        run
    );
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_extracted(&out, &files);
    bridge.finish(&run).unwrap();
    assert!(bridge.list_runs().is_empty());
}

/// A document another app shared read only ("Open with", the share sheet)
/// is extracted with the archive kept, even on primary storage, and never
/// written to.
#[test]
fn a_read_only_document_is_extracted_and_kept() {
    let (s, files) = setup(300);
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("shared");
    let opened = s
        .bridge
        .open(File::open(&s.archive).unwrap(), URI, "shared.zip", true)
        .unwrap();
    let run = s.bridge.start(opened.handle, &out, None).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(!end.archive_emptied);
    assert_eq!(end.bytes_freed, 0);
    assert_extracted(&out, &files);
    assert_eq!(fs::read(&s.archive).unwrap(), original);
}

/// A run that cuts its archive does not go on through a read-only
/// descriptor; it waits for the archive to be picked again.
#[test]
fn an_in_place_run_is_not_continued_read_only() {
    let (s, _) = setup(3000);
    let out = s.parent.join("cut");
    let (opened, run) = start_and_pause(&s, "cut.zip", &out, true);
    s.bridge.release(opened.handle);
    let len = fs::metadata(&s.archive).unwrap().len();
    let again = s
        .bridge
        .open(File::open(&s.archive).unwrap(), URI, "cut.zip", true)
        .unwrap();
    let e = s.bridge.start(again.handle, &out, None).unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotInPlace);
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), len);
    let runs = s.bridge.list_runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run, run);
    s.bridge.release(again.handle);
}
