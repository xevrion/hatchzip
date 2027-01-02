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
    let plan = s.bridge.plan(opened.handle, &out, None, false).unwrap();
    assert_eq!(plan.output_dir, out);
    assert!(plan.needed > 0 && plan.free > 0);
    // In place never needs more than keeping the archive would.
    assert!(plan.normal_needs >= plan.needed, "{plan:?}");
    // Looking writes nothing.
    assert!(!s.bridge.state_dir.join(RUNS).exists());

    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
        s.bridge
            .plan(opened.handle, &out, None, false)
            .unwrap_err()
            .kind,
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
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    // The card says what the Progress screen said when it paused.
    assert_eq!(listed[0].bytes_done, end.bytes_done);
    assert_eq!(listed[0].bytes_total, end.bytes_total);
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
            .plan(again.handle, &elsewhere, None, false)
            .unwrap()
            .output_dir,
        out
    );
    // The run goes on with the archive handed over again.
    let resumed = s
        .bridge
        .start(again.handle, &elsewhere, None, None, false)
        .unwrap();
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
    s.bridge.restore(&run, None).unwrap();
    assert!(s.bridge.list_runs().is_empty());
    assert!(!s.bridge.run_dir(&run).exists());
    assert_eq!(fs::read(&s.archive).unwrap(), original);
    assert_eq!(
        s.bridge.restore(&run, None).unwrap_err().kind,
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
        .plan(opened.handle, &s.parent.join("broken"), None, false)
        .unwrap_err();
    assert_ne!(e.kind, ErrorKind::Internal);
    assert!(!e.message.is_empty());
    assert!(
        s.bridge
            .start(opened.handle, &s.parent.join("broken"), None, None, false)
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
    let e = s.bridge.plan(opened.handle, &out, None, false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused, "{}", e.message);
    let e = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap_err();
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
    let e = anyhow::Error::new(hatchzip_core::engine::CaseClash::new(
        "'Readme.txt' and 'README.txt' differ only in case",
    ));
    assert_eq!(BridgeError::from_core(&e).detail, Some(Detail::CaseClash));
    assert_eq!(
        BridgeError::from_core(&anyhow::anyhow!("other")).detail,
        None
    );

    let short = fits(session::SpacePlan {
        needed: 10,
        free: 4,
        keep_free: 0,
        fits: false,
        freed: 0,
        free_after: 0,
        keep_archive: false,
        normal_needs: 10,
        in_place_needs: 10,
        either: true,
        reclaims: true,
        solid_block_bound: false,
        archive_kept_whole: false,
        file_bound: None,
        in_place_estimated: false,
        shared: 0,
        snapshot: 0,
        shared_bound: false,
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
        parts_emptied: vec![EmptiedPart {
            uri: "content://x".into(),
            inode: 8,
        }],
        error: None,
    })
    .unwrap();
    assert_eq!(snap["partsEmptied"][0]["uri"], "content://x");
    assert_eq!(snap["partsEmptied"][0]["inode"], 8);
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
    let report = crate::jni_api::answer(Ok(RestoreReport {
        how: Restored::Rebuilt,
        changed: 1,
        unchecked: 7,
        changed_names: vec!["a/b.txt".into()],
        unchecked_names: vec!["c.bin".into(), "d.bin".into()],
    }));
    // NativeEngineTest.readsWhatARestoreLeft reads this very answer.
    assert_eq!(
        report,
        r#"{"ok":{"changed":1,"changedNames":["a/b.txt"],"how":"Rebuilt","unchecked":7,"uncheckedNames":["c.bin","d.bin"]}}"#
    );
}

/// Starts a run of `name` into `out` and asks it to stop at once.
fn start_and_pause(s: &Setup, name: &str, out: &Path, primary: bool) -> (Opened, String) {
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, name, primary)
        .unwrap();
    let run = s
        .bridge
        .start(opened.handle, out, None, None, false)
        .unwrap();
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
            .plan(o.handle, &other.path().join("copy"), None, false)
            .unwrap();
        s.bridge.release(o.handle);
        p
    };
    let plan = s.bridge.plan(opened.handle, &out, None, false).unwrap();
    // In place needs room for about a batch, not for every file.
    assert!(plan.needed < kept_plan.needed, "{plan:?} {kept_plan:?}");
    // The default folder is never judged by volume: a document the provider
    // opened on the lower file system and an output path through FUSE have
    // different device numbers on the same storage.
    assert!(!plan.kept_for_other_volume);
    assert!(!plan.kept_not_in_place);

    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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

/// A `.tar.zst` in one zstd frame with no checksum (`encode_all` writes
/// none) can't give back any of its space as it is extracted, so the run
/// keeps it, as the CLI refuses it without `--keep-archive`. The plan says
/// that is why, so the Check screen can, and the archive comes out of the
/// run as it went in.
#[test]
fn an_archive_refused_in_place_is_kept_and_the_plan_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("one-frame.tar.zst");
    let mut files = Vec::new();
    let mut tar = tar::Builder::new(Vec::new());
    for i in 0..40 {
        let name = format!("docs/note{i}.txt");
        let body: Vec<u8> = (0..(2000 + i * 17)).map(|n| (n % 251) as u8).collect();
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, &name, body.as_slice())
            .unwrap();
        files.push((name, body));
    }
    let tar = tar.into_inner().unwrap();
    fs::write(&archive, zstd::encode_all(tar.as_slice(), 3).unwrap()).unwrap();
    let original = fs::read(&archive).unwrap();
    let mut bridge = Bridge::new(dir.path().join("state"));
    bridge.in_place = true;
    let out = dir.path().join("Download/HatchZip/one-frame");

    let opened = bridge
        .open(open_rw(&archive), URI, "one-frame.tar.zst", true)
        .unwrap();
    let plan = bridge.plan(opened.handle, &out, None, false).unwrap();
    assert!(plan.kept_not_in_place, "{plan:?}");
    assert!(!plan.kept_for_other_volume);
    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(!end.archive_emptied);
    assert_eq!(end.bytes_freed, 0);
    assert_extracted(&out, &files);
    assert_eq!(fs::read(&archive).unwrap(), original);
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}

