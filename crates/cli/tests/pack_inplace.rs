//! Contract tests for the debug-only single-file in-place packer. It refuses
//! other systems, which it cannot ask for a file's holes.
#![cfg(any(target_os = "linux", windows))]

mod common;

use common::{aborted, assert_ok, extract, noise};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const FRAME: usize = 1_048_576;
const MARKER: &str = "hatchzip-inplace-lab";
const FRAME_POINTS: &[&str] = &[
    "before-frame",
    "mid-frame",
    "before-sync",
    "after-sync",
    "after-verify",
    "before-checkpoint",
    "after-checkpoint",
    "before-punch",
    "mid-punch",
    "before-source-sync",
    "after-punch",
];
const ONCE_POINTS: &[&str] = &[
    "after-lock",
    "after-hash",
    "after-create",
    "before-rename",
    "after-rename",
    "after-setup",
    "before-publish",
    "after-rename-final",
    "after-publish",
    "after-published-record",
    "before-cleanup",
    "after-unlink",
    "after-cleanup",
    "after-record-removed",
];
const RESUME_POINTS: &[&str] = &[
    "resume-validated",
    "resume-synced",
    "resume-truncated",
    "resume-punched",
];

struct Lab {
    _tmp: TempDir,
    dir: PathBuf,
    source: PathBuf,
    work: PathBuf,
    part: PathBuf,
    final_path: PathBuf,
    record: PathBuf,
    original: Vec<u8>,
}
impl Lab {
    fn new(original: Vec<u8>) -> Self {
        let tmp = TempDir::new().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(dir.join("state")).unwrap();
        fs::write(dir.join(MARKER), "").unwrap();
        let source = dir.join("input.bin");
        fs::write(&source, &original).unwrap();
        Self {
            _tmp: tmp,
            work: dir.join("input.bin.hatchzip-inplace-source"),
            part: dir.join("input.bin.zst.hatchzip-inplace-part"),
            final_path: dir.join("input.bin.zst"),
            record: dir.join("state/inplace.json"),
            dir,
            source,
            original,
        }
    }
    fn command(&self, resume: bool, knob: Option<(&str, &str)>, keep: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
        c.args(["pack"]).arg(&self.source).args([
            "--format",
            "zst",
            "--remove-sources",
            "--yes",
            "--keep-free",
            keep,
        ]);
        if resume {
            c.arg("--resume");
        }
        c.env_remove("HATCHZIP_INPLACE_CRASH")
            .env_remove("HATCHZIP_INPLACE_FAIL")
            .env_remove("HATCHZIP_STEP_CRASH");
        c.env("HATCHZIP_INPLACE_LAB", &self.dir)
            .env("HATCHZIP_STATE_DIR", self.dir.join("state"))
            .env("HATCHZIP_INPLACE_FRAME", FRAME.to_string());
        if let Some((key, value)) = knob {
            c.env(key, value);
        }
        c
    }
    fn run(&self, resume: bool, knob: Option<(&str, &str)>, keep: &str) -> Output {
        self.command(resume, knob, keep).output().unwrap()
    }
    fn invariant(&self) {
        if !self.record.exists() {
            if self.source.exists() {
                assert_eq!(fs::read(&self.source).unwrap(), self.original);
            } else {
                assert_eq!(decode(&self.final_path), self.original);
            }
            return;
        }
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&self.record).unwrap()).unwrap();
        let state = record.get("state").unwrap_or(&record);
        let frames = state["frames"].as_u64().expect("record frames") as usize;
        let committed = state["committed"].as_u64().expect("record committed") as usize;
        let archive = if self.part.exists() {
            &self.part
        } else {
            &self.final_path
        };
        let bytes = fs::read(archive).unwrap();
        let prefix = if committed == 0 {
            Vec::new()
        } else {
            zstd::stream::decode_all(&bytes[..committed]).unwrap()
        };
        let released = (frames * FRAME).min(self.original.len());
        assert_eq!(prefix, self.original[..released]);
        let source = if self.work.exists() {
            &self.work
        } else {
            &self.source
        };
        if source.exists() {
            let remain = fs::read(source).unwrap();
            assert_eq!(&remain[released..], &self.original[released..]);
            for (actual, expected) in remain[..released]
                .chunks(4096)
                .zip(self.original[..released].chunks(4096))
            {
                assert!(
                    actual == expected || actual.iter().all(|&b| b == 0),
                    "released unit changed to non-original data"
                );
            }
        } else {
            assert_eq!(released, self.original.len());
        }
    }
    fn finish(&self) {
        assert_ok(&self.run(self.record.exists(), None, "0"));
        let actual = decode(&self.final_path);
        assert_eq!(actual, self.original);
        assert_eq!(Sha256::digest(&actual), Sha256::digest(&self.original));
        let archive = fs::read(&self.final_path).unwrap();
        let mut at = 0;
        while at < archive.len() {
            let magic = u32::from_le_bytes(archive[at..at + 4].try_into().unwrap());
            if magic == 0x184d2a50 {
                let size = u32::from_le_bytes(archive[at + 4..at + 8].try_into().unwrap()) as usize;
                assert!(archive[at + 8..at + 8 + size].iter().all(|&b| b == 0));
                at += 8 + size;
            } else {
                assert_eq!(at % 4096, 0);
                at += zstd::zstd_safe::find_frame_compressed_size(&archive[at..]).unwrap();
            }
        }
        assert!(!self.work.exists() && !self.part.exists() && !self.record.exists());
        assert!(!self.source.exists());
        let state_names: Vec<_> = fs::read_dir(self.dir.join("state"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(state_names, ["inplace.lock"]);
        let back = self.dir.join("back");
        assert_ok(&extract(
            &self.final_path,
            &back,
            &[(
                "HATCHZIP_STATE_DIR",
                self.dir.join("state").to_str().unwrap(),
            )],
        ));
        assert_eq!(fs::read(back.join("input.bin")).unwrap(), self.original);
    }
}
fn decode(path: &Path) -> Vec<u8> {
    let mut v = Vec::new();
    zstd::stream::read::Decoder::new(fs::File::open(path).unwrap())
        .unwrap()
        .read_to_end(&mut v)
        .unwrap();
    v
}
fn crash(lab: &Lab, resume: bool, knob: &str, value: &str) {
    let out = lab.run(resume, Some((knob, value)), "0");
    assert!(aborted(&out), "{value}: {out:?}");
    let marker = if knob == "HATCHZIP_STEP_CRASH" {
        "STEP_CRASH"
    } else {
        "INPLACE_CRASH"
    };
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&format!("{marker} {value}")),
        "{out:?}"
    );
    lab.invariant();
}

