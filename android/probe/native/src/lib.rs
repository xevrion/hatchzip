//! HatchZip storage probe: measures what Android storage lets an in-place
//! extractor do, before any of `hatchzip-core` is ported. A throwaway
//! measuring tool, not the app and not part of any release.
//!
//! It prints one JSON object per line and per check. The same code runs as
//! the `hatchzip-probe` command over `adb shell`, and inside the probe app
//! through [`Java_dev_hatchzip_probe_Native_run`].

mod compare;
mod dircheck;
mod fdcheck;
mod flushbench;
pub mod json;
mod platform;
mod sys;

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};

use json::Line;

const USAGE: &str = "\
hatchzip-probe: measures what a storage location lets an in-place extractor do.

  hatchzip-probe run --dir FOLDER [--label NAME] [--large-mb N] [--small-files N]
                     [--small-size BYTES] [--no-bench] [--out FILE]
      Folder and file checks in FOLDER (created if missing, one level). All
      work happens in a run-... folder inside it that is removed at the end.
      A small identity.marker file stays, for comparing with a later run.

  hatchzip-probe fd --fd N [--label NAME] [--write-probe | --destructive]
                    [--large-mb N] [--out FILE]
      Checks on an open descriptor. Looks only, unless told otherwise:
      --write-probe also truncates the file to the length it already has;
      --destructive overwrites it, shrinks it, punches it and leaves it empty.

  hatchzip-probe flush-bench --dir FOLDER [--label NAME] [--threads N]
                     [--wide N] [--small-files N] [--small-size BYTES]
                     [--large-files N] [--large-size BYTES]
                     [--one-size BYTES] [--out FILE]
      Times ways to flush many files: a flush per file, flushes deferred to
      the end, deferred flushes on N threads, N threads each flushing per
      file (and --wide threads doing the same), and one syncfs at the end.
      Then one file of --one-size bytes written by one thread and by N
      threads at their own offsets, flushed once (0 leaves it out).
      Defaults: 2000 files of 100 bytes and 200 of 1 MiB, 4 threads, 8
      wide, one file of 64 MiB. Works in a run-... folder it removes.

  hatchzip-probe compare BEFORE AFTER
      Compares two result files, for example from before and after a reboot.

  hatchzip-probe clean --dir FOLDER [--keep-marker]
      Removes the marker, leftover run folders and FOLDER itself if empty.
      With --keep-marker only the leftover run folders are removed.

Defaults: --large-mb 64, --small-files 2000, --small-size 4096.
Every result is one JSON object on its own line.
";

/// Where result lines go: the caller's stream, and a file when `--out` asks.
pub struct Ctx<'a> {
    label: String,
    out: &'a mut dyn Write,
    copy: Option<File>,
}

impl Ctx<'_> {
    pub fn line(&self, suite: &str, check: &str) -> Line {
        Line::new(&self.label, suite, check)
    }

    /// Written and flushed at once, so a run that is killed halfway still
    /// leaves what it found. A reader that went away is not our problem.
    pub fn emit(&mut self, line: Line) {
        let mut text = line.finish();
        text.push('\n');
        let _ = self.out.write_all(text.as_bytes());
        let _ = self.out.flush();
        if let Some(copy) = &mut self.copy {
            let _ = copy.write_all(text.as_bytes());
        }
    }
}

