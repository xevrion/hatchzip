//! The checks on a folder: what an extractor does where the output goes. It
//! creates files and folders, renames them, flushes them, links them and
//! deletes them. Everything happens in a `run-...` folder made for this run
//! and removed at the end; the one thing left behind is a small marker file,
//! so a later run (after a reboot) can see whether its identity changed.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::fdcheck::{self, CHUNK};
use crate::{Ctx, platform, sys};

const SUITE: &str = "dir";
const BENCH: &str = "bench";
pub const MARKER: &str = "identity.marker";
pub const RUN_PREFIX: &str = "run-";

pub struct Opts {
    pub large_bytes: u64,
    pub small_files: u64,
    pub small_size: usize,
    pub bench: bool,
}

pub fn run(ctx: &mut Ctx, dir: &Path, opts: &Opts) {
    let made = match fs::create_dir(dir) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => false,
        Err(err) => {
            ctx.emit(
                ctx.line(SUITE, "scratch_folder")
                    .fail(&err)
                    .str("path", &text(dir)),
            );
            return;
        }
    };
    ctx.emit(
        ctx.line(SUITE, "scratch_folder")
            .ok()
            .str("path", &text(dir))
            .flag("created", made),
    );

    identity(ctx, dir);
    marker(ctx, dir);

    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let work = dir.join(format!("{RUN_PREFIX}{}-{stamp}", std::process::id()));
    let result = fs::create_dir(&work);
    ctx.emit(ctx.line(SUITE, "mkdir").outcome(&result));
    if result.is_err() {
        return;
    }

    files(ctx, &work);
    names(ctx, &work);

    // A phone that is nearly full gets the small version, not a full disk.
    let (large_bytes, bench) = guard(ctx, &work, opts);
    scratch_file(ctx, &work, large_bytes);
    if bench {
        small_files(ctx, &work, opts, "small_files_fsync", true);
        small_files(ctx, &work, opts, "small_files_no_fsync", false);
    } else {
        for check in ["small_files_fsync", "small_files_no_fsync"] {
            ctx.emit(
                ctx.line(BENCH, check)
                    .skipped("not asked for, or too little space"),
            );
        }
    }

    let result = remove_run(&work);
    let line = ctx.line(SUITE, "cleanup");
    let line = match &result {
        Ok(()) if work.exists() => line.wrong("the run folder is still there"),
        other => line.outcome(other),
    };
    ctx.emit(line);
}

