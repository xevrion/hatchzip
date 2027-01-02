//! A stop request in the middle of a batch. The units finished by then are
//! claimed like a smaller batch and the archive is cut behind them; the
//! next run extracts only the rest.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use hatchzip_core::archive::storage::Reads;
use hatchzip_core::engine::{Outcome, Progress, Run};
use hatchzip_core::session::{self, Output, State};

type Files = BTreeMap<String, Vec<u8>>;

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
    (0..200)
        .map(|i| (format!("d{}/f{i:03}.bin", i % 7), noise(50_000, i + 1)))
        .collect()
}

fn zip_of(files: &Files, links: bool) -> Vec<u8> {
    use zip::write::{SimpleFileOptions, ZipWriter};
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (i, (name, data)) in files.iter().enumerate() {
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        w.start_file(name, stored).unwrap();
        w.write_all(data).unwrap();
        if links && i % 20 == 0 {
            w.add_symlink(format!("links/l{i:03}"), format!("../{name}"), stored)
                .unwrap();
        }
    }
    w.finish().unwrap().into_inner()
}

/// Runs the archive until `stop_at` bytes are written, or to its end.
/// Returns whether it finished and how many bytes this run wrote.
fn run(archive: &Path, out: &Path, stop_at: u64) -> (bool, u64) {
    let reads = Arc::new(Reads::default());
    let (primary, paths) = session::locate(archive).unwrap();
    let output = Output::Named(out.to_path_buf());
    let state = session::open(&primary, &paths, output, None, true, None, &reads).unwrap();
    let (job, journal) = match state {
        State::Fresh(job, out) => {
            let journal = session::begin(&job, &paths, out, false, None).unwrap();
            (job, journal)
        }
        State::Resume(job, journal) => {
            session::clear_uncommitted(&job, &journal.output, None).unwrap();
            (job, journal)
        }
        State::Orphan(_) => panic!("nothing was left to extract"),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let wrote = Arc::new(AtomicU64::new(0));
    let (asked, count) = (stop.clone(), wrote.clone());
    let run = Run {
        job,
        journal,
        paths,
        stop: &stop,
        progress: Progress {
            on_bytes: Box::new(move |n| {
                if count.fetch_add(n, Ordering::Relaxed) + n >= stop_at {
                    asked.store(true, Ordering::Relaxed);
                }
            }),
            on_commit: Box::new(|_| {}),
        },
        keep_free: 0,
    };
    let finished = matches!(run.execute().unwrap(), Outcome::Finished(_));
    (finished, wrote.load(Ordering::Relaxed))
}

fn assert_all_out(files: &Files, out: &Path) {
    for (name, data) in files {
        assert!(fs::read(out.join(name)).unwrap() == *data, "{name} differs");
    }
}

#[test]
fn a_pause_keeps_the_finished_files_of_a_batch() {
    let dir = tempfile::tempdir().unwrap();
    let (archive, out) = (dir.path().join("a.zip"), dir.path().join("out"));
    let files = files();
    let bytes = zip_of(&files, false);
    fs::write(&archive, &bytes).unwrap();
    let total: u64 = files.values().map(|d| d.len() as u64).sum();

    let (finished, _) = run(&archive, &out, total / 2);
    assert!(!finished);
    let left = fs::metadata(&archive).unwrap().len();
    let whole = bytes.len() as u64;
    // Half is out. What the threads had in hand is all that may be lost.
    assert!(left < whole * 7 / 10, "{left} of {whole} bytes are left");
    assert!(left > whole * 3 / 10, "{left} of {whole} bytes are left");

    let (finished, wrote) = run(&archive, &out, u64::MAX);
    assert!(finished);
    assert!(wrote < total * 7 / 10, "{wrote} of {total} bytes again");
    assert!(!archive.exists());
    assert_all_out(&files, &out);
}

#[test]
fn a_pause_after_the_last_byte_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (archive, out) = (dir.path().join("a.zip"), dir.path().join("out"));
    let files = files();
    fs::write(&archive, zip_of(&files, false)).unwrap();
    let total: u64 = files.values().map(|d| d.len() as u64).sum();
    // Every file is written, so the batch is claimed and the run ends.
    assert_eq!(run(&archive, &out, total), (true, total));
    assert_all_out(&files, &out);
}

#[test]
fn pauses_one_after_the_other_reach_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let (archive, out) = (dir.path().join("a.zip"), dir.path().join("out"));
    let files = files();
    fs::write(&archive, zip_of(&files, false)).unwrap();
    let mut runs = 1;
    while !run(&archive, &out, 2_000_000).0 {
        runs += 1;
        assert!(runs < 20, "the pauses make no progress");
    }
    assert!(runs > 2);
    assert_all_out(&files, &out);
}

/// Each link is claimed once: with the batch its entry was finished in.
#[cfg(unix)]
#[test]
fn links_of_a_paused_batch_are_all_made() {
    let dir = tempfile::tempdir().unwrap();
    let (archive, out) = (dir.path().join("a.zip"), dir.path().join("out"));
    let files = files();
    fs::write(&archive, zip_of(&files, true)).unwrap();
    assert!(!run(&archive, &out, 5_000_000).0);
    assert!(run(&archive, &out, u64::MAX).0);
    assert_all_out(&files, &out);
    for i in (0..files.len()).step_by(20) {
        let link = out.join(format!("links/l{i:03}"));
        assert!(
            fs::symlink_metadata(&link).is_ok(),
            "{} is missing",
            link.display()
        );
    }
}