#[derive(Default)]
struct Args {
    dir: Option<PathBuf>,
    fd: Option<i32>,
    label: Option<String>,
    large_mb: Option<u64>,
    small_files: Option<u64>,
    small_size: Option<usize>,
    large_files: Option<u64>,
    large_size: Option<usize>,
    threads: Option<usize>,
    wide: Option<usize>,
    one_size: Option<u64>,
    out: Option<PathBuf>,
    no_bench: bool,
    keep_marker: bool,
    write_probe: bool,
    destructive: bool,
    rest: Vec<String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        fn number<T: std::str::FromStr>(flag: &str, text: String) -> Result<T, String> {
            text.parse()
                .map_err(|_| format!("{flag} needs a number, got {text:?}"))
        }
        match arg.as_str() {
            "--dir" => parsed.dir = Some(PathBuf::from(value()?)),
            "--fd" => parsed.fd = Some(number(arg, value()?)?),
            "--label" => parsed.label = Some(value()?),
            "--large-mb" => parsed.large_mb = Some(number(arg, value()?)?),
            "--small-files" => parsed.small_files = Some(number(arg, value()?)?),
            "--small-size" => parsed.small_size = Some(number(arg, value()?)?),
            "--large-files" => parsed.large_files = Some(number(arg, value()?)?),
            "--large-size" => parsed.large_size = Some(number(arg, value()?)?),
            "--threads" => parsed.threads = Some(number(arg, value()?)?),
            "--wide" => parsed.wide = Some(number(arg, value()?)?),
            "--one-size" => parsed.one_size = Some(number(arg, value()?)?),
            "--out" => parsed.out = Some(PathBuf::from(value()?)),
            "--no-bench" => parsed.no_bench = true,
            "--keep-marker" => parsed.keep_marker = true,
            "--write-probe" => parsed.write_probe = true,
            "--destructive" => parsed.destructive = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            _ => parsed.rest.push(arg.clone()),
        }
    }
    Ok(parsed)
}

/// Runs one command line and returns the exit code: 0 when the probe ran
/// (whatever the checks found), 2 when it was called wrongly.
pub fn run_cli(args: &[String], out: &mut dyn Write) -> i32 {
    match dispatch(args, out) {
        Ok(()) => 0,
        Err(message) => {
            let line = Line::new("", "probe", "usage").wrong(&message);
            let _ = writeln!(out, "{}", line.finish());
            2
        }
    }
}

fn dispatch(args: &[String], out: &mut dyn Write) -> Result<(), String> {
    let Some((command, rest)) = args.split_first() else {
        let _ = out.write_all(USAGE.as_bytes());
        return Err("no command given".into());
    };
    let args = parse(rest)?;
    match command.as_str() {
        "run" => {
            let dir = args.dir.clone().ok_or("run needs --dir FOLDER")?;
            let opts = dircheck::Opts {
                large_bytes: large_bytes(&args)?,
                small_files: within(
                    "--small-files",
                    args.small_files.unwrap_or(2000),
                    0,
                    200_000,
                )?,
                small_size: within("--small-size", args.small_size.unwrap_or(4096), 1, 1 << 20)?,
                bench: !args.no_bench,
            };
            let mut ctx = context(&args, "path", out)?;
            process(&mut ctx);
            dircheck::run(&mut ctx, &dir, &opts);
        }
        "flush-bench" => {
            let dir = args.dir.clone().ok_or("flush-bench needs --dir FOLDER")?;
            let opts = flushbench::Opts {
                small_files: within(
                    "--small-files",
                    args.small_files.unwrap_or(2000),
                    0,
                    200_000,
                )?,
                small_size: within("--small-size", args.small_size.unwrap_or(100), 1, 1 << 20)?,
                large_files: within("--large-files", args.large_files.unwrap_or(200), 0, 10_000)?,
                large_size: within(
                    "--large-size",
                    args.large_size.unwrap_or(1 << 20),
                    1,
                    64 << 20,
                )?,
                threads: within("--threads", args.threads.unwrap_or(4), 1, 64)?,
                wide: within("--wide", args.wide.unwrap_or(8), 1, 64)?,
                one_size: within("--one-size", args.one_size.unwrap_or(64 << 20), 0, 1 << 30)?,
            };
            let mut ctx = context(&args, "path", out)?;
            process(&mut ctx);
            flushbench::run(&mut ctx, &dir, &opts);
        }
        "fd" => {
            let fd = args.fd.filter(|fd| *fd >= 0).ok_or("fd needs --fd N")?;
            let mode = match (args.destructive, args.write_probe) {
                (true, _) => fdcheck::Mode::Destructive,
                (false, true) => fdcheck::Mode::WriteProbe,
                (false, false) => fdcheck::Mode::Identity,
            };
            let opts = fdcheck::Opts {
                bytes: large_bytes(&args)?,
                mode,
                persistent: true,
            };
            let mut ctx = context(&args, "fd", out)?;
            process(&mut ctx);
            // SAFETY: the caller says this descriptor is open. It stays the
            // caller's: `ManuallyDrop` keeps it from being closed here.
            let file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
            fdcheck::run(&mut ctx, "fd", &file, &opts);
        }
        "compare" => {
            let [before, after] = args.rest.as_slice() else {
                return Err("compare needs two files: BEFORE AFTER".into());
            };
            compare::run(out, Path::new(before), Path::new(after))
                .map_err(|err| format!("could not compare: {err}"))?;
        }
        "clean" => {
            let dir = args.dir.clone().ok_or("clean needs --dir FOLDER")?;
            let mut ctx = context(&args, "path", out)?;
            dircheck::clean(&mut ctx, &dir, args.keep_marker);
        }
        "help" | "--help" | "-h" => {
            let _ = out.write_all(USAGE.as_bytes());
        }
        other => return Err(format!("unknown command {other:?}; try help")),
    }
    Ok(())
}