#[test]
fn crash_at_every_boundary() {
    for &point in ONCE_POINTS {
        let lab = Lab::new(noise(3 * FRAME + 7, 1));
        crash(&lab, false, "HATCHZIP_INPLACE_CRASH", &format!("{point}:1"));
        if point == "after-record-removed" {
            assert_eq!(decode(&lab.final_path), lab.original);
        } else {
            lab.finish();
        }
    }
    for &point in FRAME_POINTS {
        for frame in 1..=2 {
            let lab = Lab::new(noise(3 * FRAME + 7, 2));
            crash(
                &lab,
                false,
                "HATCHZIP_INPLACE_CRASH",
                &format!("{point}:{frame}"),
            );
            lab.finish();
        }
    }
}

#[test]
fn crash_during_record_saves_and_recovery() {
    for step in [
        "full-flush@inplace.json.tmp",
        "rename@inplace.json",
        "full-flush@state",
    ] {
        for nth in [1, 3] {
            let lab = Lab::new(noise(3 * FRAME + 7, 3));
            crash(&lab, false, "HATCHZIP_STEP_CRASH", &format!("{step}@{nth}"));
            lab.finish();
        }
    }
    for &point in RESUME_POINTS {
        let lab = Lab::new(noise(3 * FRAME + 7, 4));
        crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "mid-frame:2");
        crash(&lab, true, "HATCHZIP_INPLACE_CRASH", &format!("{point}:1"));
        lab.finish();
    }
    let lab = Lab::new(noise(3 * FRAME + 7, 5));
    crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "after-checkpoint:1");
    for &point in RESUME_POINTS {
        crash(&lab, true, "HATCHZIP_INPLACE_CRASH", &format!("{point}:1"));
    }
    for &point in [
        "before-frame:2",
        "mid-frame:2",
        "after-sync:2",
        "after-checkpoint:2",
    ]
    .iter()
    {
        crash(&lab, true, "HATCHZIP_INPLACE_CRASH", point);
    }
    lab.finish();
}