/// Removes what `run` leaves: the marker, run folders a killed run could not
/// remove, and the scratch folder itself when nothing else is in it.
///
/// With `keep_marker` only the run folders go. That is the sweep the shell
/// user does after the app ran in a shared folder, where the app can be left
/// with a file it created and can no longer see.
pub fn clean(ctx: &mut Ctx, dir: &Path, keep_marker: bool) {
    let mut removed = 0u64;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let ours = (name == MARKER && !keep_marker) || name.starts_with(RUN_PREFIX);
            if !ours {
                continue;
            }
            let path = entry.path();
            let gone = if path.is_dir() {
                remove_run(&path)
            } else {
                fs::remove_file(&path)
            };
            removed += u64::from(gone.is_ok());
        }
    }
    let result = if keep_marker {
        Ok(())
    } else {
        match fs::remove_dir(dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    };
    ctx.emit(
        ctx.line(SUITE, "clean")
            .outcome(&result)
            .str("path", &text(dir))
            .num("removed", removed),
    );
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Which device, inode and filesystem the scratch folder is, as seen by this
/// process. The folder stays between runs, so all of it is comparable.
fn identity(ctx: &mut Ctx, dir: &Path) {
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    match File::open(dir) {
        Ok(handle) => {
            fdcheck::stat(ctx, SUITE, "folder_stat", &handle, true);
            fdcheck::filesystem(ctx, SUITE, "statvfs", &handle);
        }
        Err(err) => ctx.emit(ctx.line(SUITE, "folder_stat").fail(&err)),
    }
    ctx.emit(
        ctx.line(SUITE, "real_path")
            .ok()
            .str("real_path", &text(&real)),
    );
    fdcheck::mount(ctx, SUITE, &real);
}

fn marker(ctx: &mut Ctx, dir: &Path) {
    let path = dir.join(MARKER);
    let existed = path.exists();
    let result = (|| {
        if !existed {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            file.write_all(b"HatchZip probe marker. Safe to delete.\n")?;
            file.sync_all()?;
        }
        fs::metadata(&path)
    })();
    let line = ctx
        .line(SUITE, "marker")
        .outcome(&result)
        .flag("existed", existed);
    let line = match result {
        Ok(meta) => line
            .id("st_dev", meta.dev())
            .id("st_ino", meta.ino())
            .flag("persistent", true),
        Err(_) => line,
    };
    ctx.emit(line);
}

/// Runs one step and reports how it went and how long it took.
fn step<T>(ctx: &mut Ctx, check: &str, action: impl FnOnce() -> io::Result<T>) -> Option<T> {
    let started = Instant::now();
    let result = action();
    ctx.emit(
        ctx.line(SUITE, check)
            .outcome(&result)
            .ms("ms", started.elapsed()),
    );
    result.ok()
}

fn files(ctx: &mut Ctx, work: &Path) {
    let first = work.join("a.tmp");
    let created = step(ctx, "create_file", || {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&first)?;
        file.write_all(&[b'a'; 4096])?;
        Ok(file)
    });
    if let Some(file) = &created {
        step(ctx, "fsync_file", || file.sync_all());
    }
    drop(created);

    let named = work.join("a.bin");
    step(ctx, "rename", || fs::rename(&first, &named));

    // How the journal is replaced: write a new file, rename it over the old.
    let replaced = (|| {
        let next = work.join("b.tmp");
        fs::write(&next, [b'b'; 4096])?;
        fs::rename(&next, &named)?;
        Ok(fs::read(&named)?.first() == Some(&b'b'))
    })();
    let line = ctx.line(SUITE, "rename_replace");
    let line = match &replaced {
        Ok(false) => line.wrong("the old contents are still there"),
        other => line.outcome(other),
    };
    ctx.emit(line);

    let folder = work.join("sub");
    step(ctx, "mkdir_sub", || fs::create_dir(&folder));
    let moved = work.join("sub2");
    step(ctx, "rename_folder", || fs::rename(&folder, &moved));
    let inside = moved.join("a.bin");
    step(ctx, "rename_into_folder", || fs::rename(&named, &inside));
    step(ctx, "fsync_folder", || File::open(work)?.sync_all());

    let link = work.join("a.link");
    let linked = (|| {
        fs::hard_link(&inside, &link)?;
        fs::metadata(&link)
    })();
    let line = ctx.line(SUITE, "hard_link").outcome(&linked);
    let line = match linked {
        Ok(meta) => line.num("st_nlink", meta.nlink()),
        Err(_) => line,
    };
    ctx.emit(line);

    let symlink = work.join("a.sym");
    step(ctx, "symlink", || {
        std::os::unix::fs::symlink("sub2/a.bin", &symlink)?;
        fs::read_link(&symlink)
    });

    // Archives carry permissions and times; does the folder keep them?
    let mode = (|| {
        fs::set_permissions(&inside, fs::Permissions::from_mode(0o600))?;
        Ok(fs::metadata(&inside)?.mode() & 0o777)
    })();
    let line = ctx.line(SUITE, "chmod").outcome(&mode);
    let line = match mode {
        Ok(mode) => line
            .str("st_mode", &format!("{mode:o}"))
            .flag("kept", mode == 0o600),
        Err(_) => line,
    };
    ctx.emit(line);

    let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let kept = (|| {
        File::options()
            .write(true)
            .open(&inside)?
            .set_modified(when)?;
        Ok(fs::metadata(&inside)?.modified()? == when)
    })();
    let line = ctx.line(SUITE, "set_mtime").outcome(&kept);
    let line = match kept {
        Ok(kept) => line.flag("kept", kept),
        Err(_) => line,
    };
    ctx.emit(line);

    step(ctx, "delete_file", || fs::remove_file(&inside));
    let empty = work.join("empty");
    step(ctx, "rmdir", || {
        fs::create_dir(&empty)?;
        fs::remove_dir(&empty)
    });
}

/// Names an archive may hold that a phone's shared storage may refuse or
/// fold together.
fn names(ctx: &mut Ctx, work: &Path) {
    let folded = (|| {
        fs::write(work.join("Case.tmp"), b"x")?;
        Ok(work.join("case.tmp").exists())
    })();
    let line = ctx.line(SUITE, "name_case").outcome(&folded);
    let line = match folded {
        Ok(folded) => line.flag("case_insensitive", folded),
        Err(_) => line,
    };
    ctx.emit(line);

    for (check, name) in odd_names() {
        let path = work.join(&name);
        let result = fs::write(&path, b"x").and_then(|()| {
            // Created under this name, not a cleaned-up one.
            let found = fs::read_dir(work)?
                .flatten()
                .any(|entry| entry.file_name() == name.as_str());
            Ok(found)
        });
        let line = ctx.line(SUITE, check).outcome(&result);
        let line = match result {
            Ok(found) => {
                let seen = fs::symlink_metadata(&path).is_ok();
                let deleted = fs::remove_file(&path);
                let line = line
                    .flag("listed_as_written", found)
                    .flag("stat_by_name", seen)
                    .flag("deleted_by_name", deleted.is_ok());
                match deleted {
                    Ok(()) => line,
                    Err(err) => line.str(
                        "delete_errno_name",
                        sys::errno_name(err.raw_os_error().unwrap_or(-1)),
                    ),
                }
            }
            Err(_) => line,
        };
        ctx.emit(line);
    }
}