/// A folder the person chose on another volume (an SD card for an archive
/// on the phone): cutting the archive would free nothing there, so the run
/// keeps it, the plan says why, and the record keeps the folder's grant
/// for a resume after the app is killed.
#[test]
fn an_output_on_another_volume_keeps_the_archive() {
    const TREE: &str = "content://com.android.externalstorage.documents/tree/1234-ABCD%3AFiles";
    let (s, files) = setup(3000);
    let original = fs::read(&s.archive).unwrap();
    let out = s.parent.join("elsewhere");
    let in_place = {
        let o = s
            .bridge
            .open(open_rw(&s.archive), URI, "elsewhere.zip", true)
            .unwrap();
        let p = s.bridge.plan(o.handle, &out, None, false).unwrap();
        s.bridge.release(o.handle);
        p
    };
    assert!(!in_place.kept_for_other_volume);
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "elsewhere.zip", true)
        .unwrap();
    let plan = s.bridge.plan(opened.handle, &out, None, true).unwrap();
    assert!(plan.kept_for_other_volume, "{plan:?}");
    // Room for every file, as for any extractor that keeps the archive.
    assert!(plan.needed > in_place.needed, "{plan:?} {in_place:?}");

    let run = s
        .bridge
        .start(opened.handle, &out, None, Some(TREE), true)
        .unwrap();
    s.bridge.cancel(&run);
    let paused = wait(&s.bridge, &run);
    assert_eq!(paused.state, RunState::Paused, "{:?}", paused.error);
    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1);
    assert!(!listed[0].in_place);
    assert_eq!(listed[0].output_tree_uri.as_deref(), Some(TREE));
    // Killed and opened again: the run goes on, kept, into the same folder,
    // and the plan still says why.
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "elsewhere.zip", true)
        .unwrap();
    let resumed = s.bridge.plan(again.handle, &out, None, false).unwrap();
    assert!(resumed.kept_for_other_volume, "{resumed:?}");
    assert_eq!(
        s.bridge
            .start(again.handle, &out, None, None, false)
            .unwrap(),
        run
    );
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(!end.archive_emptied);
    assert_eq!(end.bytes_freed, 0);
    assert_extracted(&out, &files);
    assert_eq!(fs::read(&s.archive).unwrap(), original);
    s.bridge.finish(&run).unwrap();
    s.bridge.release(again.handle);
}

#[test]
fn a_paused_in_place_run_resumes_from_the_same_document() {
    let (s, files) = setup(3000);
    let original = fs::metadata(&s.archive).unwrap().len();
    let out = s.parent.join("resumed");
    let (opened, run) = start_and_pause(&s, "resumed.zip", &out, true);
    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1);
    // Out is counted in output bytes, freed in archive bytes, as the
    // Progress screen counts them.
    let paused = s.bridge.progress(&run);
    assert_eq!(listed[0].bytes_done, paused.bytes_done);
    assert_eq!(listed[0].bytes_total, paused.bytes_total);
    assert_eq!(listed[0].bytes_freed, paused.bytes_freed);
    assert!(listed[0].bytes_freed <= original);
    // As after the app was killed: the document is opened again.
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "resumed.zip", true)
        .unwrap();
    assert_eq!(
        s.bridge
            .plan(again.handle, &out, None, false)
            .unwrap()
            .output_dir,
        out
    );
    assert_eq!(
        s.bridge
            .start(again.handle, &out, None, None, false)
            .unwrap(),
        run
    );
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_extracted(&out, &files);
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), 0);
    s.bridge.finish(&run).unwrap();
    assert!(s.bridge.list_runs().is_empty());
}

/// A kept run frees nothing, so the journal alone would say nothing is out.
/// The card shows what the Progress screen showed when it paused.
#[test]
fn a_paused_kept_run_is_listed_with_what_is_out() {
    let (s, _) = setup(3000);
    let out = s.parent.join("kept");
    let (_opened, run) = start_and_pause(&s, "kept.zip", &out, false);
    let paused = s.bridge.progress(&run);
    assert_eq!(paused.bytes_freed, 0);
    let listed = s.bridge.list_runs();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].bytes_done, paused.bytes_done);
    assert_eq!(listed[0].bytes_total, paused.bytes_total);
    assert_eq!(listed[0].bytes_freed, 0);

    // However far it got: where the journal of a kept run says 0, the card
    // still reads what the run had out.
    let slot = s.bridge.slot(&run).unwrap();
    let half = paused.bytes_total / 2;
    slot.done.store(half, Ordering::Relaxed);
    slot.save_out();
    let listed = s.bridge.list_runs();
    assert_eq!(listed[0].bytes_done, half);
    assert_eq!(listed[0].bytes_freed, 0);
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
    s.bridge
        .start(again.handle, &out, None, None, false)
        .unwrap();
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
    assert_eq!(s.bridge.restore(&run, None).unwrap().how, Restored::Rebuilt);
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
    let run = s
        .bridge
        .start(opened.handle, &rest, None, None, false)
        .unwrap();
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
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    assert_eq!(
        s.bridge.restore(&run, None).unwrap().how,
        Restored::Forgotten
    );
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
    assert_eq!(
        s.bridge.restore(&run, None).unwrap().how,
        Restored::Forgotten
    );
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
    let refused = s.bridge.restore(&run, None).unwrap_err();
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
            .plan(o.handle, &s.parent.join("kept"), None, false)
            .unwrap();
        s.bridge.release(o.handle);
        p
    };
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "fuse.zip", true)
        .unwrap();
    let out = s.parent.join("fuse");
    let plan = s.bridge.plan(opened.handle, &out, None, false).unwrap();
    // Unvouched, the core refuses in place there and the plan is the kept one.
    assert!(
        plan.needed < kept.needed,
        "planned as kept: {plan:?} {kept:?}"
    );
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    println!("planned in place");
}

/// Names shared storage refuses: the plan lists the first ones with the
/// names they get, and the run extracts them under those. In a child, with
/// Android's rules forced, as on a phone.
#[test]
fn renames_what_shared_storage_refuses() {
    let out = run_child(
        "bridge::tests::child_renames_what_shared_storage_refuses",
        &[
            ("BRIDGE_CHILD_RENAMES", "1"),
            ("HATCHZIP_ANDROID_RULES", "1"),
        ],
    );
    let said = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("renamed and extracted"), "{said}{stderr}");
}

#[test]
fn child_renames_what_shared_storage_refuses() {
    if std::env::var_os("BRIDGE_CHILD_RENAMES").is_none() {
        return;
    }
    let (s, _) = setup(0);
    let names = [
        // Numbered: `ab：c.txt` is `AB：C.txt` but for case.
        ("ab:c.txt", "ab\u{ff1a}c (2).txt"),
        ("AB\u{ff1a}C.txt", "AB\u{ff1a}C.txt"),
        ("what?/x.txt", "what\u{ff1f}/x.txt"),
        ("end.", "end"),
    ];
    let mut w = zip::ZipWriter::new(File::create(&s.archive).unwrap());
    for (i, (name, _)) in names.iter().enumerate() {
        w.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(&[i as u8; 100]).unwrap();
    }
    w.finish().unwrap();
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "names.zip", true)
        .unwrap();
    let out = s.parent.join("names");
    let plan = s.bridge.plan(opened.handle, &out, None, false).unwrap();
    assert_eq!(plan.renamed_count, 3, "{plan:?}");
    let pair = |from: &str, to: &str| RenamedName {
        from: from.into(),
        to: to.into(),
    };
    assert!(
        plan.renamed_names
            .contains(&pair("ab:c.txt", "ab\u{ff1a}c (2).txt")),
        "{plan:?}"
    );
    assert!(
        plan.renamed_names.contains(&pair("what?", "what\u{ff1f}")),
        "{plan:?}"
    );
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["renamedCount"], 3);
    assert_eq!(
        json["renamedNames"][0]["to"],
        plan.renamed_names[0].to.as_str()
    );
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    for (i, (_, to)) in names.iter().enumerate() {
        assert_eq!(fs::read(out.join(to)).unwrap(), [i as u8; 100], "{to}");
    }
    println!("renamed and extracted");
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
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    let name = std::env::var("BRIDGE_CHILD_NAME").unwrap_or_else(|_| "orphan.zip".into());
    let mut bridge = Bridge::new(PathBuf::from(state));
    bridge.in_place = true;
    let opened = bridge
        .open(open_rw(Path::new(&archive)), URI, &name, primary)
        .unwrap();
    let run = bridge
        .start(opened.handle, Path::new(&out), None, None, false)
        .unwrap();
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
    let plan = s.bridge.plan(opened.handle, &out, None, false).unwrap();
    assert_eq!(plan.needed, 0);
    assert_eq!(plan.output_dir, out);
    assert!(!plan.archive_kept_whole);
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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

