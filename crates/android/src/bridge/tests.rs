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
    // As it will be once IN_PLACE is on; `in_place_is_off_for_now` covers
    // the bridge as built.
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
    let plan = s.bridge.plan(opened.handle, &out).unwrap();
    assert_eq!(plan.output_dir, out);
    assert!(plan.needed > 0 && plan.free > 0);
    // Looking writes nothing.
    assert!(!s.bridge.state_dir.join(RUNS).exists());

    let run = s.bridge.start(opened.handle, &out).unwrap();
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
        s.bridge.plan(opened.handle, &out).unwrap_err().kind,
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
    let run = s.bridge.start(opened.handle, &out).unwrap();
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
        s.bridge.plan(again.handle, &elsewhere).unwrap().output_dir,
        out
    );
    // The run goes on with the archive handed over again.
    let resumed = s.bridge.start(again.handle, &elsewhere).unwrap();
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
fn refuses_a_descriptor_it_may_not_write_through() {
    let (s, _) = setup(1);
    let read_only = File::open(&s.archive).unwrap();
    let e = s
        .bridge
        .open(read_only, URI, "picked.zip", false)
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
        .plan(opened.handle, &s.parent.join("broken"))
        .unwrap_err();
    assert_ne!(e.kind, ErrorKind::Internal);
    assert!(!e.message.is_empty());
    assert!(
        s.bridge
            .start(opened.handle, &s.parent.join("broken"))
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
    let e = s.bridge.plan(opened.handle, &out).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused, "{}", e.message);
    let e = s.bridge.start(opened.handle, &out).unwrap_err();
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
        error: None,
    })
    .unwrap();
    assert_eq!(snap["state"], "Paused");
    assert_eq!(snap["bytesDone"], 1);
    assert_eq!(snap["filesTotal"], 4);
    assert_eq!(snap["bytesFreed"], 5);
    assert_eq!(snap["archiveEmptied"], true);
}

/// Starts a run of `name` into `out` and asks it to stop at once.
fn start_and_pause(s: &Setup, name: &str, out: &Path, primary: bool) -> (Opened, String) {
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, name, primary)
        .unwrap();
    let run = s.bridge.start(opened.handle, out).unwrap();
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
        let p = s.bridge.plan(o.handle, &other.path().join("copy")).unwrap();
        s.bridge.release(o.handle);
        p
    };
    let plan = s.bridge.plan(opened.handle, &out).unwrap();
    // In place needs room for about a batch, not for every file.
    assert!(plan.needed < kept_plan.needed, "{plan:?} {kept_plan:?}");

    let run = s.bridge.start(opened.handle, &out).unwrap();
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
    assert_eq!(s.bridge.plan(again.handle, &out).unwrap().output_dir, out);
    assert_eq!(s.bridge.start(again.handle, &out).unwrap(), run);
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
    s.bridge.start(again.handle, &out).unwrap();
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
    // Without the archive there is nothing to rebuild.
    assert_eq!(
        s.bridge.restore(&run).unwrap_err().kind,
        ErrorKind::Internal
    );
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "restored.zip", true)
        .unwrap();
    s.bridge.restore(&run).unwrap();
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
    let run = s.bridge.start(opened.handle, &rest).unwrap();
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

#[test]
fn in_place_is_off_for_now() {
    let (mut s, files) = setup(10);
    s.bridge.in_place = IN_PLACE;
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("off");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "off.zip", true)
        .unwrap();
    let run = s.bridge.start(opened.handle, &out).unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert_eq!(end.archive_emptied, IN_PLACE);
    if !IN_PLACE {
        assert_eq!(fs::read(&s.archive).unwrap(), original);
    }
    assert_extracted(&out, &files);
}

/// A kept run whose document changed is forgotten, not stuck: the identity
/// check refuses the file handed over, and since the run never touched its
/// archive, dropping the progress loses nothing.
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
    s.bridge.restore(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
    assert!(!s.bridge.run_dir(&run).exists());
    s.bridge.release(again.handle);
}