#[test]
fn frame_sizes_and_contents() {
    for len in [0, 1, FRAME - 1, FRAME, FRAME + 1, 3 * FRAME + 7] {
        for kind in 0..4 {
            let bytes = match kind {
                0 => noise(len, 6),
                1 => (0..len).map(|i| b"text line\n"[i % 10]).collect(),
                2 => (0..len)
                    .map(|i| {
                        if i % 2 == 0 {
                            (i.wrapping_mul(37) >> 3) as u8
                        } else {
                            b'a'
                        }
                    })
                    .collect(),
                _ => vec![0; len],
            };
            Lab::new(bytes).finish();
        }
    }
}

#[test]
fn injected_failures_stop_without_panicking_and_resume() {
    for point in ONCE_POINTS
        .iter()
        .chain(FRAME_POINTS.iter())
        .chain(RESUME_POINTS.iter())
    {
        let lab = Lab::new(noise(3 * FRAME + 7, 7));
        let recovery = RESUME_POINTS.contains(point);
        if recovery {
            crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "mid-frame:2");
        }
        let value = format!("{point}:1");
        let out = lab.run(recovery, Some(("HATCHZIP_INPLACE_FAIL", &value)), "0");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && !aborted(&out), "{value}: {out:?}");
        assert!(
            err.contains(&format!("injected failure at {value}")) && !err.contains("panicked"),
            "{err}"
        );
        lab.invariant();
        if *point == "after-record-removed" {
            assert_eq!(decode(&lab.final_path), lab.original);
        } else {
            lab.finish();
        }
    }
    for point in FRAME_POINTS {
        let lab = Lab::new(noise(3 * FRAME + 7, 17));
        let value = format!("{point}:2");
        let out = lab.run(false, Some(("HATCHZIP_INPLACE_FAIL", &value)), "0");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && !aborted(&out), "{value}: {out:?}");
        assert!(
            err.contains(&format!("injected failure at {value}")) && !err.contains("panicked"),
            "{err}"
        );
        lab.invariant();
        lab.finish();
    }
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else if p.file_name().unwrap() != "inplace.lock" {
                out.push((
                    p.strip_prefix(root).unwrap().to_owned(),
                    fs::read(&p).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}
#[track_caller]
fn refused_unchanged(lab: &Lab, resume: bool, keep: &str) {
    let before = snapshot(&lab.dir);
    let result = lab.run(resume, None, keep);
    assert!(!result.status.success() && !aborted(&result), "{result:?}");
    assert_eq!(snapshot(&lab.dir), before);
}

#[test]
fn corrupt_recovery_inputs_are_refused_without_mutation() {
    for case in [
        "corrupt-record",
        "truncated-record",
        "missing-record",
        "old-version",
        "corrupt-prefix",
        "truncated-partial",
        "garbage-tail",
        "changed-suffix",
        "changed-prefix",
        "swapped-part",
        "swapped-work",
        "both-archives",
    ] {
        let lab = Lab::new(noise(3 * FRAME + 7, 8));
        crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "after-punch:1");
        match case {
            "corrupt-record" => fs::write(&lab.record, b"bad").unwrap(),
            "truncated-record" => {
                let mut b = fs::read(&lab.record).unwrap();
                b.truncate(b.len() / 2);
                fs::write(&lab.record, b).unwrap();
            }
            "missing-record" => fs::remove_file(&lab.record).unwrap(),
            "old-version" => {
                let mut v: serde_json::Value =
                    serde_json::from_slice(&fs::read(&lab.record).unwrap()).unwrap();
                v["state"]["version"] = 1.into();
                fs::write(&lab.record, serde_json::to_vec(&v).unwrap()).unwrap();
            }
            "corrupt-prefix" => {
                let mut b = fs::read(&lab.part).unwrap();
                b[0] ^= 1;
                fs::write(&lab.part, b).unwrap();
            }
            "truncated-partial" => {
                let f = fs::OpenOptions::new().write(true).open(&lab.part).unwrap();
                f.set_len(1).unwrap();
            }
            "garbage-tail" => {
                use std::io::Write;
                fs::OpenOptions::new()
                    .append(true)
                    .open(&lab.part)
                    .unwrap()
                    .write_all(b"garbage")
                    .unwrap();
            }
            "changed-suffix" | "changed-prefix" => {
                use std::io::{Seek, SeekFrom, Write};
                let mut f = fs::OpenOptions::new().write(true).open(&lab.work).unwrap();
                f.seek(SeekFrom::Start(if case == "changed-suffix" {
                    (2 * FRAME) as u64
                } else {
                    0
                }))
                .unwrap();
                f.write_all(b"changed").unwrap();
            }
            "swapped-part" => {
                let replacement = lab.dir.join("replacement");
                fs::copy(&lab.part, &replacement).unwrap();
                fs::rename(replacement, &lab.part).unwrap();
            }
            "swapped-work" => {
                let replacement = lab.dir.join("replacement");
                fs::copy(&lab.work, &replacement).unwrap();
                fs::rename(replacement, &lab.work).unwrap();
            }
            "both-archives" => {
                fs::copy(&lab.part, &lab.final_path).unwrap();
            }
            _ => unreachable!(),
        }
        println!("case {case}");
        refused_unchanged(&lab, true, "0");
    }
}

#[test]
fn conflicts_and_space_reserve_are_refused() {
    let lab = Lab::new(noise(FRAME + 1, 9));
    fs::write(&lab.final_path, b"existing destination").unwrap();
    refused_unchanged(&lab, false, "0");
    fs::remove_file(&lab.final_path).unwrap();
    refused_unchanged(&lab, false, "18446744073709551615");
    crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "after-punch:1");
    refused_unchanged(&lab, false, "0");
    refused_unchanged(&lab, true, "18446744073709551615");
    lab.finish();
}