fn odd_names() -> Vec<(&'static str, String)> {
    let mut names: Vec<(&'static str, String)> = [
        ("name_colon", "co:lon.tmp"),
        ("name_question", "quest?ion.tmp"),
        ("name_star", "st*ar.tmp"),
        ("name_quote", "quo\"te.tmp"),
        ("name_pipe", "pi|pe.tmp"),
        ("name_backslash", "back\\slash.tmp"),
        ("name_trailing_dot", "trailing.dot."),
        ("name_trailing_space", "trailing space "),
        ("name_non_ascii", "\u{00e9}\u{4e2d}\u{6587}\u{1f4e6}.tmp"),
    ]
    .into_iter()
    .map(|(check, name)| (check, name.to_owned()))
    .collect();
    names.push(("name_255_bytes", "n".repeat(255)));
    names
}

/// Removes a run folder and everything in it. An app sees shared storage's
/// folder listings through MediaStore's database, and a file whose name the
/// database keeps differently (a trailing dot, on the emulator) exists but
/// is never listed, so a walk of the folder misses it. Those files are
/// removed by the name they were created with.
fn remove_run(work: &Path) -> io::Result<()> {
    for (_, name) in odd_names() {
        let _ = fs::remove_file(work.join(name));
    }
    fs::remove_dir_all(work)
}

/// Decides how much the size-dependent checks may write: the full amount
/// when it fits twice over with room to spare, otherwise one mebibyte and no
/// small files.
fn guard(ctx: &mut Ctx, work: &Path, opts: &Opts) -> (u64, bool) {
    const SPARE: u64 = 128 << 20;
    let small = opts
        .small_files
        .saturating_mul(opts.small_size.max(4096) as u64);
    let need = opts
        .large_bytes
        .saturating_add(CHUNK as u64)
        .saturating_add(if opts.bench {
            small.saturating_mul(2)
        } else {
            0
        });
    let available = File::open(work)
        .and_then(|handle| platform::space(&handle))
        .map(|space| space.blocks_available.saturating_mul(space.fragment_size));
    let fits = match &available {
        Ok(available) => *available >= need.saturating_mul(2).saturating_add(SPARE),
        // No figure: go ahead, the writes report their own errors.
        Err(_) => true,
    };
    let line = ctx.line(SUITE, "space_guard");
    let line = if fits {
        line.ok()
    } else {
        line.wrong("too little free space for the full sizes")
    };
    let line = line
        .num("needed", need)
        .num("available", available.unwrap_or(0));
    ctx.emit(line);
    if fits {
        (opts.large_bytes, opts.bench)
    } else {
        (CHUNK as u64, false)
    }
}

/// The descriptor checks, on a file of our own reached by path.
fn scratch_file(ctx: &mut Ctx, work: &Path, bytes: u64) {
    let path: PathBuf = work.join("large.bin");
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => {
            let opts = fdcheck::Opts {
                bytes,
                mode: fdcheck::Mode::Destructive,
                persistent: false,
            };
            fdcheck::run(ctx, "fd", &file, &opts);
        }
        Err(err) => ctx.emit(ctx.line("fd", "open").fail(&err)),
    }
    let _ = fs::remove_file(&path);
}

/// Many small files, the case where a flush per file hurts most. With
/// `fsync` it is what the engine does on a system without a cheap way to
/// flush a whole batch; without, it shows how much of the time is the flush.
fn small_files(ctx: &mut Ctx, work: &Path, opts: &Opts, check: &str, fsync: bool) {
    let folder = work.join(check);
    let data = vec![0x5au8; opts.small_size];
    let started = Instant::now();
    let result = (|| {
        fs::create_dir(&folder)?;
        for index in 0..opts.small_files {
            let mut file = File::create(folder.join(format!("f{index:07}.bin")))?;
            file.write_all(&data)?;
            if fsync {
                file.sync_all()?;
            }
        }
        File::open(&folder)?.sync_all()
    })();
    let took = started.elapsed();
    let deleting = Instant::now();
    let removed = fs::remove_dir_all(&folder);
    let per_file = if opts.small_files > 0 {
        took.as_secs_f64() * 1000.0 / opts.small_files as f64
    } else {
        0.0
    };
    let line = ctx
        .line(BENCH, check)
        .outcome(&result)
        .num("files", opts.small_files)
        .num("file_size", opts.small_size as u64)
        .flag("fsync_each", fsync)
        .ms("ms", took)
        .float("ms_per_file", per_file)
        .ms("delete_ms", deleting.elapsed())
        .flag("delete_ok", removed.is_ok());
    ctx.emit(line);
}
