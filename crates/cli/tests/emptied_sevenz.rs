//! A 7z solid block streamed in a run whose front end deletes the archive
//! itself (`session::begin_leaving_archive`): killed inside the block, where
//! the journal holds a 7z resume point, resumed, and stopped at "emptied".
//! The runs go through the engine as such a front end would, each in a child
//! process of this test binary, so a crash point can abort it and the record
//! of the run stays in the test's own state folder. `crates/core/tests/
//! emptied.rs` has the rest of this end state.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;

use common::*;
use hatchzip_core::engine::{self, Outcome, Progress, Run};
use hatchzip_core::session::{self, Output as Destination, State};
use sevenz_rust2::encoder_options::Lzma2Options;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

const CHILD: &str = "HATCHZIP_EMPTIED_7Z_CHILD";
const ROOT: &str = "HATCHZIP_EMPTIED_7Z_ROOT";
/// Input between two dictionary resets, and the step between resume points.
const CHUNK: u64 = 1024 * 1024;
const STEP: &str = "1048576";

/// Words with some noise, so LZMA2 has both matches and literals.
fn text(len: usize, seed: u64) -> Vec<u8> {
    let words = ["every", "byte", "of", "the", "block", "comes", "back", "7z"];
    let noise = noise(len, seed);
    let mut out = Vec::with_capacity(len + 16);
    let mut i = 0usize;
    while out.len() < len {
        if i.is_multiple_of(53) {
            out.extend_from_slice(&noise[out.len()..(out.len() + 256).min(len)]);
        } else {
            out.extend_from_slice(words[(i * 7 + seed as usize) % words.len()].as_bytes());
            out.push(b' ');
        }
        i += 1;
    }
    out.truncate(len);
    out
}

/// `a/` is the first block, `game/` the large one, `z/` the last.
fn files() -> Files {
    let mut files = Files::new();
    files.insert("a/readme.txt".into(), b"first block\n".to_vec());
    files.insert("game/huge.bin".into(), text(6 * 1024 * 1024 + 321, 2));
    files.insert("game/mid.bin".into(), noise(700 * 1024, 3));
    for i in 0..10 {
        files.insert(
            format!("game/small/{i:02}.txt"),
            text(9_000 + i, 10 + i as u64),
        );
    }
    files.insert("z/end.txt".into(), b"last block\n".to_vec());
    files
}

fn archive(root: &Path) -> PathBuf {
    root.join("in").join("game.7z")
}

fn output(root: &Path) -> PathBuf {
    root.join("out")
}

fn build(root: &Path, files: &Files) {
    fs::create_dir_all(root.join("in")).unwrap();
    let mut w = ArchiveWriter::create(archive(root)).unwrap();
    // Two threads: see `sevenz_stream.rs` for why not one.
    w.set_content_methods(vec![Lzma2Options::from_level_mt(1, 2, CHUNK).into()]);
    w.push_archive_entry::<&[u8]>(ArchiveEntry::new_directory(EMPTY_DIR), None)
        .unwrap();
    for prefix in ["a/", "game/", "z/"] {
        let group: Vec<_> = files
            .iter()
            .filter(|(n, _)| n.starts_with(prefix))
            .collect();
        let entries = group
            .iter()
            .map(|(n, _)| ArchiveEntry::new_file(n))
            .collect();
        let readers = group
            .iter()
            .map(|(_, d)| SourceReader::new(Cursor::new(d.to_vec())))
            .collect();
        w.push_archive_entries(entries, readers).unwrap();
    }
    w.finish().unwrap();
}

fn spawn(root: &Path, action: &str, crash: Option<(&str, &str)>) -> Output {
    let mut run = Command::new(std::env::current_exe().unwrap());
    run.args(["--exact", "child", "--nocapture"])
        .env(CHILD, action)
        .env(ROOT, root)
        .env("HATCHZIP_STATE_DIR", root.join("state"))
        .env("HATCHZIP_STREAM_STEP", STEP)
        .env_remove("HATCHZIP_CRASH_AT")
        .env_remove("HATCHZIP_CRASH_AFTER");
    if let Some((point, after)) = crash {
        run.env("HATCHZIP_CRASH_AT", point)
            .env("HATCHZIP_CRASH_AFTER", after);
    }
    run.output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn journal(root: &Path) -> serde_json::Value {
    let (_, paths) = session::locate(&archive(root)).unwrap();
    serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap()
}

#[test]
fn a_block_killed_inside_resumes_into_emptied() {
    let files = files();
    for after in ["0", "2"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        build(root, &files);

        let out = spawn(root, "start", Some(("stream-after-journal", after)));
        // Aborted at the point, not failed on the way there.
        assert!(
            !out.status.success() && out.status.code() != Some(101),
            "{after}: {}",
            said(&out)
        );
        let j = journal(root);
        // Version 16 whatever else the journal holds, a 7z point included,
        // which on its own would be 15.
        assert_eq!(j["version"], 16, "{after}: {j}");
        assert_eq!(j["leave_archive"], true, "{after}: {j}");
        // Without hole punching the block is not streamed and there is no
        // point; where there is one, it is the 7z block's. CI says where
        // punching is expected to work.
        if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some() {
            assert!(!j["resume"].is_null(), "{after}: no point: {j}");
        }
        if !j["resume"].is_null() {
            assert_eq!(j["resume"]["stream"]["kind"], "7z", "{after}: {j}");
        }
        assert!(fs::metadata(archive(root)).unwrap().len() > 0);

        let out = spawn(root, "reopen", None);
        assert!(out.status.success(), "{after}: {}", said(&out));
        assert_tree(&output(root), &files);
        assert_eq!(fs::metadata(archive(root)).unwrap().len(), 0, "{after}");
        let j = journal(root);
        assert_eq!(j["emptied"], true, "{after}: {j}");
        assert_eq!(j["done"], true, "{after}: {j}");
        assert_eq!(j["version"], 16, "{after}: {j}");
        assert!(j["resume"].is_null(), "{after}: {j}");

        fs::remove_file(archive(root)).unwrap();
        let out = spawn(root, "finish", None);
        assert!(out.status.success(), "{after}: {}", said(&out));
        let left: Vec<_> = fs::read_dir(root.join("in")).unwrap().collect();
        assert!(left.is_empty(), "{after}: progress files left: {left:?}");
        assert_tree(&output(root), &files);
    }
}

/// The entry point of every child process; does nothing in the parent.
#[test]
fn child() {
    let Ok(action) = std::env::var(CHILD) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    session::front_end_deletes_archives();
    let (primary, paths) = session::locate(&archive(&root)).unwrap();
    if action == "finish" {
        engine::finish_emptied(&paths).unwrap();
        return;
    }
    let reads = Default::default();
    let destination = Destination::Named(output(&root));
    let state = session::open(&primary, &paths, destination, None, true, None, &reads).unwrap();
    let (job, journal) = match state {
        State::Fresh(job, out) => {
            assert_eq!(action, "start");
            let journal = session::begin_leaving_archive(&job, &paths, out, None).unwrap();
            (job, journal)
        }
        State::Resume(job, journal) => {
            assert_eq!(action, "reopen");
            session::clear_uncommitted(&job, &journal.output, None).unwrap();
            (job, journal)
        }
        State::Orphan(_) => panic!("{action}: the block was left half done"),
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
