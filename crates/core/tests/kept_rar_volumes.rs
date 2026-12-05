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

fn relocated(root: &Path, folder: &str, name: &str) -> PathBuf {
    // An optional work directory on a second filesystem lets the same
    // crash tests exercise actual cross-drive updates.
    let base = std::env::var_os("HATCHZIP_RAR_TEST_OTHER_FILESYSTEM")
        .map(|dir| PathBuf::from(dir).join(root.file_name().unwrap()))
        .unwrap_or_else(|| root.to_path_buf());
    base.join(folder).join(name)
}

fn selected(root: &Path) -> [PathBuf; 2] {
    [
        relocated(root, "second", "set.part2.rar"),
        relocated(root, "fourth", "set.part4.rar"),
    ]
}

fn run_child(root: &Path, action: &str) -> Output {
    let crash = (action == "start").then_some(("after-journal", "10"));
    run_at(root, action, crash)
}

fn run_at(root: &Path, action: &str, crash: Option<(&str, &str)>) -> Output {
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
    .env_remove("HATCHZIP_CRASH_AFTER")
    .env_remove("HATCHZIP_BATCH_ENTRIES");
    if let Some((point, batch_size)) = crash {
        run.env("HATCHZIP_CRASH_AT", point)
            .env("HATCHZIP_BATCH_ENTRIES", batch_size);
    }
    run.output().unwrap()
}

fn child_run(root: &Path, action: &str) {
    let (primary, paths) = session::locate(&archived(root)).unwrap();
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
    let kept = !matches!(action, "in-place" | "resume-in-place");
    let selected = selected(root);
    let destination = Destination::Named(root.join(if action == "read-restored" {
        "remaining"
    } else {
        "output"
    }));
    let state = match action {
        "start" => session::open_kept_rar(&paths, &selected, destination, None, None, &reads),
        "in-place" => session::open_in_place_rar(&paths, &selected, destination, None, &reads),
        "read-restored" => {
            let surviving: Vec<_> = selected.into_iter().filter(|p| p.exists()).collect();
            session::open_kept_rar(&paths, &surviving, destination, None, None, &reads)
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
            (job, journal)
        }
        State::Resume(job, journal) => {
            assert!(matches!(action, "resume" | "resume-in-place"));
            assert_eq!(journal.keep, kept);
            session::clear_uncommitted(&job, &journal.output).unwrap();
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
    let control = tempfile::tempdir().unwrap();
    fixture(control.path(), false);
    assert_success(run_child(control.path(), "control"));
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
        let before = fixture(root, true);
        let (_, paths) = session::locate(&archived(root)).unwrap();
        let batch = if finish {
            "512".into()
        } else {
            partial_batch(root, &paths).to_string()
        };
        let interrupted = run_at(root, "in-place", Some((point, &batch)));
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
            assert!(selected(root)[0].is_file());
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

        if restore {
            let completed = files(&root.join("output"));
            assert!(!completed.is_empty() && completed.len() < expected.len());
            let restore_interrupted = run_at(root, "restore", Some(("restore-appended", "10")));
            assert_ne!(
                restore_interrupted.status.code(),
                Some(101),
                "{}",
                String::from_utf8_lossy(&restore_interrupted.stderr)
            );
            assert!(!restore_interrupted.status.success() && paths.exists());
            assert_success(run_child(root, "restore"));
            assert!(selected(root)[0].is_file());
            assert_success(run_child(root, "read-restored"));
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
            if point == "rar-after-volume-update" {
                let needed = &selected(root)[0];
                let moved = needed.with_extension("moved");
                let partial = files(&root.join("output"));
                let original = fs::read(needed).unwrap();
                let progress = fs::read(&paths.journal).unwrap();
                let mut changed = original.clone();
                changed[0] ^= 1;
                fs::write(needed, &changed).unwrap();
                let refused = run_child(root, "resume-in-place");
                assert!(!refused.status.success());
                assert!(
                    String::from_utf8_lossy(&refused.stderr)
                        .contains("no longer the original RAR volume")
                );
                assert_eq!(fs::read(needed).unwrap(), changed);
                assert_eq!(fs::read(&paths.journal).unwrap(), progress);
                assert_eq!(files(&root.join("output")), partial);
                fs::write(needed, original).unwrap();

                fs::rename(needed, &moved).unwrap();
                let refused = run_child(root, "resume-in-place");
                assert!(!refused.status.success());
                assert!(String::from_utf8_lossy(&refused.stderr).contains("remaining RAR data"));
                assert_eq!(files(&root.join("output")), partial);
                assert!(paths.exists());
                fs::rename(moved, needed).unwrap();
            }
            assert_success(run_child(root, "resume-in-place"));
            assert_eq!(files(&root.join("output")), expected, "{point}");
            assert!(before.keys().all(|path| !path.exists()));
        }
        assert!(!paths.exists() && !paths.tail.exists() && !paths.folders.exists());
    }
}

fn partial_batch(root: &Path, paths: &hatchzip_core::journal::Paths) -> usize {
    let State::Fresh(job, _) = session::open_kept_rar(
        paths,
        &selected(root),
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

fn fixture(root: &Path, split: bool) -> BTreeMap<PathBuf, Vec<u8>> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/rar/rar5");
    let mut before = BTreeMap::new();
    for entry in fs::read_dir(fixtures).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let file = match (split, name.to_str().unwrap()) {
            (true, "set.part2.rar") => selected(root)[0].clone(),
            (true, "set.part4.rar") => selected(root)[1].clone(),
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
            let volume = selected(root)[0].clone();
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