#[test]
fn reused_source_and_late_destination() {
    let lab = Lab::new(noise(FRAME + 1, 10));
    crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "before-publish:1");
    fs::write(&lab.source, b"newcomer").unwrap();
    fs::write(&lab.final_path, b"new destination").unwrap();
    refused_unchanged(&lab, true, "0");
    fs::remove_file(&lab.final_path).unwrap();
    assert_ok(&lab.run(true, None, "0"));
    assert_eq!(fs::read(&lab.source).unwrap(), b"newcomer");
    assert_eq!(decode(&lab.final_path), lab.original);
}

#[test]
fn empty_leftover_partial_is_reused() {
    let lab = Lab::new(noise(FRAME + 1, 11));
    fs::write(&lab.part, []).unwrap();
    lab.finish();
}

#[test]
fn empty_leftover_partial_stays_when_run_is_refused() {
    let lab = Lab::new(noise(FRAME + 1, 13));
    fs::write(&lab.part, []).unwrap();
    fs::write(&lab.final_path, b"existing").unwrap();
    refused_unchanged(&lab, false, "0");
    assert!(lab.part.exists());
}

#[test]
fn hard_link_and_held_lock_are_refused() {
    let lab = Lab::new(noise(FRAME + 1, 12));
    let twin = lab.dir.join("twin");
    fs::hard_link(&lab.source, &twin).unwrap();
    refused_unchanged(&lab, false, "0");
    fs::remove_file(twin).unwrap();
    let lock = fs::File::create(lab.dir.join("state/inplace.lock")).unwrap();
    lock.try_lock().unwrap();
    refused_unchanged(&lab, false, "0");
}