/// A run that goes on after it was killed counts every file in the archive,
/// the ones the first run extracted included, not only those it has left.
#[test]
fn a_run_that_goes_on_counts_the_files_already_out() {
    let (s, files) = setup(6);
    let out = s.parent.join("counted");
    let state = s.bridge.state_dir.clone();
    // A first run that began here, so its record holds the count, killed
    // after two of its six one-entry batches.
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "orphan.zip", true)
        .unwrap();
    let journal = state.join(RUNS).join(run_key(URI)).join("journal");
    let child = run_child(
        "bridge::tests::child_runs_until_it_crashes",
        &[
            ("BRIDGE_CHILD_ARCHIVE", s.archive.to_str().unwrap()),
            ("BRIDGE_CHILD_STATE", state.to_str().unwrap()),
            ("BRIDGE_CHILD_OUT", out.to_str().unwrap()),
            ("HATCHZIP_BATCH_ENTRIES", "1"),
            ("HATCHZIP_CRASH_AT", "after-journal"),
            ("HATCHZIP_CRASH_AFTER", "2"),
        ],
    );
    assert!(!child.status.success(), "the child finished");
    assert!(journal.exists());
    let listed = s.bridge.list_runs();
    assert!(listed[0].bytes_done > 0 && listed[0].bytes_done < listed[0].bytes_total);

    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert_eq!(end.files_total, files.len() as u64);
    assert_eq!(end.files_done, files.len() as u64);
    assert_extracted(&out, &files);
    s.bridge.finish(&run).unwrap();
}

/// Restore of a run past its last commit is refused, as there is nothing to
/// put back, with a detail the app turns into "tap Continue". The run and
/// its files stay, and Continue still finishes it.
#[test]
fn restoring_a_run_past_its_last_commit_says_continue() {
    let (s, files) = setup(6);
    let out = s.parent.join("all-out");
    crash_past_the_last_commit(&s, &out, false);

    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "orphan.zip", true)
        .unwrap();
    let refused = s.bridge.restore(&run_key(URI), None).unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Refused, "{refused:?}");
    assert_eq!(refused.detail, Some(Detail::AllExtracted), "{refused:?}");
    assert_eq!(s.bridge.list_runs().len(), 1);

    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    assert_eq!(s.bridge.progress(&run).state, RunState::Finished);
    assert_extracted(&out, &files);
    s.bridge.finish(&run).unwrap();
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
    let plan = s.bridge.plan(opened.handle, &out, None, false).unwrap();
    assert_eq!(plan.needed, 0);
    assert!(plan.archive_kept_whole);
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    let refused = s.bridge.restore(&run, None).unwrap_err();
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
            tree: None,
            parts: Vec::new(),
            output_tree: None,
            kept_for_other_volume: false,
            inode: None,
            files_total: 0,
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
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    let e = s.bridge.plan(opened.handle, &out, None, false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::PasswordNeeded, "{}", e.message);
    let e = s
        .bridge
        .plan(opened.handle, &out, Some("wrong"), false)
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert!(
        !e.message.contains("wrong"),
        "the message repeats the password"
    );
    let e = s
        .bridge
        .start(opened.handle, &out, Some("wrong"), None, false)
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert!(s.bridge.list_runs().is_empty());
    assert!(!out.exists());
    assert_eq!(fs::read(&s.archive).unwrap(), original);

    // The right one plans and starts.
    let plan = s
        .bridge
        .plan(opened.handle, &out, Some(PASSWORD), false)
        .unwrap();
    assert!(!plan.archive_kept_whole);
    let run = s
        .bridge
        .start(opened.handle, &out, Some(PASSWORD), None, false)
        .unwrap();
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
    let e = bridge.plan(again.handle, &out, None, false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::PasswordNeeded, "{}", e.message);
    let e = bridge
        .start(again.handle, &out, Some("wrong"), None, false)
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert_eq!(bridge.list_runs().len(), 1);
    assert_eq!(
        bridge
            .plan(again.handle, &out, Some(PASSWORD), false)
            .unwrap()
            .output_dir,
        out
    );
    assert_eq!(
        bridge
            .start(again.handle, &out, Some(PASSWORD), None, false)
            .unwrap(),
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
    let run = s
        .bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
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
    let e = s
        .bridge
        .start(again.handle, &out, None, None, false)
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotInPlace);
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), len);
    let runs = s.bridge.list_runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run, run);
    s.bridge.release(again.handle);
}

/// A folder inside Download: Android 11 and later never grant the root of
/// Download through the folder picker.
const TREE: &str = "content://com.android.externalstorage.documents/tree/primary%3ADownload%2FGame";

fn part_uri(name: &str) -> String {
    format!("{TREE}/document/primary%3ADownload%2FGame%2F{name}")
}

/// The volumes `names` in `dir`, as the app hands them over after finding
/// them through the folder grant: `None` for one that is not there.
fn parts(dir: &Path, names: &[String]) -> (Part, Vec<Part>) {
    let mut all = names.iter().map(|n| {
        let path = dir.join(n);
        Part {
            file: path.exists().then(|| open_rw(&path)),
            uri: part_uri(n),
            name: n.clone(),
        }
    });
    let first = all.next().unwrap();
    (first, all.collect())
}

fn listing(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// A 7z of `count` files, one block each so the cuts free space as it goes.
fn sevenz_bytes(count: usize) -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    let mut files = Vec::new();
    for i in 0..count {
        let name = format!("dir{}/file{i}.bin", i % 5);
        let body: Vec<u8> = (0..(4096 + i * 37))
            .map(|n| (n * 7 + i * 3) as u8)
            .collect();
        w.push_archive_entry(ArchiveEntry::new_file(&name), Some(body.as_slice()))
            .unwrap();
        files.push((name, body));
    }
    (w.finish().unwrap().into_inner(), files)
}