fn within<T: PartialOrd + std::fmt::Display>(
    flag: &str,
    value: T,
    min: T,
    max: T,
) -> Result<T, String> {
    if value < min || value > max {
        return Err(format!("{flag} must be between {min} and {max}"));
    }
    Ok(value)
}

fn large_bytes(args: &Args) -> Result<u64, String> {
    Ok(within("--large-mb", args.large_mb.unwrap_or(64), 1, 4096)? << 20)
}

fn context<'a>(args: &Args, label: &str, out: &'a mut dyn Write) -> Result<Ctx<'a>, String> {
    let copy = match &args.out {
        Some(path) => Some(
            OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
                .map_err(|err| format!("could not open {}: {err}", path.display()))?,
        ),
        None => None,
    };
    Ok(Ctx {
        label: args.label.clone().unwrap_or_else(|| label.to_owned()),
        out,
        copy,
    })
}

/// Who is asking: the same path gives different answers to the shell user
/// and to an app.
fn process(ctx: &mut Ctx) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let line = ctx
        .line("env", "process")
        .ok()
        .str("probe", env!("CARGO_PKG_VERSION"))
        .str("os", std::env::consts::OS)
        .str("arch", std::env::consts::ARCH)
        .str("kernel", &sys::kernel_release())
        .num("page_size", sys::page_size())
        .num("uid", sys::uid())
        .num("pid", u64::from(std::process::id()))
        .num("unix_time", now);
    let line = match platform::boot_id() {
        Some(id) => line.str("boot_id", &id),
        None => line,
    };
    ctx.emit(line);
}