#[test]
fn a_folder_without_the_marker_file_is_refused() {
    let lab = Lab::new(noise(FRAME * 2 + 1, 21));
    let marker = lab.dir.join(MARKER);
    let lock = lab.dir.join("state/inplace.lock");
    let refused = |resume: bool| {
        let before = snapshot(&lab.dir);
        let result = lab.run(resume, None, "0");
        assert!(!result.status.success() && !aborted(&result), "{result:?}");
        let said = String::from_utf8_lossy(&result.stderr);
        assert!(said.contains("not marked as a lab"), "{said}");
        assert_eq!(snapshot(&lab.dir), before);
        assert!(!lock.exists(), "created a lock without a valid marker");
    };
    fs::remove_file(&marker).unwrap();
    refused(false);
    fs::create_dir(&marker).unwrap();
    refused(false);
    refused(true);
    fs::remove_dir(&marker).unwrap();
    if common::dangling_link(&lab.source, &marker) {
        refused(false);
        refused(true);
        fs::remove_file(&marker).unwrap();
    }

    // A resume is held to it as well, and goes on once it is back.
    fs::write(&marker, "").unwrap();
    crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "after-punch:1");
    fs::remove_file(&lock).unwrap();
    fs::remove_file(&marker).unwrap();
    refused(true);
    fs::write(&marker, "").unwrap();
    lab.finish();
}

#[test]
fn the_marker_cannot_be_packed_even_under_another_name() {
    let mut lab = Lab::new(noise(FRAME + 1, 22));
    let marker = lab.dir.join(MARKER);
    fs::write(&marker, &lab.original).unwrap();
    let lock = lab.dir.join("state/inplace.lock");
    // Where there is no short name, give the marker a second name.
    let alias = lab.dir.join("HATCHZ~1");
    if !alias.exists() {
        fs::hard_link(&marker, &alias).unwrap();
    }
    for source in [marker, lab.dir.join(MARKER.to_ascii_uppercase()), alias] {
        lab.source = source;
        for resume in [false, true] {
            refused_unchanged(&lab, resume, "0");
            assert!(!lock.exists(), "created a lock for {:?}", lab.source);
        }
    }

    // Once a run has moved its source to the working name, whatever took
    // the original name is left alone on resume.
    let lab = Lab::new(noise(FRAME + 1, 23));
    crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "before-publish:1");
    fs::hard_link(lab.dir.join(MARKER), &lab.source).unwrap();
    assert_ok(&lab.run(true, None, "0"));
    assert!(lab.source.exists() && lab.dir.join(MARKER).exists());
    assert_eq!(decode(&lab.final_path), lab.original);
}

#[test]
fn open_source_and_lab_gate_are_refused() {
    let lab = Lab::new(noise(FRAME + 1, 15));
    let held = fs::File::open(&lab.source).unwrap();
    refused_unchanged(&lab, false, "0");
    drop(held);
    let run = |source: &Path, configured: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hatchzip"));
        cmd.arg("pack")
            .arg(source)
            .args([
                "--format",
                "zst",
                "--remove-sources",
                "--yes",
                "--keep-free",
                "0",
            ])
            .env_remove("HATCHZIP_INPLACE_LAB")
            .env("HATCHZIP_STATE_DIR", lab.dir.join("state"))
            .env("HATCHZIP_INPLACE_FRAME", FRAME.to_string());
        if configured {
            cmd.env("HATCHZIP_INPLACE_LAB", &lab.dir);
        }
        cmd.output().unwrap()
    };
    let before = snapshot(&lab.dir);
    let result = run(&lab.source, false);
    assert!(!result.status.success() && !aborted(&result));
    assert_eq!(snapshot(&lab.dir), before);
    let other = TempDir::new().unwrap();
    let outside = other.path().join("outside.bin");
    fs::write(&outside, &lab.original).unwrap();
    let result = run(&outside, true);
    assert!(!result.status.success() && !aborted(&result));
    assert_eq!(fs::read(outside).unwrap(), lab.original);
    assert_eq!(snapshot(&lab.dir), before);
}