/// The segments of a native split ZIP holding what `zip` holds, a ZIP of
/// one file without a comment or ZIP64 records, cut at `cut` and where its
/// central directory starts, as `zip -s` names them `.z01`, `.z02`, `.zip`.
/// Every offset in the index becomes a disk and an offset in that segment,
/// counting the split marker the first one starts with.
fn split_zip_segments(zip: &[u8], cut: usize) -> Vec<Vec<u8>> {
    let u16_at = |b: &[u8], i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let eocd = zip.len() - 22;
    assert_eq!(u32_at(zip, eocd), 0x0605_4b50, "a ZIP without a comment");
    let (count, cd_at) = (u16_at(zip, eocd + 10), u32_at(zip, eocd + 16));
    let marker = b"PK\x07\x08";
    let mut joined = marker.to_vec();
    joined.extend_from_slice(&zip[..cd_at]);
    let cd_start = joined.len();
    let starts = [0, cut, cd_start];
    let place = |p: usize| {
        let d = starts.partition_point(|&x| x <= p) - 1;
        (d, p - starts[d])
    };
    let mut at = cd_at;
    for _ in 0..count {
        let len = 46 + u16_at(zip, at + 28) + u16_at(zip, at + 30) + u16_at(zip, at + 32);
        let mut r = zip[at..at + len].to_vec();
        let (disk, off) = place(u32_at(zip, at + 42) + marker.len());
        r[34..36].copy_from_slice(&(disk as u16).to_le_bytes());
        r[42..46].copy_from_slice(&(off as u32).to_le_bytes());
        joined.extend(r);
        at += len;
    }
    let cd_size = joined.len() - cd_start;
    joined.extend(0x0605_4b50u32.to_le_bytes());
    joined.extend(2u16.to_le_bytes());
    joined.extend(2u16.to_le_bytes());
    joined.extend((count as u16).to_le_bytes());
    joined.extend((count as u16).to_le_bytes());
    joined.extend((cd_size as u32).to_le_bytes());
    joined.extend(0u32.to_le_bytes());
    joined.extend(0u16.to_le_bytes());
    vec![
        joined[..cut].to_vec(),
        joined[cut..cd_start].to_vec(),
        joined[cd_start..].to_vec(),
    ]
}

#[test]
fn finds_the_parts_of_a_set_by_name() {
    let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let folder = names(&["a.7z.003", "a.7z.001", "notes.txt", "a.7z.002", "b.7z.001"]);
    assert_eq!(
        volume_names("a.7z.002", &folder).unwrap(),
        Some(names(&["a.7z.001", "a.7z.002", "a.7z.003"]))
    );
    let zip = names(&["g.zip", "g.z02", "g.z01"]);
    assert_eq!(
        volume_names("g.zip", &zip).unwrap(),
        Some(names(&["g.z01", "g.z02", "g.zip"]))
    );
    // A .zip with no .z01 next to it is a whole archive.
    assert_eq!(volume_names("g.zip", &names(&["g.zip"])).unwrap(), None);
    assert_eq!(volume_names("a.7z", &folder).unwrap(), None);

    // A gap is refused in the desktop's words, naming the missing part.
    let gap = volume_names("a.7z.001", &names(&["a.7z.001", "a.7z.003"])).unwrap_err();
    assert_eq!(gap.kind, ErrorKind::Refused);
    assert!(gap.message.contains("a.7z.002 is missing"), "{gap:?}");
    assert_eq!(
        gap.detail,
        Some(Detail::MissingPart {
            name: "a.7z.002".into()
        })
    );
    let no_index = volume_names("g.z01", &names(&["g.z01", "g.z02"])).unwrap_err();
    assert!(
        no_index.message.contains("g.zip is missing"),
        "{no_index:?}"
    );
}

#[test]
fn extracts_a_three_part_7z_in_place_and_empties_every_part() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let (bytes, files) = sevenz_bytes(60);
    let size = bytes.len().div_ceil(3);
    for (i, chunk) in bytes.chunks(size).enumerate() {
        fs::write(folder.join(format!("set.7z.{:03}", i + 1)), chunk).unwrap();
    }
    let mut bridge = Bridge::new(dir.path().join("state"));
    bridge.in_place = true;

    let names = volume_names("set.7z.003", &listing(&folder))
        .unwrap()
        .unwrap();
    assert_eq!(names.len(), 3);
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    assert_eq!(opened.size, bytes.len() as u64);
    let out = dir.path().join("out");
    let plan = bridge.plan(opened.handle, &out, None, false).unwrap();
    assert!(!plan.archive_kept_whole, "{plan:?}");

    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_eq!(end.bytes_freed, bytes.len() as u64);
    assert_extracted(&out, &files);
    // Every part is emptied through its descriptor, from the last; the
    // later ones are named for the app to delete, the first by
    // archive_inode as before.
    let emptied: Vec<_> = end.parts_emptied.iter().map(|p| p.uri.clone()).collect();
    assert_eq!(emptied, vec![part_uri(&names[2]), part_uri(&names[1])]);
    for n in &names {
        assert_eq!(fs::metadata(folder.join(n)).unwrap().len(), 0, "{n}");
    }
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}

