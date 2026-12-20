//! Names Android's shared storage refuses, extracted under names it takes.
//! Every run happens in a child process of this test binary with Android's
//! rules forced on (`HATCHZIP_ANDROID_RULES`), so a crash point can abort it.
//! Unix only, as the command line's Android tests: Windows refuses these
//! names for itself.
#![cfg(all(debug_assertions, unix))]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;

use hatchzip_core::engine::{self, Outcome, Progress, Run};
use hatchzip_core::session::{self, Output as Destination, State};

const CHILD: &str = "HATCHZIP_ANDROID_NAMES_CHILD";
const ROOT: &str = "HATCHZIP_ANDROID_NAMES_ROOT";

/// The tar's hard links: name, target and the name it comes out under. One
/// is renamed itself, the other only points at a renamed file.
const LINKS: [(&str, &str, &str); 2] = [
    ("copy?", "Q\"Q.txt", "copy\u{ff1f}"),
    ("copy", "what?.txt", "copy"),
];

/// One byte past the 255 a name may have.
fn long() -> String {
    format!("{}.txt", "l".repeat(252))
}

/// Each file as the archive names it, the name it must come out under, and
/// its bytes, in the archive's order. `q＂q.txt` is a name Android takes, so
/// `Q"Q.txt`, renamed onto it but for case, is numbered; so is `dir.`, next
/// to `dir`. `q＂q.txt` comes last, so it is the first out: a resume that
/// chose the names again, without it, would not number `Q"Q.txt`.
fn entries() -> Vec<(String, String, Vec<u8>)> {
    let names = [
        ("notes: draft.txt", "notes\u{ff1a} draft.txt".to_string()),
        ("what?.txt", "what\u{ff1f}.txt".into()),
        ("Q\"Q.txt", "Q\u{ff02}Q (2).txt".into()),
        ("p|q*.bin", "p\u{ff5c}q\u{ff0a}.bin".into()),
        ("dir./x.bin", "dir (2)/x.bin".into()),
        ("dir./y.bin", "dir (2)/y.bin".into()),
        ("dir/z.bin", "dir/z.bin".into()),
        ("end.", "end".into()),
        ("", format!("{}.txt", "l".repeat(251))),
        ("q\u{ff02}q.txt", "q\u{ff02}q.txt".into()),
    ];
    let mut seed = 0x2545_f491_u32;
    names
        .into_iter()
        .enumerate()
        .map(|(i, (from, to))| {
            let from = if from.is_empty() {
                long()
            } else {
                from.to_string()
            };
            let bytes = (0..[70_000, 1, 4096, 300_000, 0, 12_345, 65_536, 999][i % 8])
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    if i % 2 == 0 {
                        seed as u8
                    } else {
                        (seed % 7) as u8
                    }
                })
                .collect();
            (from, to, bytes)
        })
        .collect()
}

fn kind(root: &Path) -> String {
    fs::read_to_string(root.join("kind")).unwrap()
}

fn archive(root: &Path) -> PathBuf {
    root.join("in").join(format!("names.{}", kind(root)))
}

fn output(root: &Path) -> PathBuf {
    root.join("out")
}

/// A ZIP of the files, or a tar of them with [`LINKS`] before the last.
fn setup(kind: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("in")).unwrap();
    fs::write(root.join("kind"), kind).unwrap();
    let files = entries();
    if kind == "zip" {
        let mut zip = zip::ZipWriter::new(fs::File::create(archive(root)).unwrap());
        for (i, (name, _, bytes)) in files.iter().enumerate() {
            let method = if i % 2 == 0 {
                zip::CompressionMethod::Stored
            } else {
                zip::CompressionMethod::Deflated
            };
            let options = zip::write::SimpleFileOptions::default().compression_method(method);
            zip.start_file(name.as_str(), options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        return dir;
    }
    let mut tar = tar::Builder::new(Vec::new());
    let (last, rest) = files.split_last().unwrap();
    let file = |tar: &mut tar::Builder<Vec<u8>>, (name, _, bytes): &(String, String, Vec<u8>)| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut header, name, bytes.as_slice())
            .unwrap();
    };
    rest.iter().for_each(|f| file(&mut tar, f));
    for (name, target, _) in LINKS {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        tar.append_link(&mut header, name, target).unwrap();
    }
    file(&mut tar, last);
    let mut bytes = tar.into_inner().unwrap();
    if kind == "tar.gz" {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&bytes).unwrap();
        bytes = gz.finish().unwrap();
    }
    fs::write(archive(root), bytes).unwrap();
    dir
}