#[test]
fn stale_checkpoint_does_not_authorize_recovery() {
    let lab = Lab::new(noise(3 * FRAME + 7, 13));
    crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "after-punch:1");
    let old = fs::read(&lab.record).unwrap();
    crash(&lab, true, "HATCHZIP_INPLACE_CRASH", "after-punch:2");
    fs::write(&lab.record, old).unwrap();
    refused_unchanged(&lab, true, "0");
}

#[cfg(unix)]
#[test]
fn symlink_sparse_and_mode() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let lab = Lab::new(noise(FRAME + 1, 14));
    let actual = lab.dir.join("actual");
    fs::rename(&lab.source, &actual).unwrap();
    symlink(&actual, &lab.source).unwrap();
    let result = lab.run(false, None, "0");
    assert!(!result.status.success() && !aborted(&result));
    assert_eq!(fs::read(&actual).unwrap(), lab.original);
    fs::remove_file(&lab.source).unwrap();
    let sparse = fs::File::create(&lab.source).unwrap();
    sparse.set_len((FRAME * 2) as u64).unwrap();
    drop(sparse);
    refused_unchanged(&lab, false, "0");
    fs::remove_file(&lab.source).unwrap();
    fs::rename(&actual, &lab.source).unwrap();
    fs::set_permissions(&lab.source, fs::Permissions::from_mode(0o640)).unwrap();
    assert_ok(&lab.run(false, None, "0"));
    assert_eq!(
        fs::metadata(&lab.final_path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

fn state_checksum(state: &serde_json::Value) -> Vec<u8> {
    fn identity(v: &serde_json::Value) -> String {
        let fields = ["size", "mtime", "ctime", "file", "volume"];
        format!(
            "{{{}}}",
            fields
                .iter()
                .map(|k| format!("\"{k}\":{}", v[*k]))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
    let fields = [
        "version",
        "source",
        "source_id",
        "archive_id",
        "lab_id",
        "size",
        "digest",
        "frame",
        "frames",
        "committed",
        "published",
    ];
    let text = format!(
        "{{{}}}",
        fields
            .iter()
            .map(|k| {
                let value = if k.ends_with("_id") {
                    identity(&state[*k])
                } else {
                    state[*k].to_string()
                };
                format!("\"{k}\":{value}")
            })
            .collect::<Vec<_>>()
            .join(",")
    );
    Sha256::digest(text.as_bytes()).to_vec()
}

#[test]
fn valid_checksum_cannot_authorize_edited_state() {
    for case in [
        "frames-plus",
        "frames-minus",
        "committed",
        "digest",
        "archive-id",
    ] {
        let lab = Lab::new(noise(4 * FRAME + 7, 31));
        crash(&lab, false, "HATCHZIP_INPLACE_CRASH", "after-punch:2");
        let text = fs::read_to_string(&lab.record).unwrap();
        let mut record: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::to_value(state_checksum(&record["state"])).unwrap(),
            record["checksum"],
            "{case}: original checksum"
        );
        let state = &mut record["state"];
        let (old, new) = match case {
            "frames-plus" => (
                format!("\"frames\":{}", state["frames"]),
                format!("\"frames\":{}", state["frames"].as_u64().unwrap() + 1),
            ),
            "frames-minus" => (
                format!("\"frames\":{}", state["frames"]),
                format!("\"frames\":{}", state["frames"].as_u64().unwrap() - 1),
            ),
            "committed" => (
                format!("\"committed\":{}", state["committed"]),
                format!(
                    "\"committed\":{}",
                    state["committed"].as_u64().unwrap() + 4096
                ),
            ),
            "digest" => {
                let old = state["digest"].to_string();
                state["digest"][0] = (state["digest"][0].as_u64().unwrap() ^ 1).into();
                (
                    format!("\"digest\":{old}"),
                    format!("\"digest\":{}", state["digest"]),
                )
            }
            _ => (
                format!("\"archive_id\":{}", state["archive_id"]),
                format!("\"archive_id\":{}", state["source_id"]),
            ),
        };
        let edited = text.replacen(&old, &new, 1);
        assert_ne!(edited, text, "{case}");
        let parsed: serde_json::Value = serde_json::from_str(&edited).unwrap();
        let checksum = serde_json::to_string(&state_checksum(&parsed["state"])).unwrap();
        let old_checksum = record["checksum"].to_string();
        let edited = edited.replacen(
            &format!("\"checksum\":{old_checksum}"),
            &format!("\"checksum\":{checksum}"),
            1,
        );
        fs::write(&lab.record, edited).unwrap();
        println!("case {case}");
        refused_unchanged(&lab, true, "0");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn xattr_is_refused() {
    use std::ffi::{CString, c_char};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn setxattr(
            path: *const c_char,
            name: *const c_char,
            value: *const u8,
            size: usize,
            flags: i32,
        ) -> i32;
        fn getxattr(path: *const c_char, name: *const c_char, value: *mut u8, size: usize)
        -> isize;
    }
    let lab = Lab::new(noise(FRAME + 1, 32));
    let path = CString::new(lab.source.as_os_str().as_bytes()).unwrap();
    let name = CString::new("user.hatchzip_test").unwrap();
    let result = unsafe { setxattr(path.as_ptr(), name.as_ptr(), b"metadata".as_ptr(), 8, 0) };
    if result != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Unsupported {
            eprintln!("xattr unsupported: {err}");
            return;
        }
        panic!("setxattr: {err}");
    }
    refused_unchanged(&lab, false, "0");
    let mut value = [0u8; 8];
    let len = unsafe {
        getxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr(),
            value.len(),
        )
    };
    assert_eq!(len, 8, "xattr length");
    assert_eq!(&value, b"metadata", "xattr value");
}

#[cfg(windows)]
#[test]
fn alternate_stream_is_refused() {
    let lab = Lab::new(noise(FRAME + 1, 33));
    let stream = format!("{}:hatchzip_test", lab.source.display());
    fs::write(&stream, b"metadata").unwrap();
    refused_unchanged(&lab, false, "0");
    assert_eq!(fs::read(stream).unwrap(), b"metadata");
}

fn wait_for_frames(lab: &Lab, child: &mut Child, target: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(bytes) = fs::read(&lab.record)
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && value["state"]["frames"].as_u64().unwrap_or(0) >= target
        {
            return true;
        }
        if let Some(status) = child.try_wait().unwrap() {
            assert!(
                status.success(),
                "process failed before frame {target}: {status}"
            );
            return false;
        }
        assert!(Instant::now() < deadline, "timed out at frame {target}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn simultaneous_processes_refuse_second() {
    let lab = Lab::new(noise(96 * FRAME, 34));
    let mut first = lab
        .command(false, None, "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        wait_for_frames(&lab, &mut first, 1),
        "first process finished too early"
    );
    let second = lab.run(true, None, "0");
    assert!(
        !second.status.success() && !aborted(&second),
        "second process: {second:?}"
    );
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("another lab run holds the lock"),
        "{second:?}"
    );
    assert!(first.wait().unwrap().success());
    assert_eq!(decode(&lab.final_path), lab.original);
}

#[test]
fn three_external_kills_resume() {
    for size in [24, 48, 96] {
        let lab = Lab::new(noise(size * FRAME, 35));
        let mut completed_early = false;
        for target in [2, 4, 6] {
            let mut child = lab
                .command(target != 2, None, "0")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            if !wait_for_frames(&lab, &mut child, target) {
                completed_early = true;
                break;
            }
            if child.kill().is_err() {
                let status = child.wait().unwrap();
                assert!(status.success(), "process failed before kill: {status}");
                completed_early = true;
                break;
            }
            if child.wait().unwrap().success() {
                completed_early = true;
                break;
            }
            lab.invariant();
        }
        if completed_early {
            eprintln!("process finished before kill with {size} MiB; retrying larger");
            continue;
        }
        lab.finish();
        return;
    }
    panic!("process finished before three kills even with the largest fixture");
}