#[test]
fn a_split_zip_paused_resumes_after_a_restart_without_its_deleted_part() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let whole = dir.path().join("whole.zip");
    let files = make_zip(&whole, 3000);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let segments = split_zip_segments(&bytes, bytes.len() / 2);
    for (seg, name) in segments.iter().zip(["game.z01", "game.z02", "game.zip"]) {
        fs::write(folder.join(name), seg).unwrap();
    }
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    let names = volume_names("game.z01", &listing(&folder))
        .unwrap()
        .unwrap();

    let run = {
        let mut bridge = Bridge::new(state.clone());
        bridge.in_place = true;
        let (first, later) = parts(&folder, &names);
        let opened = bridge.open_set(first, later, TREE, true).unwrap();
        let run = bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap();
        // Paused once the first commit has cut the .zip, which holds only
        // the index.
        let deadline = Instant::now() + Duration::from_secs(120);
        while bridge.progress(&run).parts_emptied.is_empty() {
            assert!(Instant::now() < deadline, "no part was ever emptied");
            thread::sleep(Duration::from_millis(1));
        }
        bridge.cancel(&run);
        let end = wait(&bridge, &run);
        assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
        assert_eq!(end.parts_emptied.len(), 1, "{end:?}");
        assert_eq!(end.parts_emptied[0].uri, part_uri("game.zip"));
        bridge.release(opened.handle);
        (run, end)
    };
    let (run, paused) = run;
    // The app deleted the emptied part, then was killed.
    fs::remove_file(folder.join("game.zip")).unwrap();

    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let total_len: u64 = segments.iter().map(|s| s.len() as u64).sum();
    let listed = bridge.list_runs();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].tree_uri.as_deref(), Some(TREE));
    assert_eq!(listed[0].part_names, names);
    // Paused cleanly: the card shows what the run had out, in output
    // bytes, and the archive bytes it freed on their own.
    assert_eq!(listed[0].bytes_total, paused.bytes_total);
    assert_eq!(listed[0].bytes_done, paused.bytes_done);
    assert!(
        listed[0].bytes_freed > 0 && listed[0].bytes_freed <= total_len,
        "{:?}",
        listed[0]
    );
    let (_, later) = parts(&folder, &listed[0].part_names);
    assert!(later[1].file.is_none());

    // A part the run still needs, replaced by a copy (another file now),
    // is refused before anything changes.
    let original = folder.join("game.z02.original");
    fs::rename(folder.join("game.z02"), &original).unwrap();
    fs::copy(&original, folder.join("game.z02")).unwrap();
    let (first, later) = parts(&folder, &names);
    let replaced = bridge.open_set(first, later, TREE, true).unwrap();
    let err = bridge
        .start(replaced.handle, &out, None, None, false)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Refused, "{err:?}");
    assert!(
        err.message
            .contains("game.z02 is not the volume this extraction began on"),
        "{err:?}"
    );
    bridge.release(replaced.handle);
    fs::rename(&original, folder.join("game.z02")).unwrap();

    // An empty file that took the emptied part's name is not the run's:
    // it is not offered to the app for deletion.
    fs::write(folder.join("game.zip"), b"").unwrap();
    let (first, later) = parts(&folder, &names);
    let empty = bridge.open_set(first, later, TREE, true).unwrap();
    assert_eq!(
        bridge.start(empty.handle, &out, None, None, false).unwrap(),
        run
    );
    bridge.cancel(&run);
    let paused = wait(&bridge, &run);
    assert_eq!(paused.state, RunState::Paused, "{:?}", paused.error);
    assert!(
        paused
            .parts_emptied
            .iter()
            .all(|p| p.uri != part_uri("game.zip")),
        "{paused:?}"
    );
    bridge.release(empty.handle);

    // One with bytes in it is neither emptied nor listed, and the run
    // finishes.
    fs::write(folder.join("game.zip"), b"not part of the set").unwrap();
    let (first, later) = parts(&folder, &names);
    let again = bridge.open_set(first, later, TREE, true).unwrap();
    assert_eq!(
        bridge.start(again.handle, &out, None, None, false).unwrap(),
        run
    );
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert!(end.archive_emptied);
    assert_extracted(&out, &files);
    assert_eq!(fs::metadata(folder.join("game.z01")).unwrap().len(), 0);
    assert_eq!(fs::metadata(folder.join("game.z02")).unwrap().len(), 0);
    assert_eq!(
        fs::read(folder.join("game.zip")).unwrap(),
        b"not part of the set"
    );
    let emptied: Vec<_> = end.parts_emptied.iter().map(|p| p.uri.clone()).collect();
    assert_eq!(emptied, vec![part_uri("game.z02")]);
    bridge.finish(&run).unwrap();
    bridge.release(again.handle);
}

#[test]
fn restoring_a_paused_in_place_split_run_refuses_with_split_cannot_restore_and_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let whole = dir.path().join("whole.zip");
    let _files = make_zip(&whole, 3000);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let segments = split_zip_segments(&bytes, bytes.len() / 2);
    for (seg, name) in segments.iter().zip(["game.z01", "game.z02", "game.zip"]) {
        fs::write(folder.join(name), seg).unwrap();
    }
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    let names = volume_names("game.z01", &listing(&folder))
        .unwrap()
        .unwrap();

    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while bridge.progress(&run).parts_emptied.is_empty() {
        assert!(Instant::now() < deadline, "no part was ever emptied");
        thread::sleep(Duration::from_millis(1));
    }
    bridge.cancel(&run);
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Paused, "{:?}", end.error);

    // Restoring while the split set is still open refuses with SplitCannotRestore
    // and keeps the run untouched.
    let while_open = bridge.restore(&run, None).unwrap_err();
    assert_eq!(while_open.kind, ErrorKind::Refused, "{while_open:?}");
    assert_eq!(
        while_open.detail,
        Some(Detail::SplitCannotRestore),
        "{while_open:?}"
    );
    assert!(
        crate::jni_api::answer::<()>(Err(while_open)).contains(r#""code":"splitCannotRestore""#)
    );
    assert_eq!(bridge.list_runs().len(), 1);

    // Restoring after closing the archive (no open handle) also refuses with
    // SplitCannotRestore instead of the generic "not open" refusal.
    bridge.release(opened.handle);
    let while_closed = bridge.restore(&run, None).unwrap_err();
    assert_eq!(while_closed.kind, ErrorKind::Refused, "{while_closed:?}");
    assert_eq!(
        while_closed.detail,
        Some(Detail::SplitCannotRestore),
        "{while_closed:?}"
    );
    assert_eq!(bridge.list_runs().len(), 1);

    // A kept split run still discards its progress cleanly on restore.
    let kept_dir = tempfile::tempdir().unwrap();
    let kept_folder = kept_dir.path().join("Download");
    fs::create_dir_all(&kept_folder).unwrap();
    for (seg, name) in segments.iter().zip(["kept.z01", "kept.z02", "kept.zip"]) {
        fs::write(kept_folder.join(name), seg).unwrap();
    }
    let kept_names = volume_names("kept.z01", &listing(&kept_folder))
        .unwrap()
        .unwrap();
    let kept_bridge = Bridge::new(kept_dir.path().join("state"));
    let (kfirst, klater) = parts(&kept_folder, &kept_names);
    let kopened = kept_bridge.open_set(kfirst, klater, TREE, false).unwrap();
    let krun = kept_bridge
        .start(
            kopened.handle,
            &kept_dir.path().join("out"),
            None,
            None,
            false,
        )
        .unwrap();
    kept_bridge.cancel(&krun);
    let kend = wait(&kept_bridge, &krun);
    assert_eq!(kend.state, RunState::Paused, "{:?}", kend.error);
    kept_bridge.release(kopened.handle);
    let report = kept_bridge.restore(&krun, None).unwrap();
    assert_eq!(report.how, Restored::Forgotten);
    assert!(kept_bridge.list_runs().is_empty());
}

#[test]
fn a_stray_part_past_the_end_of_a_set_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let (bytes, _) = sevenz_bytes(10);
    let size = bytes.len().div_ceil(3);
    for (i, chunk) in bytes.chunks(size).enumerate() {
        fs::write(folder.join(format!("set.7z.{:03}", i + 1)), chunk).unwrap();
    }
    // Left over from another download: named as the set's next part.
    fs::write(folder.join("set.7z.004"), b"another set's bytes").unwrap();
    let names = volume_names("set.7z.001", &listing(&folder))
        .unwrap()
        .unwrap();
    assert_eq!(names.len(), 4);
    let bridge = Bridge::new(dir.path().join("state"));
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    let err = bridge
        .plan(opened.handle, &dir.path().join("out"), None, false)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Refused, "{err:?}");
    assert!(err.message.contains("set.7z.004"), "{err:?}");
    assert_eq!(
        fs::read(folder.join("set.7z.004")).unwrap(),
        b"another set's bytes"
    );
    assert!(!bridge.state_dir.join(RUNS).exists());
}