/// What the output must hold: every file under its new name, and in a tar
/// each link, with its target's bytes.
fn want(kind: &str) -> BTreeMap<PathBuf, Vec<u8>> {
    let files = entries();
    let mut want: BTreeMap<_, _> = files
        .iter()
        .map(|(_, to, bytes)| (PathBuf::from(to), bytes.clone()))
        .collect();
    if kind != "zip" {
        for (_, target, out) in LINKS {
            let bytes = &files.iter().find(|f| f.0 == target).unwrap().2;
            want.insert(PathBuf::from(out), bytes.clone());
        }
    }
    want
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

/// Runs `action` in a child process under Android's rules, one entry per
/// batch, with `env` on top.
fn spawn(root: &Path, action: &str, env: &[(&str, &str)]) -> Output {
    let mut run = Command::new(std::env::current_exe().unwrap());
    run.args(["--exact", "child", "--nocapture"])
        .env(CHILD, action)
        .env(ROOT, root)
        .env("HATCHZIP_STATE_DIR", root.join("state"))
        .env("HATCHZIP_ANDROID_RULES", "1")
        .env("HATCHZIP_BATCH_ENTRIES", "1")
        .env_remove("HATCHZIP_CRASH_AT")
        .env_remove("HATCHZIP_CRASH_AFTER")
        .envs(env.iter().copied());
    run.output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn succeeds(root: &Path, action: &str) {
    let out = spawn(root, action, &[]);
    assert!(out.status.success(), "{action}: {}", said(&out));
}

/// Kills an extraction at `point`, after it passed it `after` times.
fn crashes_at(root: &Path, point: &str, after: &str, env: &[(&str, &str)]) {
    let mut all = vec![
        ("HATCHZIP_CRASH_AT", point),
        ("HATCHZIP_CRASH_AFTER", after),
    ];
    all.extend_from_slice(env);
    let out = spawn(root, "extract", &all);
    // Aborted at the point, not failed on the way there.
    assert!(
        !out.status.success() && out.status.code() != Some(101) && !said(&out).contains("panicked"),
        "the run was to stop at {point}: {}",
        said(&out)
    );
}

/// Killed at its third journal: the last three entries are out, `q＂q.txt`
/// and, in a tar, both links, whose targets are still in the archive.
fn crashes(root: &Path) {
    crashes_at(root, "after-journal", "2", &[]);
}

fn journal(root: &Path) -> serde_json::Value {
    let (_, paths) = session::locate(&archive(root)).unwrap();
    serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap()
}

#[test]
fn refused_names_come_out_under_names_android_takes() {
    for kind in ["zip", "tar", "tar.gz"] {
        let dir = setup(kind);
        let root = dir.path();
        succeeds(root, "extract");
        assert_eq!(extracted(&output(root)), want(kind), "{kind}");
        assert!(!archive(root).exists(), "{kind}");
    }
}

/// A run killed halfway resumes under the names its journal recorded,
/// though a tar no longer holds `q＂q.txt`, which numbered `Q"Q.txt`.
#[test]
fn a_resume_after_a_kill_uses_the_same_names() {
    for kind in ["zip", "tar"] {
        let dir = setup(kind);
        let root = dir.path();
        crashes(root);
        let names = journal(root)["renamed"].clone();
        let pairs = names.as_array().expect("the journal records the names");
        assert!(
            pairs
                .iter()
                .any(|p| p[0] == "Q\"Q.txt" && p[1] == "Q\u{ff02}Q (2).txt"),
            "{kind}: {names}"
        );
        let partial = extracted(&output(root));
        assert!(partial.contains_key(Path::new("q\u{ff02}q.txt")), "{kind}");
        assert!(partial.len() < want(kind).len(), "{kind}");
        succeeds(root, "extract");
        assert_eq!(extracted(&output(root)), want(kind), "{kind}");
        assert!(!archive(root).exists(), "{kind}");
    }
}

/// A compressed tar killed inside a renamed file, whose archive bytes are
/// partly freed, goes on writing it under its new name.
#[test]
fn a_compressed_tar_killed_inside_a_renamed_file_resumes_it() {
    let dir = setup("tar.gz");
    let root = dir.path();
    let step = [("HATCHZIP_STREAM_STEP", "4096")];
    crashes_at(root, "stream-after-journal", "3", &step);
    let point = journal(root)["resume"]["stream"]["at"]["file"].clone();
    assert_eq!(point["path"], "notes: draft.txt", "{point}");
    let part = output(root).join("notes\u{ff1a} draft.txt.hatchzip-part");
    assert!(part.exists(), "no part file under the new name");
    let out = spawn(root, "extract", &step);
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(extracted(&output(root)), want("tar.gz"));
    assert!(!archive(root).exists());
}

/// Every entry of the archive at `path`: its name and, for a link, its
/// target.
fn names_in(kind: &str, path: &Path) -> BTreeSet<(String, Option<String>)> {
    let file = fs::File::open(path).unwrap();
    if kind == "zip" {
        let zip = zip::ZipArchive::new(file).unwrap();
        return zip
            .file_names()
            .map(|n| (n.unwrap().to_string(), None))
            .collect();
    }
    let mut tar = tar::Archive::new(file);
    tar.entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let name = e.path().unwrap().to_string_lossy().into_owned();
            let link = e
                .link_name()
                .unwrap()
                .map(|l| l.to_string_lossy().into_owned());
            (name, link)
        })
        .collect()
}