/// The probe app's way in: `Native.run(int argsFd, int outFd)`.
///
/// The arguments of one command line are read from `args_fd`, one per line,
/// and the result lines are written to `out_fd`. Passing two descriptors and
/// no objects means nothing here touches the JNI environment, so the app
/// needs no JNI crate and the library is the command with a different door.
/// Both descriptors stay the caller's to close.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_hatchzip_probe_Native_run(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    args_fd: i32,
    out_fd: i32,
) -> i32 {
    // A panic must not unwind into the Java runtime.
    std::panic::catch_unwind(|| {
        // SAFETY: the app passes two descriptors it holds open for the whole
        // call; `ManuallyDrop` leaves closing them to it.
        let (mut input, mut output) = unsafe {
            (
                ManuallyDrop::new(File::from_raw_fd(args_fd)),
                ManuallyDrop::new(File::from_raw_fd(out_fd)),
            )
        };
        let mut text = String::new();
        if input.read_to_string(&mut text).is_err() {
            return 2;
        }
        let args: Vec<String> = text
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        run_cli(&args, &mut *output)
    })
    .unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A folder of our own under the system's temporary folder, removed when
    /// the test ends.
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("hatchzip-probe-test-{}-{n}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Temp(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cli(args: &[&str]) -> (i32, Vec<BTreeMap<String, String>>) {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let mut out = Vec::new();
        let code = run_cli(&args, &mut out);
        let text = String::from_utf8(out).unwrap();
        let rows = text
            .lines()
            .map(|line| json::parse(line).unwrap_or_else(|| panic!("not a result line: {line}")))
            .collect();
        (code, rows)
    }

    fn find<'a>(
        rows: &'a [BTreeMap<String, String>],
        suite: &str,
        check: &str,
    ) -> &'a BTreeMap<String, String> {
        rows.iter()
            .find(|row| row["suite"] == suite && row["check"] == check)
            .unwrap_or_else(|| panic!("no {suite}.{check} line"))
    }

    #[test]
    fn a_run_reports_every_check_and_cleans_up() {
        let temp = Temp::new();
        let dir = temp.0.join("scratch");
        let dir_text = dir.to_str().unwrap();
        let (code, rows) = cli(&[
            "run",
            "--dir",
            dir_text,
            "--label",
            "test",
            "--large-mb",
            "2",
            "--small-files",
            "20",
        ]);
        assert_eq!(code, 0);
        assert!(
            rows.iter()
                .all(|row| row["v"] == "1" && row["label"] == "test")
        );

        for check in [
            "scratch_folder",
            "folder_stat",
            "statvfs",
            "marker",
            "create_file",
            "fsync_file",
            "rename",
            "rename_replace",
            "rename_folder",
            "rename_into_folder",
            "fsync_folder",
            "delete_file",
            "rmdir",
            "cleanup",
        ] {
            assert_eq!(find(&rows, "dir", check)["ok"], "true", "dir.{check}");
        }
        for check in [
            "fstat",
            "fs",
            "open_flags",
            "pread",
            "ftruncate_same",
            "large_write",
            "ftruncate_shrink",
            "read_verify",
            "fsync",
            "pread_past_end",
            "flock",
            "ftruncate_zero",
            "fstat_end",
        ] {
            assert_eq!(find(&rows, "fd", check)["ok"], "true", "fd.{check}");
        }
        // These depend on the system and the filesystem; they must be there.
        for check in [
            "punch_hole",
            "proc_fd_reopen_read",
            "proc_fd_reopen_write",
            "flock_conflict",
        ] {
            find(&rows, "fd", check);
        }
        for check in [
            "hard_link",
            "symlink",
            "chmod",
            "set_mtime",
            "name_case",
            "name_colon",
        ] {
            find(&rows, "dir", check);
        }
        assert_eq!(
            find(&rows, "fd", "large_write")["bytes"],
            (3u64 << 20).to_string()
        );
        assert_eq!(
            find(&rows, "fd", "ftruncate_shrink")["size_after"],
            (2u64 << 20).to_string()
        );
        assert_eq!(find(&rows, "fd", "ftruncate_zero")["size_after"], "0");
        assert_eq!(find(&rows, "fd", "open_flags")["access"], "rw");
        assert_eq!(find(&rows, "bench", "small_files_fsync")["files"], "20");
        assert_eq!(find(&rows, "bench", "small_files_no_fsync")["ok"], "true");
        if platform::CAN_PUNCH {
            assert!(!find(&rows, "fd", "punch_hole").contains_key("skipped"));
        }

        // Only the marker is left.
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [dircheck::MARKER]);
    }

    #[test]
    fn two_runs_compare_as_the_same_folder() {
        let temp = Temp::new();
        let dir = temp.0.join("scratch");
        let (first, second) = (temp.0.join("1.jsonl"), temp.0.join("2.jsonl"));
        for out in [&first, &second] {
            let (code, _) = cli(&[
                "run",
                "--dir",
                dir.to_str().unwrap(),
                "--large-mb",
                "1",
                "--no-bench",
                "--out",
                out.to_str().unwrap(),
            ]);
            assert_eq!(code, 0);
        }
        let (code, rows) = cli(&["compare", first.to_str().unwrap(), second.to_str().unwrap()]);
        assert_eq!(code, 0);
        let marker = rows
            .iter()
            .find(|row| {
                row["check"] == "dir.marker" && row.get("field").is_some_and(|f| f == "st_ino")
            })
            .expect("the marker's inode is compared");
        assert_eq!(marker["same"], "true");
        assert_eq!(marker["before"], marker["after"]);
        // The scratch file is new each run, so its inode is not compared.
        assert!(!rows.iter().any(|row| {
            row["check"] == "fd.fstat" && row.get("field").is_some_and(|f| f == "st_ino")
        }));
        // The marker existed the second time, and that is the one change.
        let summary = find(&rows, "compare", "summary");
        assert_eq!(summary["checks_before"], summary["checks_after"]);

        // A run folder a killed run left behind is swept; the marker stays
        // until the whole folder is cleaned.
        let left = dir.join(format!("{}killed", dircheck::RUN_PREFIX));
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join("trailing.dot."), b"x").unwrap();
        let (code, rows) = cli(&["clean", "--dir", dir.to_str().unwrap(), "--keep-marker"]);
        assert_eq!(code, 0);
        assert_eq!(find(&rows, "dir", "clean")["removed"], "1");
        assert!(!left.exists());
        assert!(dir.join(dircheck::MARKER).exists());

        let (code, rows) = cli(&["clean", "--dir", dir.to_str().unwrap()]);
        assert_eq!(code, 0);
        assert_eq!(find(&rows, "dir", "clean")["ok"], "true");
        assert!(!dir.exists());
    }

    #[test]
    fn the_flush_bench_times_every_mode_and_cleans_up() {
        let temp = Temp::new();
        let dir = temp.0.join("scratch");
        let (code, rows) = cli(&[
            "flush-bench",
            "--dir",
            dir.to_str().unwrap(),
            "--label",
            "test",
            "--small-files",
            "30",
            "--large-files",
            "3",
            "--large-size",
            "65536",
            "--threads",
            "3",
            "--wide",
            "5",
            "--one-size",
            "2500000",
        ]);
        assert_eq!(code, 0);
        let summary = find(&rows, "flush", "summary");
        assert_eq!(summary["wide"], "5");
        for (load, files, size) in [("small", "30", "100"), ("large", "3", "65536")] {
            assert_eq!(summary[&format!("{load}_files")], files);
            for mode in flushbench::MODES {
                let row = find(&rows, "flush", &format!("{load}_{mode}"));
                assert_eq!(row["ok"], "true", "{load}_{mode}");
                assert_eq!(row["files"], files);
                assert_eq!(row["file_size"], size);
                assert_eq!(row["delete_ok"], "true");
                let threads = match mode {
                    "parallel_each_wide" => "5",
                    _ if mode.starts_with("parallel") => "3",
                    _ => "1",
                };
                assert_eq!(row["threads"], threads, "{load}_{mode}");
                let rate: f64 = row["files_per_s"].parse().unwrap();
                assert!(rate > 0.0, "{load}_{mode}");
                assert_eq!(summary[&format!("{load}_{mode}")], row["files_per_s"]);
            }
        }
        // One file of 2.5 MB: three chunks, the last one short.
        assert_eq!(summary["one_size"], "2500000");
        for (mode, threads) in [("one_serial", "1"), ("one_parallel", "3")] {
            let row = find(&rows, "flush", mode);
            assert_eq!(row["ok"], "true", "{mode}");
            assert_eq!(row["threads"], threads, "{mode}");
            assert_eq!(row["file_size"], "2500000");
            assert_eq!(row["delete_ok"], "true");
            let rate: f64 = row["mb_per_s"].parse().unwrap();
            assert!(rate > 0.0, "{mode}");
            assert_eq!(summary[&format!("{mode}_mb_per_s")], row["mb_per_s"]);
        }
        // syncfs is only tried in the mode that relies on it.
        assert!(find(&rows, "flush", "small_end").contains_key("syncfs_ok"));
        assert!(!find(&rows, "flush", "small_deferred").contains_key("syncfs_ok"));
        let syncfs = platform::syncfs(&File::open(&temp.0).unwrap()).is_ok();
        assert_eq!(
            find(&rows, "flush", "small_end")["syncfs_ok"],
            syncfs.to_string()
        );
        assert_eq!(find(&rows, "flush", "cleanup")["ok"], "true");
        // The folder it was given stays, empty.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        let (code, _) = cli(&[
            "flush-bench",
            "--dir",
            dir.to_str().unwrap(),
            "--threads",
            "0",
        ]);
        assert_eq!(code, 2);
    }

    #[test]
    fn a_descriptor_is_only_looked_at_unless_told_otherwise() {
        let temp = Temp::new();
        let path = temp.0.join("document.bin");
        std::fs::write(&path, b"keep me").unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let fd = file.as_raw_fd().to_string();

        let (code, rows) = cli(&["fd", "--fd", &fd, "--label", "saf"]);
        assert_eq!(code, 0);
        assert_eq!(find(&rows, "fd", "fstat")["st_size"], "7");
        assert_eq!(find(&rows, "fd", "fstat")["persistent"], "true");
        assert!(!rows.iter().any(|row| row["check"] == "ftruncate_same"));
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");

        let (_, rows) = cli(&["fd", "--fd", &fd, "--write-probe"]);
        assert_eq!(find(&rows, "fd", "ftruncate_same")["ok"], "true");
        assert!(!rows.iter().any(|row| row["check"] == "large_write"));
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");

        let (_, rows) = cli(&["fd", "--fd", &fd, "--destructive", "--large-mb", "1"]);
        assert_eq!(find(&rows, "fd", "ftruncate_zero")["ok"], "true");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        // The descriptor is still ours and still open.
        file.sync_all().unwrap();
    }

    #[test]
    fn wrong_calls_are_refused_before_anything_runs() {
        for args in [
            &[][..],
            &["run"],
            &["run", "--dir"],
            &["run", "--dir", "/nonexistent/x", "--large-mb", "0"],
            &["run", "--dir", "/nonexistent/x", "--large-mb", "many"],
            &["run", "--dir", "/nonexistent/x", "--surprise"],
            &["fd"],
            &["fd", "--fd", "-1"],
            &["compare", "one"],
            &["clean"],
            &["explode"],
        ] {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let mut out = Vec::new();
            assert_eq!(run_cli(&args, &mut out), 2, "{args:?}");
            let text = String::from_utf8(out).unwrap();
            let last = json::parse(text.lines().last().unwrap()).unwrap();
            assert_eq!(last["check"], "usage");
            assert_eq!(last["ok"], "false");
        }
        assert!(!Path::new("/nonexistent/x").exists());
    }

    #[test]
    fn the_app_entry_point_reads_arguments_and_writes_lines() {
        let temp = Temp::new();
        let args_path = temp.0.join("args");
        let out_path = temp.0.join("out");
        let scratch = temp.0.join("scratch");
        std::fs::write(
            &args_path,
            format!(
                "run\n--dir\n{}\n--label\napp\n--large-mb\n1\n--no-bench\n",
                scratch.display()
            ),
        )
        .unwrap();
        let args = File::open(&args_path).unwrap();
        let out = File::create(&out_path).unwrap();
        let code = Java_dev_hatchzip_probe_Native_run(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            args.as_raw_fd(),
            out.as_raw_fd(),
        );
        assert_eq!(code, 0);
        // Both descriptors are still open afterwards.
        args.metadata().unwrap();
        out.sync_all().unwrap();
        let text = std::fs::read_to_string(&out_path).unwrap();
        let rows: Vec<_> = text
            .lines()
            .map(|line| json::parse(line).unwrap())
            .collect();
        assert_eq!(find(&rows, "dir", "cleanup")["label"], "app");
    }
}
