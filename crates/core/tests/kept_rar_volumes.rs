#![cfg(all(feature = "rar", debug_assertions))]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;

use hatchzip_core::engine::{Outcome, Progress, Run};
use hatchzip_core::session::{self, Output as Destination, State};

const CHILD: &str = "HATCHZIP_KEPT_RAR_CHILD";

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, path: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, found);
            } else {
                found.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut found = BTreeMap::new();
    visit(root, root, &mut found);
    found
}

#[derive(Clone, Copy)]
struct Fixture {
    folder: &'static str,
    first: &'static str,
    second: &'static str,
    fourth: &'static str,
}

const RAR5: Fixture = Fixture {
    folder: "rar5",
    first: "set.part1.rar",
    second: "set.part2.rar",
    fourth: "set.part4.rar",
};
const RAR4: Fixture = Fixture {
    folder: "rar4",
    first: "set.rar",
    second: "set.r00",
    fourth: "set.r02",
};

fn archived(root: &Path, set: Fixture) -> PathBuf {
    root.join("source").join(set.first)
}

fn copy_volume_back(path: &Path) {
    // Keep the original open to its own name until after the copy is
    // created, so the filesystem cannot reuse its ID for the copy.
    let earlier = tempfile::tempdir_in(path.parent().unwrap()).unwrap();
    let old = earlier.path().join(path.file_name().unwrap());
    fs::rename(path, &old).unwrap();
    fs::copy(old, path).unwrap();
}

fn other_filesystem() -> Option<tempfile::TempDir> {
    std::env::var_os("HATCHZIP_RAR_TEST_OTHER_FILESYSTEM")
        .map(|location| tempfile::tempdir_in(location).unwrap())
}

fn selected(relocated: &Path, set: Fixture) -> [PathBuf; 2] {
    [
        relocated.join("second").join(set.second),
        relocated.join("fourth").join(set.fourth),
    ]
}

fn run_child(root: &Path, relocated: &Path, set: Fixture, action: &str) -> Output {
    let crash = (action == "start").then_some(("after-journal", "10"));
    run_at(root, relocated, set, action, crash)
}

fn run_at(
    root: &Path,
    relocated: &Path,
    set: Fixture,
    action: &str,
    crash: Option<(&str, &str)>,
) -> Output {
    let state_dir = if action == "resume-without-record" {
        root.join("other-state")
    } else {
        root.join("state")
    };
    let mut run = Command::new(std::env::current_exe().unwrap());
    run.args([
        "--exact",
        "kept_rar_volumes_resume_after_a_commit",
        "--nocapture",
    ])
    .env(CHILD, action)
    .env("HATCHZIP_RAR_FIXTURE", set.folder)
    .env("HATCHZIP_KEPT_RAR_ROOT", root)
    .env("HATCHZIP_KEPT_RAR_RELOCATED", relocated)
    .env("HATCHZIP_STATE_DIR", state_dir)
    .env_remove("HATCHZIP_CRASH_AT")
    .env_remove("HATCHZIP_CRASH_AFTER")
    .env_remove("HATCHZIP_BATCH_ENTRIES");
    if let Some((point, batch_size)) = crash {
        run.env("HATCHZIP_CRASH_AT", point)
            .env("HATCHZIP_BATCH_ENTRIES", batch_size);
    }
    run.output().unwrap()
}

