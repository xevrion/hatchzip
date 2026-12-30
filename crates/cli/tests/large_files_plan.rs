//! A run given exactly the space its plan asks for finishes (#715). APFS
//! keeps blocks past the data of large files written several at a time, up
//! to 14.25 MiB a file, for as long as the run lasts, and the plan once left
//! them out: on this test's disk image, with 1 MiB to spare over the plan
//! and without the allowance, 7 of 8 runs stopped short of the last file,
//! by 29 to 74 MB. The plan's own files beside the archive (journal, saved
//! index) were left out too, which stopped every run by 8.1 KB, and a
//! `.tar.gz` kept whole by 46.1 KB: each of its resume points holds the last
//! 32 KiB of output, as 64 KiB of hex, in the journal. On a slow disk APFS
//! keeps such blocks past smaller files too, 12 to 13 MiB past one of 100 MiB,
//! and the run gives those back. Only macOS makes the disk image; elsewhere
//! the tests have nothing to run on.

mod common;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;

const FILES: usize = 8;
const FILE_SIZE: usize = 256 << 20;

/// 16 KiB of noise repeated, which deflate shrinks to almost nothing, so
/// the archive frees little and the files must share the disk at once.
fn block() -> Vec<u8> {
    noise(16 << 10, 715)
}

/// The ZIP is written as it goes, so the test never holds a file in memory.
fn big_zip(path: &Path) {
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    let block = block();
    let mut w = ZipWriter::new(File::create(path).unwrap());
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .large_file(true);
    for i in 0..FILES {
        w.start_file(format!("big/f{i}.bin"), opts).unwrap();
        for _ in 0..FILE_SIZE / block.len() {
            w.write_all(&block).unwrap();
        }
    }
    w.finish().unwrap();
}

/// `hdiutil` on the CI runners now and then fails a call that works a
/// moment later, as `crates/core/tests/dmg.rs` found.
fn hdiutil(args: &[&str]) {
    let mut stderr = String::new();
    for attempt in 1..=4 {
        let out = Command::new("hdiutil").args(args).output().unwrap();
        if out.status.success() {
            return;
        }
        stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
    }
    panic!("hdiutil {args:?} failed 4 times: {stderr}");
}

/// A fresh APFS volume, detached when dropped.
struct Volume {
    mount: PathBuf,
}

impl Volume {
    fn new(dir: &Path) -> Self {
        let image = dir.join("disk.sparseimage");
        let mount = dir.join("mnt");
        fs::create_dir(&mount).unwrap();
        hdiutil(&[
            "create",
            "-size",
            "3g",
            "-type",
            "SPARSE",
            "-fs",
            "APFS",
            "-volname",
            "hz715",
            image.to_str().unwrap(),
        ]);
        hdiutil(&[
            "attach",
            "-nobrowse",
            "-mountpoint",
            mount.to_str().unwrap(),
            image.to_str().unwrap(),
        ]);
        File::create(mount.join(".metadata_never_index")).unwrap();
        Self { mount }
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force", self.mount.to_str().unwrap()])
            .output();
    }
}

fn needed_bytes(archive: &Path) -> u64 {
    // `check` exits with an error when the plan does not fit beside its
    // default reserve, which a 3 GB disk can't; the plan is there either way.
    let out = hatchzip(&["check", "--json", archive.to_str().unwrap()], &[]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    json["archives"][0]["space_plan"]["needed_bytes"]
        .as_u64()
        .unwrap()
}

#[test]
fn large_files_finish_on_exactly_the_planned_space() {
    if std::env::consts::OS != "macos" {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("big.zip");
    big_zip(&source);
    let volume = Volume::new(tmp.path());
    let archive = volume.mount.join("big.zip");
    fs::copy(&source, &archive).unwrap();
    fs::remove_file(&source).unwrap();

    let needed = needed_bytes(&archive);
    let free = fs4::available_space(&volume.mount).unwrap();
    let keep_free = free - needed;
    let out = volume.mount.join("out");
    let run = hatchzip(
        &[
            "extract",
            "-y",
            "-q",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            &keep_free.to_string(),
        ],
        &[],
    );
    assert_ok(&run);
    assert_consumed(&archive);

    let block = block();
    let mut got = vec![0; block.len()];
    for i in 0..FILES {
        let path = out.join(format!("big/f{i}.bin"));
        assert_eq!(fs::metadata(&path).unwrap().len(), FILE_SIZE as u64);
        let mut f = File::open(&path).unwrap();
        for _ in 0..FILE_SIZE / block.len() {
            f.read_exact(&mut got).unwrap();
            assert!(got == block, "{} differs", path.display());
        }
    }
}

/// Bytes that do not compress, made as they are read, so neither the
/// archive nor the check holds a file in memory.
struct Noise {
    x: u64,
    left: u64,
}

impl Noise {
    fn new(seed: u64, len: u64) -> Self {
        Self {
            x: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            left: len,
        }
    }
}

impl Read for Noise {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.left as usize);
        for b in &mut buf[..n] {
            self.x ^= self.x << 13;
            self.x ^= self.x >> 7;
            self.x ^= self.x << 17;
            *b = self.x as u8;
        }
        self.left -= n as u64;
        Ok(n)
    }
}