#[test]
fn a_set_missing_a_part_it_still_needs_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let (bytes, _) = sevenz_bytes(10);
    let size = bytes.len().div_ceil(3);
    for (i, chunk) in bytes.chunks(size).enumerate() {
        fs::write(folder.join(format!("set.7z.{:03}", i + 1)), chunk).unwrap();
    }
    let names: Vec<String> = (1..=3).map(|i| format!("set.7z.{i:03}")).collect();
    fs::remove_file(folder.join(&names[1])).unwrap();
    let bridge = Bridge::new(dir.path().join("state"));
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    let err = bridge
        .plan(opened.handle, &dir.path().join("out"), None, false)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Refused);
    assert!(err.message.contains("set.7z.002 is missing"), "{err:?}");
    assert_eq!(
        err.detail,
        Some(Detail::MissingPart {
            name: "set.7z.002".into()
        })
    );
    assert!(!bridge.state_dir.join(RUNS).exists());
}

#[test]
fn a_set_whose_first_part_is_gone_names_it_with_a_detail_code() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    let (bytes, _) = sevenz_bytes(10);
    let size = bytes.len().div_ceil(3);
    for (i, chunk) in bytes.chunks(size).enumerate() {
        fs::write(folder.join(format!("set.7z.{:03}", i + 1)), chunk).unwrap();
    }
    let names: Vec<String> = (1..=3).map(|i| format!("set.7z.{i:03}")).collect();
    fs::remove_file(folder.join(&names[0])).unwrap();
    let bridge = Bridge::new(dir.path().join("state"));
    let (first, later) = parts(&folder, &names);
    let err = bridge.open_set(first, later, TREE, true).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Refused);
    assert!(err.message.contains("set.7z.001 is missing"), "{err:?}");
    // The app shows its own text for the code, not the English.
    assert_eq!(
        err.detail,
        Some(Detail::MissingPart {
            name: "set.7z.001".into()
        })
    );
    let json = serde_json::to_value(&err).unwrap();
    assert_eq!(json["detail"]["code"], "missingPart");
    assert_eq!(json["detail"]["name"], "set.7z.001");
}

/// The child of [`a_set_finished_after_a_restart_offers_its_emptied_parts`]:
/// one in-place run of the set in its folder until a crash point stops it.
/// Does nothing in a normal run.
#[test]
fn child_runs_a_set_until_it_crashes() {
    let (Some(folder), Some(state), Some(out)) = (
        std::env::var_os("BRIDGE_CHILD_SET"),
        std::env::var_os("BRIDGE_CHILD_STATE"),
        std::env::var_os("BRIDGE_CHILD_OUT"),
    ) else {
        return;
    };
    let folder = PathBuf::from(folder);
    let names = volume_names("game.z01", &listing(&folder))
        .unwrap()
        .unwrap();
    let mut bridge = Bridge::new(PathBuf::from(state));
    bridge.in_place = true;
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    let run = bridge
        .start(opened.handle, Path::new(&out), None, None, false)
        .unwrap();
    let end = wait(&bridge, &run);
    panic!("the run ended {:?} without crashing", end.state);
}

/// A set whose run was killed after its last commit, before the app saw a
/// progress update, is finished by start, which offers the later parts
/// that are still the run's and empty, so none is left behind for good.
#[test]
fn a_set_finished_after_a_restart_offers_its_emptied_parts() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Download");
    fs::create_dir_all(&folder).unwrap();
    // A ZIP's entries are units of their own, so the commits before the
    // last one cut the later parts away.
    let whole = dir.path().join("whole.zip");
    let files = make_zip(&whole, 12);
    let bytes = fs::read(&whole).unwrap();
    fs::remove_file(&whole).unwrap();
    let names: Vec<String> = ["game.z01", "game.z02", "game.zip"]
        .map(String::from)
        .into();
    for (seg, name) in split_zip_segments(&bytes, bytes.len() / 2)
        .iter()
        .zip(&names)
    {
        fs::write(folder.join(name), seg).unwrap();
    }
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    let journal = state
        .join(RUNS)
        .join(run_key(&part_uri(&names[0])))
        .join("journal");
    let env = [
        ("BRIDGE_CHILD_SET", folder.to_str().unwrap()),
        ("BRIDGE_CHILD_STATE", state.to_str().unwrap()),
        ("BRIDGE_CHILD_OUT", out.to_str().unwrap()),
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        // Each child makes three whole commits, cuts included, and is
        // killed at the next journal save: the last one leaves the later
        // parts cut away and the app never told.
        ("HATCHZIP_CRASH_AT", "after-journal"),
        ("HATCHZIP_CRASH_AFTER", "3"),
    ];
    let mut done = false;
    for _ in 0..50 {
        let child = run_child("bridge::tests::child_runs_a_set_until_it_crashes", &env);
        assert!(
            !child.status.success(),
            "the child finished:\n{}",
            String::from_utf8_lossy(&child.stdout)
        );
        let j: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        if j["done"] == serde_json::Value::Bool(true) {
            done = true;
            break;
        }
    }
    assert!(done, "the journal never got to its last commit");

    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let (first, later) = parts(&folder, &names);
    let opened = bridge.open_set(first, later, TREE, true).unwrap();
    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    let end = bridge.progress(&run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    // Past its last commit the first part is not cut again, as a single
    // archive is not: only an empty one is reported as emptied.
    let left = fs::metadata(folder.join(&names[0])).unwrap().len();
    assert_eq!(end.archive_emptied, left == 0);
    assert_extracted(&out, &files);
    let mut emptied: Vec<_> = end.parts_emptied.iter().map(|p| p.uri.clone()).collect();
    emptied.sort();
    assert_eq!(emptied, vec![part_uri(&names[1]), part_uri(&names[2])]);
    for n in &names[1..] {
        assert_eq!(fs::metadata(folder.join(n)).unwrap().len(), 0, "{n}");
    }
    bridge.finish(&run).unwrap();
    bridge.release(opened.handle);
}

/// The same file reached through another document root, as Download offers
/// it as `downloads.documents` and as `externalstorage` `primary:Download/...`.
const OTHER_ROOT: &str =
    "content://com.android.externalstorage.documents/document/primary%3ADownload%2Fpicked.zip";