fn child_run(root: &Path, relocated: &Path, set: Fixture, action: &str) {
    let (primary, paths) = session::locate(&archived(root, set)).unwrap();
    if matches!(action, "discard" | "restore") {
        assert_eq!(
            hatchzip_core::restore::restore(&primary, None)
                .unwrap()
                .kept,
            action == "discard"
        );
        return;
    }
    let reads = Default::default();
    if action == "relocate" {
        let moved = root.join("repicked").join(set.second);
        let preview =
            session::preview_relocated_volumes(&paths, &[moved], &mut None, &reads, |_| None)
                .unwrap();
        assert!(matches!(preview, Some(State::Resume(..))));
        return;
    }
    let kept = !matches!(action, "in-place" | "resume-in-place");
    let selected = selected(relocated, set);
    let destination = Destination::Named(root.join(if action == "read-restored" {
        "remaining"
    } else {
        "output"
    }));
    let state = match action {
        "start" => session::open_kept_volumes(&paths, &selected, destination, None, None, &reads),
        "control" => session::open_kept_volumes(&paths, &[], destination, None, None, &reads),
        "in-place" => session::open_in_place_volumes(&paths, &selected, destination, None, &reads),
        "read-restored" => {
            let surviving: Vec<_> = selected.into_iter().filter(|p| p.exists()).collect();
            session::open_kept_volumes(&paths, &surviving, destination, None, None, &reads)
        }
        _ => session::open(&primary, &paths, destination, None, true, None, &reads),
    }
    .unwrap();
    let (job, journal) = match state {
        State::Fresh(job, output) => {
            let plan = session::plan(&job, &output, false, 0, kept).unwrap();
            assert!(plan.fits);
            if action == "start" {
                assert!(!plan.either);
                assert_eq!(plan.normal_needs, plan.needed);
                assert!(plan.reclaims && plan.in_place_needs < plan.normal_needs);
                assert!(session::begin(&job, &paths, output.clone(), false, None).is_err());
                assert!(!paths.exists());
            }
            let journal = session::begin(&job, &paths, output, kept, None).unwrap();
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            match action {
                "control" => assert!(record["version"].as_u64().unwrap() < 10),
                "start" => assert_eq!(record["version"], 12),
                "in-place" => assert_eq!(record["version"], 13),
                _ => {}
            }
            for field in ["shared", "skip_damaged", "damaged", "rar_locations"] {
                assert!(record.get(field).is_none(), "{field}: {record}");
            }
            (job, journal)
        }
        State::Resume(job, journal) => {
            assert!(matches!(action, "resume" | "resume-in-place"));
            assert_eq!(journal.keep, kept);
            session::clear_uncommitted(&job, &journal.output, None).unwrap();
            (job, journal)
        }
        State::Orphan(mut journal) => {
            assert_eq!(action, "resume-in-place");
            hatchzip_core::engine::finish_orphaned(&mut journal, &paths).unwrap();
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
    .unwrap();
    assert!(matches!(outcome, Outcome::Finished(_)));
}

#[test]
fn in_place_rar_volumes_recover_and_restore() {
    for set in [RAR5, RAR4] {
        in_place_rar_crashes(set);
    }
}

fn in_place_rar_crashes(set: Fixture) {
    let control = tempfile::tempdir().unwrap();
    fixture(control.path(), None, set);
    assert_success(run_child(control.path(), control.path(), set, "control"));
    let expected = files(&control.path().join("output"));
    for (point, finish, restore) in [
        ("after-extract", false, false),
        ("after-journal", false, false),
        ("rar-after-volume-update", false, false),
        ("rar-after-volume-update", false, true),
        ("after-journal", true, false),
    ] {
        let run = tempfile::tempdir().unwrap();
        let root = run.path();
        let other = other_filesystem();
        let relocated = other.as_ref().map_or(root, |dir| dir.path());
        let before = fixture(root, Some(relocated), set);
        let (_, paths) = session::locate(&archived(root, set)).unwrap();
        let batch = if finish {
            "512".into()
        } else {
            partial_batch(root, relocated, set, &paths).to_string()
        };
        let interrupted = run_at(root, relocated, set, "in-place", Some((point, &batch)));
        assert_ne!(
            interrupted.status.code(),
            Some(101),
            "{point}: {}",
            String::from_utf8_lossy(&interrupted.stderr)
        );
        assert!(!interrupted.status.success() && paths.exists(), "{point}");
        let journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(journal["done"].as_bool().unwrap_or(false), finish);
        if point == "rar-after-volume-update" {
            assert_eq!(before.keys().filter(|p| !p.exists()).count(), 1);
            assert!(selected(relocated, set)[0].is_file());
        } else {
            for (path, data) in &before {
                assert_eq!(
                    &fs::read(path).unwrap(),
                    data,
                    "{point}: {}",
                    path.display()
                );
            }
        }

        if finish {
            let folder = relocated.join("fourth");
            let moved = relocated.join("temporarily-offline");
            let progress = fs::read(&paths.journal).unwrap();
            fs::rename(&folder, &moved).unwrap();
            let refused = run_child(root, relocated, set, "resume-in-place");
            assert!(!refused.status.success());
            let error = String::from_utf8_lossy(&refused.stderr);
            assert!(error.contains("Reconnect the drive"), "{error}");
            assert_eq!(fs::read(&paths.journal).unwrap(), progress);
            assert_eq!(files(&root.join("output")), expected);
            fs::rename(moved, folder).unwrap();
            copy_volume_back(&selected(relocated, set)[1]);
        }

        if restore {
            let completed = files(&root.join("output"));
            assert!(!completed.is_empty() && completed.len() < expected.len());
            let restore_interrupted = run_at(
                root,
                relocated,
                set,
                "restore",
                Some(("restore-appended", "10")),
            );
            assert_ne!(
                restore_interrupted.status.code(),
                Some(101),
                "{}",
                String::from_utf8_lossy(&restore_interrupted.stderr)
            );
            assert!(!restore_interrupted.status.success() && paths.exists());
            copy_volume_back(&selected(relocated, set)[0]);
            assert_success(run_child(root, relocated, set, "restore"));
            assert!(selected(relocated, set)[0].is_file());
            assert_others_read(root, relocated, set);
            assert_success(run_child(root, relocated, set, "read-restored"));
            let remaining = files(&root.join("remaining"));
            assert!(completed.keys().all(|name| !remaining.contains_key(name)));
            assert_eq!(
                completed
                    .into_iter()
                    .chain(remaining)
                    .collect::<BTreeMap<_, _>>(),
                expected
            );
        } else {
            let mut retired = None;
            let mut repicked = None;
            if point == "rar-after-volume-update" {
                let needed = &selected(relocated, set)[0];
                let moved = needed.with_extension("moved");
                let partial = files(&root.join("output"));
                let original = fs::read(needed).unwrap();
                let progress = fs::read(&paths.journal).unwrap();
                let different_profile = run_child(root, relocated, set, "resume-without-record");
                assert!(!different_profile.status.success());
                let error = String::from_utf8_lossy(&different_profile.stderr);
                assert!(error.contains("does not belong to"), "{error}");
                assert_eq!(fs::read(&paths.journal).unwrap(), progress);
                assert_eq!(files(&root.join("output")), partial);

                let mut changed = original.clone();
                changed[0] ^= 1;
                fs::write(needed, &changed).unwrap();
                let refused = run_child(root, relocated, set, "resume-in-place");
                assert!(!refused.status.success());
                assert!(
                    String::from_utf8_lossy(&refused.stderr)
                        .contains("no longer the original volume")
                );
                assert_eq!(fs::read(needed).unwrap(), changed);
                assert_eq!(fs::read(&paths.journal).unwrap(), progress);
                assert_eq!(files(&root.join("output")), partial);
                fs::write(needed, original).unwrap();

                fs::rename(needed, &moved).unwrap();
                let refused = run_child(root, relocated, set, "resume-in-place");
                assert!(!refused.status.success());
                assert!(
                    String::from_utf8_lossy(&refused.stderr).contains("remaining archive data")
                );
                assert_eq!(files(&root.join("output")), partial);
                assert!(paths.exists());
                if set.folder == RAR4.folder {
                    let folder = root.join("repicked");
                    fs::create_dir(&folder).unwrap();
                    let path = folder.join(set.second);
                    fs::write(&path, b"This is a different file with the same name").unwrap();
                    let refused = run_child(root, relocated, set, "relocate");
                    assert!(!refused.status.success());
                    let error = String::from_utf8_lossy(&refused.stderr);
                    assert!(error.contains("no longer the original volume"), "{error}");
                    assert_eq!(fs::read(&paths.journal).unwrap(), progress);
                    assert_eq!(files(&root.join("output")), partial);

                    fs::copy(moved, &path).unwrap();
                    assert_success(run_child(root, relocated, set, "relocate"));
                    assert_eq!(fs::read(&paths.journal).unwrap(), progress);
                    assert_eq!(files(&root.join("output")), partial);
                    repicked = Some(path);
                } else {
                    fs::copy(moved, needed).unwrap();
                }

                let removed = before.keys().find(|path| !path.exists()).unwrap();
                fs::write(removed, b"Another file now uses this name").unwrap();
                retired = Some(removed);
            }
            assert_success(run_child(root, relocated, set, "resume-in-place"));
            assert_eq!(files(&root.join("output")), expected, "{point}");
            if let Some(path) = repicked {
                assert!(!path.exists(), "{}", path.display());
            }
            for path in before.keys() {
                if Some(path) == retired {
                    assert_eq!(fs::read(path).unwrap(), b"Another file now uses this name");
                } else {
                    assert!(!path.exists(), "{}", path.display());
                }
            }
        }
        assert!(!paths.exists() && !paths.tail.exists() && !paths.folders.exists());
    }
}

/// `unrar t` and `7z t` on what a restore left find nothing to report, once
/// the volumes are in one folder, where those programs look for them.
fn assert_others_read(root: &Path, relocated: &Path, set: Fixture) {
    let together = tempfile::tempdir().unwrap();
    let chosen = selected(relocated, set);
    let beside = fs::read_dir(root.join("source")).unwrap();
    let volumes = beside
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.to_string_lossy().contains(".hatchzip"))
        .chain(chosen.into_iter().filter(|path| path.exists()));
    let mut count = 0;
    for path in volumes {
        fs::copy(&path, together.path().join(path.file_name().unwrap())).unwrap();
        count += 1;
    }
    assert!(count > 1, "only one volume was left");
    for program in ["unrar", "7z"] {
        match Command::new(program)
            .args(["t", "-p-"])
            .arg(together.path().join(set.first))
            .output()
        {
            Ok(t) => assert_success(t),
            // CI installs both and sets this, so neither is skipped there.
            Err(e) => {
                let expected = std::env::var("HATCHZIP_EXPECT_RAR_READERS");
                assert!(
                    expected.map_or(true, |v| v.is_empty()),
                    "{program} was not run ({e})"
                );
                eprintln!("SKIPPED: {program} was not run ({e})");
            }
        }
    }
}

fn partial_batch(
    root: &Path,
    relocated: &Path,
    set: Fixture,
    paths: &hatchzip_core::journal::Paths,
) -> usize {
    let State::Fresh(job, _) = session::open_kept_volumes(
        paths,
        &selected(relocated, set),
        Destination::Named(root.join("output")),
        None,
        None,
        &Default::default(),
    )
    .unwrap() else {
        panic!("the fixture already has a running extraction");
    };
    let parts = job.storage.parts();
    let first_relocated = parts[1].start;
    let last = parts.last().unwrap().start;
    let mut has_file = false;
    job.units
        .iter()
        .position(|unit| {
            has_file |= unit
                .items
                .iter()
                .any(|item| item.kind == hatchzip_core::archive::Kind::File);
            has_file && unit.start > first_relocated && unit.start < last
        })
        .expect("a batch must leave a selected volume and update more than one volume")
        + 1
}

fn fixture(root: &Path, relocated: Option<&Path>, set: Fixture) -> BTreeMap<PathBuf, Vec<u8>> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../cli/tests/fixtures/rar")
        .join(set.folder);
    let mut before = BTreeMap::new();
    for entry in fs::read_dir(fixtures).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let file = match (relocated, name.to_str().unwrap()) {
            (Some(dir), name) if name == set.second => selected(dir, set)[0].clone(),
            (Some(dir), name) if name == set.fourth => selected(dir, set)[1].clone(),
            _ => root.join("source").join(name),
        };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let bytes = fs::read(entry.path()).unwrap();
        fs::write(&file, &bytes).unwrap();
        before.insert(file, bytes);
    }
    before
}

