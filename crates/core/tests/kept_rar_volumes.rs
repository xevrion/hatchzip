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

fn archived(root: &Path) -> PathBuf {
    root.join("source/set.part1.rar")
}

fn run_child(root: &Path, action: &str) -> Output {
    let mut run = Command::new(std::env::current_exe().unwrap());
    run.args([
        "--exact",
        "kept_rar_volumes_resume_after_a_commit",
        "--nocapture",
    ])
    .env(CHILD, action)
    .env("HATCHZIP_KEPT_RAR_ROOT", root)
    .env("HATCHZIP_STATE_DIR", root.join("state"))
    .env_remove("HATCHZIP_CRASH_AT")
    .env_remove("HATCHZIP_CRASH_AFTER");
    if action == "start" {
        run.env("HATCHZIP_CRASH_AT", "after-journal")
            .env("HATCHZIP_BATCH_ENTRIES", "10");
    }
    run.output().unwrap()
}

fn child_run(root: &Path, action: &str) {
    let (primary, paths) = session::locate(&archived(root)).unwrap();
    if action == "discard" {
        assert!(
            hatchzip_core::restore::restore(&primary, None)
                .unwrap()
                .kept
        );
        return;
    }
    let reads = Default::default();
    let destination = Destination::Named(root.join("output"));
    let state = match action {
        "start" => session::open_kept_rar(
            &paths,
            &[
                root.join("second/set.part2.rar"),
                root.join("fourth/set.part4.rar"),
            ],
            destination,
            None,
            None,
            &reads,
        ),
        _ => session::open(&primary, &paths, destination, None, true, None, &reads),
    }
    .unwrap();
    let (job, journal) = match state {
        State::Fresh(job, output) => {
            let plan = session::plan(&job, &output, false, 0, true).unwrap();
            assert!(plan.fits);
            if action == "start" {
                assert!(!plan.either);
                assert_eq!(plan.normal_needs, plan.needed);
                assert!(plan.reclaims && plan.in_place_needs < plan.normal_needs);
                assert!(session::begin(&job, &paths, output.clone(), false, None).is_err());
                assert!(!paths.exists());
            }
            let journal = session::begin(&job, &paths, output, true, None).unwrap();
            (job, journal)
        }
        State::Resume(job, journal) => {
            assert_eq!(action, "resume");
            assert!(journal.keep);
            session::clear_uncommitted(&job, &journal.output).unwrap();
            (job, journal)
        }
        State::Orphan(_) => panic!("unexpected completed run"),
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

fn fixture(root: &Path, split: bool) -> BTreeMap<PathBuf, Vec<u8>> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/rar/rar5");
    let mut before = BTreeMap::new();
    for entry in fs::read_dir(fixtures).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let subdir = match (split, name.to_str().unwrap()) {
            (true, "set.part2.rar") => "second",
            (true, "set.part4.rar") => "fourth",
            _ => "source",
        };
        let dir = root.join(subdir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(name);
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
        child_run(
            &PathBuf::from(std::env::var_os("HATCHZIP_KEPT_RAR_ROOT").unwrap()),
            &action,
        );
        return;
    }

    let control = tempfile::tempdir().unwrap();
    fixture(control.path(), false);
    assert_success(run_child(control.path(), "control"));
    let expected = files(&control.path().join("output"));
    assert_eq!(expected.len(), 18);

    for action in ["resume", "discard"] {
        let run = tempfile::tempdir().unwrap();
        let root = run.path();
        let before = fixture(root, true);
        let (_, paths) = session::locate(&archived(root)).unwrap();
        let interrupted = run_child(root, "start");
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
            let volume = root.join("second/set.part2.rar");
            let moved = volume.with_extension("moved");
            fs::rename(&volume, &moved).unwrap();
            assert!(!run_child(root, "resume").status.success());
            assert_eq!(files(&root.join("output")), partial);
            assert!(paths.exists());
            fs::rename(moved, volume).unwrap();
        }
        assert_success(run_child(root, action));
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