/// A tar of `count` files with distinct contents, and those contents.
fn make_tar(path: &Path, count: usize) -> Vec<(String, Vec<u8>)> {
    let mut b = tar::Builder::new(File::create(path).unwrap());
    let mut files = Vec::new();
    for i in 0..count {
        let name = format!("dir{}/file{i}.txt", i % 7);
        let body: Vec<u8> = (0..(512 + i * 13)).map(|n| (n * 31 + i) as u8).collect();
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, &name, body.as_slice()).unwrap();
        files.push((name, body));
    }
    b.into_inner().unwrap().sync_all().unwrap();
    files
}

fn assert_refused_as_another_run(err: &BridgeError) {
    assert_eq!(err.kind, ErrorKind::Refused, "{err:?}");
    assert!(
        err.message.contains("an extraction that has not finished"),
        "{err:?}"
    );
}

#[test]
fn a_paused_run_is_found_when_its_archive_is_opened_through_another_uri() {
    let (s, files) = setup(3000);
    let out = s.parent.join("first");
    let (opened, run) = start_and_pause(&s, "picked.zip", &out, true);
    let cut = fs::metadata(&s.archive).unwrap().len();

    let other = s
        .bridge
        .open(open_rw(&s.archive), OTHER_ROOT, "picked.zip", true)
        .unwrap();
    let second = s.parent.join("second");
    assert_refused_as_another_run(
        &s.bridge
            .plan(other.handle, &second, None, false)
            .unwrap_err(),
    );
    assert_refused_as_another_run(
        &s.bridge
            .start(other.handle, &second, None, None, false)
            .unwrap_err(),
    );
    // Nothing was begun or cut for the second link.
    assert!(!s.bridge.run_dir(&run_key(OTHER_ROOT)).exists());
    assert!(!second.exists());
    assert_eq!(fs::metadata(&s.archive).unwrap().len(), cut);
    assert_eq!(s.bridge.list_runs().len(), 1);
    s.bridge.release(other.handle);

    // The run itself goes on through its own link.
    s.bridge.release(opened.handle);
    let again = s
        .bridge
        .open(open_rw(&s.archive), URI, "picked.zip", true)
        .unwrap();
    assert_eq!(
        s.bridge
            .start(again.handle, &out, None, None, false)
            .unwrap(),
        run
    );
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert_extracted(&out, &files);
}

/// A tar cut at its end still reads as a shorter tar, so only the match by
/// file keeps a second run off it, here after the app was killed.
#[test]
fn a_cut_tar_opened_through_another_uri_after_a_restart_is_refused_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("picked.tar");
    let files = make_tar(&archive, 3000);
    let original = fs::read(&archive).unwrap();
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    let run = {
        let mut bridge = Bridge::new(state.clone());
        bridge.in_place = true;
        let opened = bridge
            .open(open_rw(&archive), URI, "picked.tar", true)
            .unwrap();
        let run = bridge
            .start(opened.handle, &out, None, None, false)
            .unwrap();
        // Paused once the end is cut, as the case needs.
        while bridge.progress(&run).state == RunState::Running
            && fs::metadata(&archive).unwrap().len() == original.len() as u64
        {
            thread::sleep(Duration::from_millis(1));
        }
        bridge.cancel(&run);
        let end = wait(&bridge, &run);
        assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
        run
    };
    let cut = fs::metadata(&archive).unwrap().len();
    assert!(cut < original.len() as u64, "the run cut nothing");

    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let other = bridge
        .open(open_rw(&archive), OTHER_ROOT, "picked.tar", true)
        .unwrap();
    let second = dir.path().join("second");
    assert_refused_as_another_run(&bridge.plan(other.handle, &second, None, false).unwrap_err());
    assert_refused_as_another_run(
        &bridge
            .start(other.handle, &second, None, None, false)
            .unwrap_err(),
    );
    assert_eq!(fs::metadata(&archive).unwrap().len(), cut);
    bridge.release(other.handle);

    // The first run can still give its archive back whole.
    let again = bridge
        .open(open_rw(&archive), URI, "picked.tar", true)
        .unwrap();
    assert_eq!(bridge.restore(&run, None).unwrap().how, Restored::Rebuilt);
    bridge.release(again.handle);
    let rest = dir.path().join("rest");
    let opened = bridge
        .open(open_rw(&archive), OTHER_ROOT, "picked.tar", false)
        .unwrap();
    let run = bridge
        .start(opened.handle, &rest, None, None, false)
        .unwrap();
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    for (name, body) in &files {
        let got = fs::read(rest.join(name)).or_else(|_| fs::read(out.join(name)));
        assert_eq!(&got.unwrap(), body, "{name}");
    }
}

/// A copy of the archive is another file, even with the same bytes, and a
/// record from before file numbers were kept still matches by the core's
/// identity check.
#[test]
fn a_copy_is_not_taken_for_the_paused_runs_archive() {
    let (s, _) = setup(3000);
    let out = s.parent.join("first");
    let (_opened, run) = start_and_pause(&s, "picked.zip", &out, true);
    let dir = s.bridge.run_dir(&run);
    let mut record = read_record(&dir).unwrap();
    assert!(record.inode.is_some());
    record.inode = None;
    write_record(&dir, &record).unwrap();
    // As after a restart: only the records on disk know of the run.
    let mut bridge = Bridge::new(s.bridge.state_dir.clone());
    bridge.in_place = true;

    let copy = s.parent.join("copy.zip");
    fs::copy(&s.archive, &copy).unwrap();
    let opened = bridge
        .open(open_rw(&copy), "content://copy", "copy.zip", false)
        .unwrap();
    let copied = s.parent.join("copied");
    bridge.plan(opened.handle, &copied, None, false).unwrap();

    let same = bridge
        .open(open_rw(&s.archive), OTHER_ROOT, "picked.zip", true)
        .unwrap();
    assert_refused_as_another_run(&bridge.plan(same.handle, &copied, None, false).unwrap_err());
}