fn assert_success(run: Output) {
    assert!(
        run.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn kept_rar_volumes_resume_after_a_commit() {
    if let Ok(action) = std::env::var(CHILD) {
        let fixture = std::env::var("HATCHZIP_RAR_FIXTURE").unwrap();
        let set = [RAR5, RAR4]
            .into_iter()
            .find(|set| set.folder == fixture)
            .unwrap();
        child_run(
            &PathBuf::from(std::env::var_os("HATCHZIP_KEPT_RAR_ROOT").unwrap()),
            &PathBuf::from(std::env::var_os("HATCHZIP_KEPT_RAR_RELOCATED").unwrap()),
            set,
            &action,
        );
        return;
    }

    let set = RAR5;
    let control = tempfile::tempdir().unwrap();
    fixture(control.path(), None, set);
    assert_success(run_child(control.path(), control.path(), set, "control"));
    let expected = files(&control.path().join("output"));
    assert_eq!(expected.len(), 18);

    for action in ["resume", "discard"] {
        let run = tempfile::tempdir().unwrap();
        let root = run.path();
        let other = other_filesystem();
        let relocated = other.as_ref().map_or(root, |dir| dir.path());
        let mut before = fixture(root, Some(relocated), set);
        let (_, paths) = session::locate(&archived(root, set)).unwrap();
        let interrupted = run_child(root, relocated, set, "start");
        assert!(!interrupted.status.success());
        assert!(paths.exists());
        let progress: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        let original_len = before.values().map(|bytes| bytes.len() as u64).sum::<u64>();
        assert!(
            progress["committed_len"].as_u64().unwrap() < original_len,
            "child did not commit a batch: {}",
            String::from_utf8_lossy(&interrupted.stdout)
        );
        let partial = files(&root.join("output"));
        assert!(
            !partial.is_empty() && partial.len() < expected.len(),
            "{} files after interruption",
            partial.len()
        );
        for (path, bytes) in &before {
            assert_eq!(&fs::read(path).unwrap(), bytes, "{}", path.display());
        }

        if action == "resume" {
            let journal = fs::read(&paths.journal).unwrap();
            let refused = run_child(root, relocated, set, "resume-without-record");
            assert!(!refused.status.success());
            let error = String::from_utf8_lossy(&refused.stderr);
            assert!(error.contains("does not belong to"), "{error}");
            assert_eq!(fs::read(&paths.journal).unwrap(), journal);
            assert_eq!(files(&root.join("output")), partial);
        }

        let folder = relocated.join("second");
        let moved = relocated.join("temporarily-offline");
        fs::rename(&folder, &moved).unwrap();
        let refused = run_child(root, relocated, set, action);
        assert!(!refused.status.success());
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(error.contains("Reconnect the drive"), "{error}");
        assert_eq!(files(&root.join("output")), partial);
        assert!(paths.exists());
        fs::rename(moved, folder).unwrap();

        let original = &selected(relocated, set)[0];
        let repicked_dir = root.join("repicked");
        fs::create_dir(&repicked_dir).unwrap();
        let repicked = repicked_dir.join(set.second);
        let bytes = before.remove(original).unwrap();
        fs::remove_file(original).unwrap();
        let progress = fs::read(&paths.journal).unwrap();
        if action == "resume" {
            let mut changed = bytes.clone();
            *changed.last_mut().unwrap() ^= 1;
            fs::write(&repicked, changed).unwrap();
            let refused = run_child(root, relocated, set, "relocate");
            assert!(!refused.status.success());
            let error = String::from_utf8_lossy(&refused.stderr);
            assert!(error.contains("no longer the original volume"), "{error}");
            assert_eq!(fs::read(&paths.journal).unwrap(), progress);
            assert_eq!(files(&root.join("output")), partial);
        }
        fs::write(&repicked, &bytes).unwrap();
        assert_success(run_child(root, relocated, set, "relocate"));
        assert_eq!(fs::read(&paths.journal).unwrap(), progress);
        assert_eq!(files(&root.join("output")), partial);
        before.insert(repicked, bytes);

        assert_success(run_child(root, relocated, set, action));
        assert_eq!(
            files(&root.join("output")),
            if action == "resume" {
                expected.clone()
            } else {
                partial
            }
        );
        assert!(!paths.exists() && !paths.tail.exists() && !paths.folders.exists());
        for (path, bytes) in before {
            assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    }
}