/// A restore after a kill gives back an archive of the entries left under
/// the archive's own names, the links that went out with it included, and
/// leaves the files out where they are. The two together hold every
/// entry's bytes.
#[test]
fn a_restore_after_a_kill_gives_back_the_archive_names() {
    for kind in ["zip", "tar"] {
        let dir = setup(kind);
        let root = dir.path();
        crashes(root);
        let partial = extracted(&output(root));
        succeeds(root, "restore");
        assert_eq!(extracted(&output(root)), partial, "{kind}");
        let mut left: BTreeSet<_> = entries()
            .into_iter()
            .map(|(from, _, _)| (from, None))
            .filter(|(from, _)| from != "q\u{ff02}q.txt")
            .collect();
        if kind == "zip" {
            left.remove(&(long(), None));
            left.remove(&("end.".to_string(), None));
        } else {
            left.extend(LINKS.map(|(n, t, _)| (n.to_string(), Some(t.to_string()))));
        }
        assert_eq!(names_in(kind, &archive(root)), left, "{kind}");
        fs::rename(output(root), root.join("first")).unwrap();
        succeeds(root, "extract");
        let mut all: Vec<Vec<u8>> = partial.into_values().collect();
        all.extend(extracted(&output(root)).into_values());
        all.sort();
        let mut wanted: Vec<Vec<u8>> = want(kind).into_values().collect();
        wanted.sort();
        assert!(all == wanted, "{kind}: the bytes differ");
    }
}

/// The desktop keeps refusing them, before anything is touched.
#[test]
fn the_desktop_still_refuses_them() {
    let dir = setup("zip");
    let root = dir.path();
    let before = fs::read(archive(root)).unwrap();
    let mut run = Command::new(std::env::current_exe().unwrap());
    let out = run
        .args(["--exact", "child", "--nocapture"])
        .env(CHILD, "extract")
        .env(ROOT, root)
        .env("HATCHZIP_STATE_DIR", root.join("state"))
        .env_remove("HATCHZIP_ANDROID_RULES")
        .output()
        .unwrap();
    // Only the long name is refused off Android.
    assert!(!out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("cannot be created"), "{}", said(&out));
    assert_eq!(fs::read(archive(root)).unwrap(), before);
}

/// The entry point of every child process; does nothing in the parent.
#[test]
fn child() {
    let Ok(action) = std::env::var(CHILD) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let refused = |e: anyhow::Error| -> ! {
        println!("{e:#}");
        std::process::exit(1)
    };
    let (primary, paths) = session::locate(&archive(&root)).unwrap();
    if action == "restore" {
        hatchzip_core::restore::restore(&primary, None).unwrap_or_else(|e| refused(e));
        return;
    }
    let reads = Default::default();
    let state = session::open(
        &primary,
        &paths,
        Destination::Named(output(&root)),
        None,
        true,
        None,
        &reads,
    )
    .unwrap_or_else(|e| refused(e));
    let (job, journal) = match state {
        State::Fresh(job, out) => {
            let journal = session::begin(&job, &paths, out, false, None);
            (job, journal.unwrap_or_else(|e| refused(e)))
        }
        State::Resume(job, journal) => {
            session::clear_uncommitted(&job, &journal.output, None).unwrap();
            (job, journal)
        }
        State::Orphan(mut journal) => {
            engine::finish_orphaned(&mut journal, &paths).unwrap_or_else(|e| refused(e));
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