/// Restoring an encrypted run asks for the password when a file it would
/// remove is at the path of an encrypted entry still in the archive, and
/// refuses a wrong one, before anything changes. With the right one, a file
/// the person put there stays as it is and is named in the answer.
#[test]
fn restore_asks_for_the_password_to_check_a_file_and_names_it() {
    const PASSWORD: &str = "correct horse battery";
    let (s, _) = setup(0);
    let files = make_encrypted_zip(&s.archive, 3000, PASSWORD);
    let out = s.parent.join("secret");
    let opened = s
        .bridge
        .open(open_rw(&s.archive), URI, "secret.zip", true)
        .unwrap();
    let run = s
        .bridge
        .start(opened.handle, &out, Some(PASSWORD), None, false)
        .unwrap();
    s.bridge.cancel(&run);
    let end = wait(&s.bridge, &run);
    assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
    s.bridge.release(opened.handle);

    // The first entry is extracted last, so it is still in the archive.
    let (first, _) = &files[0];
    let mine = out.join(first);
    assert!(!mine.exists());
    fs::create_dir_all(mine.parent().unwrap()).unwrap();
    fs::write(&mine, b"mine").unwrap();

    // As after the app was killed: nothing holds the password any more.
    let bridge = Bridge {
        in_place: true,
        ..Bridge::new(s.bridge.state_dir.clone())
    };
    let again = bridge
        .open(open_rw(&s.archive), URI, "secret.zip", true)
        .unwrap();
    let before = fs::read(&s.archive).unwrap();
    let e = bridge.restore(&run, None).unwrap_err();
    assert_eq!(e.kind, ErrorKind::PasswordNeeded, "{}", e.message);
    let e = bridge.restore(&run, Some("wrong")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::WrongPassword, "{}", e.message);
    assert_eq!(fs::read(&s.archive).unwrap(), before);
    assert_eq!(bridge.list_runs().len(), 1);

    let report = bridge.restore(&run, Some(PASSWORD)).unwrap();
    assert_eq!(report.how, Restored::Rebuilt);
    assert_eq!((report.changed, report.unchecked), (1, 0));
    assert_eq!(report.changed_names, std::slice::from_ref(first));
    assert_eq!(fs::read(&mine).unwrap(), b"mine");
    assert!(bridge.list_runs().is_empty());
    bridge.release(again.handle);
}

/// A `.tar.gz` of `count` files with distinct contents, and those contents.
fn make_targz(path: &Path, count: usize) -> Vec<(String, Vec<u8>)> {
    let tar_path = path.with_extension("plain");
    let files = make_tar(&tar_path, count);
    let mut gz =
        flate2::write::GzEncoder::new(File::create(path).unwrap(), flate2::Compression::default());
    std::io::copy(&mut File::open(&tar_path).unwrap(), &mut gz).unwrap();
    gz.finish().unwrap().sync_all().unwrap();
    fs::remove_file(&tar_path).unwrap();
    files
}

/// Starts a run of `archive` and pauses it before it gets far, so its
/// counter can be set by hand.
fn paused_run(bridge: &Bridge, archive: &Path, name: &str, out: &Path) -> String {
    let opened = bridge.open(open_rw(archive), URI, name, true).unwrap();
    let run = bridge.start(opened.handle, out, None, None, false).unwrap();
    bridge.cancel(&run);
    let end = wait(bridge, &run);
    assert_eq!(end.state, RunState::Paused, "{:?}", end.error);
    run
}

/// Files are counted in the order the run writes them: a ZIP from its last
/// entry to its first. Once the bytes of the last entry are out, that is
/// one file out, whatever the entries before it hold.
#[test]
fn a_zip_counts_its_files_from_the_last_entry() {
    let (s, files) = setup(3000);
    let run = paused_run(&s.bridge, &s.archive, "big.zip", &s.parent.join("big"));
    let slot = s.bridge.slot(&run).unwrap();
    let last = files.last().unwrap().1.len() as u64;
    let second_last = files[files.len() - 2].1.len() as u64;

    slot.done.store(last - 1, Ordering::Relaxed);
    assert_eq!(s.bridge.progress(&run).files_done, 0);
    slot.done.store(last, Ordering::Relaxed);
    assert_eq!(s.bridge.progress(&run).files_done, 1);
    slot.done.store(last + second_last, Ordering::Relaxed);
    let snap = s.bridge.progress(&run);
    assert_eq!(snap.files_done, 2);
    assert_eq!(snap.files_total, files.len() as u64);
}

/// A compressed tar is one unit, written front to back. Its files are
/// counted as each is written, not all at once at the end.
#[test]
fn a_compressed_tar_counts_its_files_as_they_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("game.tar.gz");
    let files = make_targz(&archive, 3000);
    let mut bridge = Bridge::new(dir.path().join("state"));
    bridge.in_place = true;
    let out = dir.path().join("Download/HatchZip/game");
    let run = paused_run(&bridge, &archive, "game.tar.gz", &out);
    let slot = bridge.slot(&run).unwrap();
    let first = files[0].1.len() as u64;
    let second = files[1].1.len() as u64;

    slot.done.store(first + second, Ordering::Relaxed);
    let snap = bridge.progress(&run);
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.files_done, 2);
    assert_eq!(snap.files_total, files.len() as u64);
    let half: u64 = files[..1500].iter().map(|f| f.1.len() as u64).sum();
    slot.done.store(half, Ordering::Relaxed);
    assert_eq!(bridge.progress(&run).files_done, 1500);
}

/// A compressed tar commits only at its end, so after a kill the journal's
/// resume point is what says how far it got. The Unfinished card reads it
/// there, and Continue counts the files the first run wrote.
#[test]
fn a_killed_compressed_tar_is_listed_with_what_is_out() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("game.tar.gz");
    let files = make_targz(&archive, 3000);
    let state = dir.path().join("state");
    let out = dir.path().join("Download/HatchZip/game");
    let child = run_child(
        "bridge::tests::child_runs_until_it_crashes",
        &[
            ("BRIDGE_CHILD_ARCHIVE", archive.to_str().unwrap()),
            ("BRIDGE_CHILD_STATE", state.to_str().unwrap()),
            ("BRIDGE_CHILD_OUT", out.to_str().unwrap()),
            ("BRIDGE_CHILD_NAME", "game.tar.gz"),
            ("HATCHZIP_STREAM_STEP", "65536"),
            ("HATCHZIP_CRASH_AT", "stream-after-journal"),
            ("HATCHZIP_CRASH_AFTER", "10"),
        ],
    );
    assert!(!child.status.success(), "the child finished");

    let mut bridge = Bridge::new(state);
    bridge.in_place = true;
    let listed = bridge.list_runs();
    assert_eq!(listed.len(), 1);
    let card = &listed[0];
    assert!(!card.finished);
    assert_eq!(card.bytes_total, fs::metadata(&archive).unwrap().len());
    assert!(
        card.bytes_done > 0 && card.bytes_done < card.bytes_total,
        "{card:?}"
    );

    // The files whole on disk at the kill, which was right after a point was
    // journaled: every one of them lies before the point.
    let whole = files
        .iter()
        .filter(|(name, body)| fs::read(out.join(name)).is_ok_and(|b| &b == body))
        .count() as u64;
    assert!(whole > 50, "{whole}");

    let opened = bridge
        .open(open_rw(&archive), URI, "game.tar.gz", true)
        .unwrap();
    let run = bridge
        .start(opened.handle, &out, None, None, false)
        .unwrap();
    // Continue counts them from its start, not only what it writes itself.
    let first = bridge.progress(&run);
    assert!(first.files_done >= whole, "{whole} out, {first:?}");
    assert_eq!(first.files_total, files.len() as u64);
    let end = wait(&bridge, &run);
    assert_eq!(end.state, RunState::Finished, "{:?}", end.error);
    assert_eq!(end.files_done, files.len() as u64);
    assert_extracted(&out, &files);
    bridge.finish(&run).unwrap();
}