const GZ_FILES: u64 = 3;
const GZ_SIZE: u64 = 100 << 20;

/// A `.tar.gz` kept whole is written with resume points, each of which
/// puts the last 32 KiB of output in the journal; the plan counts the
/// journal with room for one, and the run finishes on exactly the planned
/// space. It does on a slow disk as well: there the files' data reaches the
/// disk while they grow, and APFS takes blocks ahead of each. Before the run
/// gave those back it stopped at the resume point, 11.2 or 25.2 MB short,
/// whenever the runner's disk was busy enough. The second round is slow on
/// purpose, so it does not take a busy runner to show that.
#[test]
fn a_kept_tar_gz_finishes_on_exactly_the_planned_space() {
    if std::env::consts::OS != "macos" {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // Made by macOS's own `tar` and `gzip -1`, as a person would: the
    // Rust encoders here write points the journal holds less of.
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("t")).unwrap();
    for i in 0..GZ_FILES {
        let mut f = File::create(src.join(format!("t/f{i}.bin"))).unwrap();
        std::io::copy(&mut Noise::new(i + 1, GZ_SIZE), &mut f).unwrap();
    }
    let source = tmp.path().join("t.tar.gz");
    let made = Command::new("sh")
        .arg("-c")
        .arg("tar -C \"$1\" -cf - t | gzip -1 > \"$2\"")
        .args(["sh", src.to_str().unwrap(), source.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(made.success());
    fs::remove_dir_all(&src).unwrap();
    finishes_on_the_planned_space(&source, &[]);
    finishes_on_the_planned_space(&source, &[("HATCHZIP_SLOW_DISK", "10")]);
}

/// Extracts a copy of `source` on a volume of its own, with `env` and
/// exactly the space planned, and checks every byte.
fn finishes_on_the_planned_space(source: &Path, env: &[(&str, &str)]) {
    let tmp = tempfile::tempdir().unwrap();
    let volume = Volume::new(tmp.path());
    let archive = volume.mount.join("t.tar.gz");
    fs::copy(source, &archive).unwrap();

    let out = hatchzip(
        &[
            "check",
            "--json",
            "--keep-archive",
            archive.to_str().unwrap(),
        ],
        &[],
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let needed = json["archives"][0]["space_plan"]["needed_bytes"]
        .as_u64()
        .unwrap();
    let free = fs4::available_space(&volume.mount).unwrap();
    let out = volume.mount.join("out");
    let run = hatchzip(
        &[
            "extract",
            "-y",
            "-q",
            "--keep-archive",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--keep-free",
            &(free - needed).to_string(),
        ],
        env,
    );
    assert_ok(&run);
    assert!(archive.exists(), "the archive was kept");

    let (mut got, mut want) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    for i in 0..GZ_FILES {
        let path = out.join(format!("t/f{i}.bin"));
        assert_eq!(fs::metadata(&path).unwrap().len(), GZ_SIZE);
        let (mut f, mut noise) = (File::open(&path).unwrap(), Noise::new(i + 1, GZ_SIZE));
        for _ in 0..GZ_SIZE / got.len() as u64 {
            f.read_exact(&mut got).unwrap();
            noise.read_exact(&mut want).unwrap();
            assert!(got == want, "{} differs", path.display());
        }
    }
}
