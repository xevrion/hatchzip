use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::platform;

pub fn available_space(path: &Path) -> Result<u64> {
    // Lets the test suite put a disk exactly between two plans. Release
    // builds ignore it.
    if cfg!(debug_assertions)
        && let Some(free) = std::env::var("HATCHZIP_FREE")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        return Ok(free);
    }
    // The same, read from a file each time, so a test can free space while
    // a run waits for it.
    if cfg!(debug_assertions)
        && let Some(file) = std::env::var_os("HATCHZIP_FREE_FILE")
    {
        return free_file(Path::new(&file));
    }
    let probe = existing_ancestor(path);
    platform::available_space(&probe)
        .with_context(|| format!("reading free space of {}", platform::shown_path(&probe)))
}

/// The free space a test wrote to `file`. A test rewrites it while a run
/// waits, and a look that lands between the truncate and the write finds it
/// empty. Taking the real disk's free space then let a waiting run go on,
/// or a plan fit, at a random moment, so it reads again until the file
/// holds a number. The limit is time, not tries: on a loaded Linux CI
/// runner a rewrite kept the file empty through a second's worth of tries.
/// Only a file left empty or holding something else for half a minute is
/// an error.
fn free_file(file: &Path) -> Result<u64> {
    let start = Instant::now();
    loop {
        if let Some(free) = fs::read_to_string(file)
            .ok()
            .and_then(|v| v.trim().parse().ok())
        {
            return Ok(free);
        }
        if start.elapsed() > Duration::from_secs(30) {
            anyhow::bail!("no free space in {}", file.display());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The size of the disk holding `path`. With the test suite's free space
/// set, that figure, so a test's disk is as small as its free space.
pub fn total_space(path: &Path) -> u64 {
    if cfg!(debug_assertions)
        && (std::env::var_os("HATCHZIP_FREE").is_some()
            || std::env::var_os("HATCHZIP_FREE_FILE").is_some())
    {
        return available_space(path).unwrap_or(0);
    }
    let dir = existing_ancestor(path);
    platform::total_space(&dir)
}

/// The unit the disk holding `path` allocates files in, which the space
/// plan rounds every file up to. See [`plausible_unit`] for the range kept.
pub fn allocation_unit(path: &Path) -> u64 {
    let reported = platform::allocation_unit(&existing_ancestor(path)).ok();
    plausible_unit(reported, platform::MAX_ALLOCATION_UNIT)
}

/// A file larger than this may take [`Alloc::large`] more than its blocks
/// while it is written.
/// Measured on APFS: 72 of 72 files of 256 MiB written twelve at a time
/// kept extra blocks, and none of 36 files of 160 MiB written six at a time.
pub const LARGE_FILE: u64 = 128 << 20;

/// How the disk holding the output allocates files, for the space plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alloc {
    /// What every file is rounded up to ([`allocation_unit`]).
    pub block: u64,
    /// What a file larger than [`LARGE_FILE`] may hold past its blocks while
    /// it is written ([`platform::large_file_slack`]).
    pub large: u64,
}

impl Alloc {
    /// How the disk holding `path` allocates files.
    pub fn of(path: &Path) -> Self {
        let dir = existing_ancestor(path);
        Self {
            block: allocation_unit(path),
            large: platform::large_file_slack(&dir),
        }
    }

    /// What a file of `size` bytes is planned to take, besides its record.
    pub fn file(&self, size: u64) -> u64 {
        let blocks = size
            .checked_next_multiple_of(self.block)
            .unwrap_or(u64::MAX);
        match size > LARGE_FILE {
            true => blocks.saturating_add(self.large),
            false => blocks,
        }
    }
}

/// Blocks of `block` bytes and nothing more, as on a disk not measured.
impl From<u64> for Alloc {
    fn from(block: u64) -> Self {
        Self { block, large: 0 }
    }
}

/// What the space plan takes for an allocation unit the system reported.
/// Never below 4 KiB, what the plan assumed before it asked: a smaller unit
/// is rare, and a file system that can't say, or says zero, is better
/// counted too high than too low. Never above `max`, the largest figure the
/// system reports that is what a small file really takes
/// ([`platform::MAX_ALLOCATION_UNIT`]): a larger one would plan every small
/// file at that size and refuse runs that fit.
fn plausible_unit(reported: Option<u64>, max: u64) -> u64 {
    reported.map_or(4096, |unit| unit.clamp(4096, max))
}

pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    platform::same_filesystem(&existing_ancestor(a), &existing_ancestor(b))
}

/// A name as a filesystem that folds names may see it: decomposed, with full
/// case folding (`ß` and `SS`, `ſ` and `s`, `ﬁ` and `fi`, the Kelvin sign and
/// `k`), and decomposed again, since folding can produce new combinations.
/// Two names with the same key may be one file on APFS, HFS+, NTFS, or an
/// ext4, f2fs or tmpfs folder with the casefold flag. It errs towards
/// matching: a pair that only some filesystems fold still matches, so it is
/// refused wherever names aren't known to be kept apart.
pub fn fold_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let folded: String = name
        .nfd()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect();
    folded.nfd().collect()
}

/// Whether the file at `picked` has the name `expected`, as its folder
/// compares names: in any case in a folder that ignores case, as written in
/// one that keeps it or that can't be asked. For a part of a split archive
/// picked in a dialog, which may show the name in another case than the
/// set's first part has. [`fold_name`] also normalizes, which NTFS does not:
/// two spellings of one accented name match here, the set's own spelling is
/// then not found there, and opening the set fails before anything is
/// touched. The pick is never taken for another file.
pub fn same_name(picked: &Path, expected: &std::ffi::OsStr) -> bool {
    let Some(name) = picked.file_name() else {
        return false;
    };
    name == expected
        || matches!((name.to_str(), expected.to_str()), (Some(a), Some(b)) if fold_name(a) == fold_name(b))
            && picked.parent().is_some_and(platform::ignores_case)
}

/// The text of a small file a person may have saved by hand, such as a list
/// of checksums. Windows PowerShell 5.1 writes `>` and `Out-File` output as
/// UTF-16 with a byte order mark, and that is decoded as such; anything else
/// is read as UTF-8, with the bytes that are not replaced.
pub fn text_of(bytes: &[u8]) -> String {
    let utf16 = |pair: fn([u8; 2]) -> u16| {
        let chunks = bytes[2..].chunks_exact(2);
        let cut = !chunks.remainder().is_empty();
        let units: Vec<u16> = chunks.map(|c| pair([c[0], c[1]])).collect();
        let mut text = String::from_utf16_lossy(&units);
        if cut {
            text.push(char::REPLACEMENT_CHARACTER);
        }
        text
    };
    match bytes {
        [0xff, 0xfe, ..] => utf16(u16::from_le_bytes),
        [0xfe, 0xff, ..] => utf16(u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Whether two absolute paths name the same location. Both are resolved
/// against the disk with their folder canonicalized and the last name kept
/// as written, so a link at the last name is never followed and a name that
/// is not there yet is compared as said.
pub fn same_path(a: &Path, b: &Path) -> bool {
    platform::path_key(a) == platform::path_key(b)
}

/// The output folder may not exist yet, so ask about the nearest parent that
/// does.
pub fn existing_ancestor(path: &Path) -> PathBuf {
    let mut p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    while !p.exists() {
        if !p.pop() {
            return PathBuf::from(".");
        }
    }
    p
}

/// Write `bytes` to `path` so that after a crash the file holds either the
/// old contents or the new ones, never a mix.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_from(path, &mut |to| Ok(to.write_all(bytes)?))
}

/// [`write_atomic`] for what is not held in memory: `write` writes it.
pub(crate) fn write_atomic_from(path: &Path, write: crate::archive::StateWriter<'_>) -> Result<()> {
    write_atomic_using(path, write, ".tmp", platform::create_new_no_follow)
}

/// A held pack shares its destination with other apps. Use a fresh suffix
/// there so an existing temporary file is never claimed as ours.
pub(crate) fn write_atomic_with_suffix(path: &Path, bytes: &[u8], suffix: &str) -> Result<()> {
    write_atomic_using(
        path,
        &mut |to| Ok(to.write_all(bytes)?),
        suffix,
        platform::create_new_no_follow,
    )
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_using(
        path,
        &mut |to| Ok(to.write_all(bytes)?),
        ".tmp",
        platform::create_private_file,
    )
}

fn write_atomic_using(
    path: &Path,
    write: crate::archive::StateWriter<'_>,
    suffix: &str,
    create: fn(&Path) -> std::io::Result<fs::File>,
) -> Result<()> {
    // `game.zip.hatchzip.tmp`: every file its own temporary name, under its
    // own. Swapping the extension gave the journal and the saved tail the
    // same one, `game.zip.tmp`, a name that may well be someone else's.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(suffix);
    let tmp = PathBuf::from(tmp);
    // Left by a crash, or put there by someone else. Removing a link
    // removes only the link.
    if suffix == ".tmp"
        && let Err(e) = fs::remove_file(&tmp)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e).with_context(|| format!("removing {}", platform::shown_path(&tmp)));
    }
    // Until the rename, the old file is the one in force whatever fails:
    // the temporary file goes, since a full disk fails here and a leftover
    // would hold space the next save needs.
    let not_replaced = |e: anyhow::Error| {
        if fs::symlink_metadata(&tmp).is_ok()
            && let Err(r) = fs::remove_file(&tmp)
        {
            eprintln!("hatchzip: could not remove {}: {r}", tmp.display());
        }
        e.context(NotReplaced(path.to_path_buf()))
    };
    // A failed create leaves the name alone: whatever is there now appeared
    // after the removal above and is not this call's to remove.
    let mut f = full_for_test(true)
        .map_or_else(|| create(&tmp), Err)
        .with_context(|| format!("creating {}", platform::shown_path(&tmp)))
        .map_err(|e| e.context(NotReplaced(path.to_path_buf())))?;
    let written = write(&mut f)
        .and_then(|()| Ok(f.sync_all()?))
        .with_context(|| format!("writing {}", platform::shown_path(&tmp)));
    if written.is_ok() {
        log_step("full-flush", &tmp);
    }
    // Closed before the removal or the rename, which Windows refuses on an
    // open file.
    drop(f);
    written.map_err(not_replaced)?;
    if suffix != ".tmp" {
        crate::engine::crash_point("pack-snapshot-written");
    }
    // The data is flushed above; the rename publishes it. On Windows it
    // flushes the new name, since the file may be the output choice
    // recorded in the profile folder, on another volume from the archive
    // that is about to be cut.
    let renamed = full_for_test(false)
        .map_or_else(|| platform::rename_flushed(&tmp, path, true), Err)
        .with_context(|| format!("replacing {}", platform::shown_path(path)));
    if let Err(e) = renamed {
        // Still at its temporary name, so the rename did not happen. Gone
        // from it, the rename may have, and only the flush after it failed.
        return Err(match fs::symlink_metadata(&tmp) {
            Ok(_) => not_replaced(e),
            Err(_) => e,
        });
    }
    log_step("rename", path);
    let dir = path.parent().unwrap_or(Path::new("."));
    sync_dir(dir)?;
    log_step("full-flush", dir);
    Ok(())
}

/// [`write_atomic`] failed before the new file took the old one's place:
/// what was at the path is still there, unchanged.
#[derive(Debug)]
pub struct NotReplaced(pub PathBuf);

impl std::fmt::Display for NotReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is unchanged", platform::shown_path(&self.0))
    }
}

impl std::error::Error for NotReplaced {}

thread_local! {
    /// `Some(true)` fails the next creation of a temporary file,
    /// `Some(false)` the next rename.
    static FAIL_NEXT_REPLACE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Lets the test suite make the next [`write_atomic`] on this thread fail
/// as a full disk would: creating its temporary file if `create`, else
/// renaming it. Release builds ignore it.
pub(crate) fn fail_next_replace_for_test(create: bool) {
    if cfg!(debug_assertions) {
        FAIL_NEXT_REPLACE.set(Some(create));
    }
}

/// Takes back [`fail_next_replace_for_test`] if it has not fired yet.
pub(crate) fn clear_fail_for_test() {
    FAIL_NEXT_REPLACE.set(None);
}

fn full_for_test(create: bool) -> Option<std::io::Error> {
    let due = FAIL_NEXT_REPLACE.get() == Some(create);
    if due {
        FAIL_NEXT_REPLACE.set(None);
    }
    due.then(|| std::io::ErrorKind::StorageFull.into())
}

pub fn sync_dir(dir: &Path) -> Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    platform::sync_dir(dir)
        .with_context(|| format!("syncing directory {}", platform::shown_path(dir)))
}

/// [`sync_dir`] for a folder of a batch extracted into `out`. Where the
/// system flushes a batch's files and folders together, the folder is
/// durable only once `platform::sync_batch(out)` has returned as well.
pub fn stage_dir(dir: &Path, out: &Path) -> Result<()> {
    platform::stage_dir(dir, out)
        .with_context(|| format!("syncing directory {}", platform::shown_path(dir)))?;
    log_step("fsync", dir);
    Ok(())
}

/// In a debug build with `HATCHZIP_STEP_LOG` naming a file, appends
/// `<step> <path>` to it: each flush, read back, journal rename and cut of
/// a commit, so the test suite can check their order. Nothing otherwise.
pub(crate) fn log_step(step: &str, path: &Path) {
    use std::sync::{Mutex, OnceLock};
    static LOG: OnceLock<Option<Mutex<fs::File>>> = OnceLock::new();
    if !cfg!(debug_assertions) {
        return;
    }
    let log = LOG.get_or_init(|| {
        let path = std::env::var_os("HATCHZIP_STEP_LOG")?;
        let file = fs::OpenOptions::new().create(true).append(true).open(path);
        file.ok().map(Mutex::new)
    });
    if let Some(log) = log {
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(log, "{step} {}", path.display());
    }
    crash_for_test(step, path);
}

/// `HATCHZIP_STEP_CRASH=<step>@<file name>@<nth>` aborts right after the nth
/// matching step, so a test can stop a run inside [`write_atomic`].
fn crash_for_test(step: &str, path: &Path) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    let Ok(wanted) = std::env::var("HATCHZIP_STEP_CRASH") else {
        return;
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if let Some((at, nth)) = wanted.rsplit_once('@')
        && at == format!("{step}@{name}")
        && nth.parse() == Ok(SEEN.fetch_add(1, Ordering::Relaxed) + 1)
    {
        eprintln!("STEP_CRASH {wanted}");
        std::process::abort();
    }
}

/// Whether punching holes in files in `dir` really gives space back. The
/// answer depends on the filesystem, and a call can succeed without freeing
/// anything (NTFS on a file not marked sparse), so it is tried on a scratch
/// file and measured rather than assumed. The verdict is logged on debug
/// builds: turning in-place freeing off silently was exactly what made the
/// macOS punch flake in the TODO undiagnosable.
pub fn can_punch(dir: &Path) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".hatchzip-probe-{}-{seq}", std::process::id()));
    can_punch_at(&probe)
}

fn can_punch_at(probe: &Path) -> bool {
    let verdict = punch_probe(probe);
    if cfg!(debug_assertions) {
        eprintln!(
            "hatchzip: punch probe in {}: {}",
            probe.parent().unwrap_or(probe).display(),
            verdict.describe()
        );
    }
    matches!(verdict, Probe::Freed { .. })
}

/// What the scratch-file punch did, kept apart because the causes need
/// different answers: a refusal is the filesystem saying it cannot punch at
/// all, a punch that succeeds without the allocation dropping means the space
/// is held (by a snapshot, or a clone) or reported late, and a failing call
/// is an error in our own probe.
enum Probe {
    Freed { before: u64, after: u64 },
    Refused,
    NotFreed { before: u64, after: u64, len: u64 },
    Failed(std::io::Error),
}

impl Probe {
    fn describe(&self) -> String {
        match self {
            Probe::Freed { before, after } => {
                format!("ok, freed {} of {} bytes", before - after, before)
            }
            Probe::Refused => "refused: the filesystem will not punch".into(),
            Probe::NotFreed { before, after, len } => format!(
                "the punch ran but {after} of {before} bytes are still allocated \
                 (length {len}): the space is held or reported late"
            ),
            Probe::Failed(e) => format!("the probe itself failed: {e}"),
        }
    }
}

/// Runs [`measure_punch`] on a scratch file at `path` and removes it after.
/// Only a file this call created is removed: anything already at that name
/// fails the probe and is left as it was.
fn punch_probe(path: &Path) -> Probe {
    let mut f = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(f) => f,
        Err(e) => return Probe::Failed(e),
    };
    let verdict = measure_punch(&mut f, path);
    // Closed first: Windows does not remove an open file.
    drop(f);
    let _ = fs::remove_file(path);
    verdict
}

fn measure_punch(f: &mut fs::File, path: &Path) -> Probe {
    const LEN: u64 = 1 << 20;
    // Noise, because btrfs, ZFS and NTFS compress zeros or repeats into
    // almost nothing, and then there would be nothing to see freed.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let noise: Vec<u8> = (0..LEN)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    if let Err(e) = f.write_all(&noise) {
        return Probe::Failed(e);
    }
    if let Err(e) = f.sync_all() {
        return Probe::Failed(e);
    }
    let before = match platform::allocated_bytes(path) {
        Ok(b) => b,
        Err(e) => return Probe::Failed(e),
    };
    match platform::punch_hole(f, 0, LEN) {
        Ok(true) => {}
        Ok(false) => return Probe::Refused,
        Err(e) => return Probe::Failed(e),
    }
    if let Err(e) = f.sync_all() {
        return Probe::Failed(e);
    }
    let after = match platform::allocated_bytes(path) {
        Ok(a) => a,
        Err(e) => return Probe::Failed(e),
    };
    let len = match f.metadata() {
        Ok(m) => m.len(),
        Err(e) => return Probe::Failed(e),
    };
    if len == LEN && after + LEN / 2 <= before {
        Probe::Freed { before, after }
    } else {
        Probe::NotFreed { before, after, len }
    }
}

/// ZIP stores local wall-clock time with no zone. It is read in the local
/// zone, as unzip, 7-Zip, bsdtar, Windows Explorer and macOS Archive Utility
/// do.
pub fn zip_time(dt: zip::DateTime) -> Option<SystemTime> {
    if !(1..=12).contains(&dt.month()) || !(1..=31).contains(&dt.day()) {
        return None;
    }
    platform::local_time(
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

/// The time in a ZIP's extended timestamp field, beside the DOS time of the
/// same entry. The field is signed, so a file from 1969 has its high bit
/// set. Some writers go on past January 2038 with the same bits; the DOS
/// time, which starts in 1980 and has no such limit, says which it is, as
/// Info-ZIP's unzip tells them apart.
pub fn zip_extended_time(secs: u32, dos: Option<zip::DateTime>) -> Option<SystemTime> {
    let past_2038 = dos.is_some_and(|d| d.year() >= 2038);
    from_epoch_secs(if past_2038 {
        secs.into()
    } else {
        secs.cast_signed().into()
    })
}

/// Seconds from 1970, negative before it.
pub fn epoch_secs(t: SystemTime) -> Option<i64> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok(),
        // Whole seconds, rounding down, as a tar header stores them.
        Err(e) => {
            let d = e.duration();
            let secs = d.as_secs() + u64::from(d.subsec_nanos() > 0);
            // Subtracted from zero, since `i64::MIN` has no positive twin.
            0i64.checked_sub_unsigned(secs)
        }
    }
}

/// The time `secs` seconds from 1970, or `None` when the system can't
/// represent it.
pub fn from_epoch_secs(secs: i64) -> Option<SystemTime> {
    let d = Duration::from_secs(secs.unsigned_abs());
    if secs < 0 {
        UNIX_EPOCH.checked_sub(d)
    } else {
        UNIX_EPOCH.checked_add(d)
    }
}

/// The time a Windows FILETIME names: 100 ns ticks since 1601, with 0 for
/// unset. `None` for that, or when the system can't represent the time.
pub fn from_filetime(ticks: u64) -> Option<SystemTime> {
    const TICKS_PER_SEC: u64 = 10_000_000;
    const SECS_FROM_1601_TO_1970: i64 = 11_644_473_600;
    if ticks == 0 {
        return None;
    }
    let secs = i64::try_from(ticks / TICKS_PER_SEC).ok()? - SECS_FROM_1601_TO_1970;
    let nanos = (ticks % TICKS_PER_SEC) * 100;
    from_epoch_secs(secs)?.checked_add(Duration::from_nanos(nanos))
}

#[cfg(test)]
mod tests {
    #[test]
    fn allocation_units_are_kept_between_4_kib_and_the_systems_most() {
        use super::plausible_unit;
        // statvfs on Unix, which some file systems fill with a record or
        // transfer size.
        let unix = 1 << 20;
        assert_eq!(plausible_unit(None, unix), 4096);
        assert_eq!(plausible_unit(Some(0), unix), 4096);
        assert_eq!(plausible_unit(Some(512), unix), 4096);
        assert_eq!(plausible_unit(Some(4096), unix), 4096);
        // exFAT's default cluster on large drives.
        assert_eq!(plausible_unit(Some(128 << 10), unix), 128 << 10);
        assert_eq!(plausible_unit(Some(1 << 20), unix), 1 << 20);
        // A record or transfer size, such as 16 MiB from a ZFS dataset.
        assert_eq!(plausible_unit(Some(16 << 20), unix), 1 << 20);
        assert_eq!(plausible_unit(Some(u64::MAX), unix), 1 << 20);
        // Windows reports the real cluster: 2 MiB on NTFS and up to 32 MiB
        // on exFAT are what each file takes there.
        let windows = 32 << 20;
        assert_eq!(plausible_unit(Some(512), windows), 4096);
        assert_eq!(plausible_unit(Some(2 << 20), windows), 2 << 20);
        assert_eq!(plausible_unit(Some(32 << 20), windows), 32 << 20);
        assert_eq!(plausible_unit(Some(64 << 20), windows), 32 << 20);
        // This system's own cap is one of the two.
        assert!([unix, windows].contains(&crate::platform::MAX_ALLOCATION_UNIT));
    }

    use super::*;

    #[test]
    fn text_is_read_in_the_encoding_its_byte_order_mark_names() {
        let line = "abc  game.zip\r\n";
        let le: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(line.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let be: Vec<u8> = [0xfe, 0xff]
            .into_iter()
            .chain(line.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(text_of(&le), line);
        assert_eq!(text_of(&be), line);
        assert_eq!(text_of(line.as_bytes()), line);
        // A UTF-8 mark is left for the parsers, which already pass over it.
        assert_eq!(text_of("\u{feff}x".as_bytes()), "\u{feff}x");
        // A file cut short in the middle of a character still gives the rest.
        assert_eq!(text_of(&le[..le.len() - 1]), "abc  game.zip\r\u{fffd}");
        assert_eq!(text_of(&[0xff, 0xfe]), "");
    }

    #[test]
    fn names_fold_as_filesystems_fold_them() {
        let same = |a: &str, b: &str| fold_name(a) == fold_name(b);
        assert!(same("Makefile", "makefile"));
        assert!(same("stra\u{df}e", "STRASSE"));
        assert!(same("\u{17f}", "S"));
        assert!(same("\u{3c3}", "\u{3c2}"));
        assert!(same("\u{fb01}", "FI"));
        assert!(same("\u{212a}", "k"));
        assert!(same("caf\u{e9}", "CAFE\u{301}"));
        assert!(!same("a", "b"));
        assert!(!same("\u{65e5}", "\u{4e2d}"));
    }

    /// Only that the conversion works on this system at all: whatever the
    /// zone here, a local time is within 14 hours of the same clock reading
    /// in UTC, so reading it as UTC would pass too. The offsets are tested
    /// end to end, where a test can set the zone, which is not on Windows.
    #[test]
    fn zip_times_are_read_in_a_time_zone() {
        let noon = UNIX_EPOCH + Duration::from_secs(1_592_222_400); // 2020-06-15 12:00:00 UTC
        let dt = zip::DateTime::from_date_and_time(2020, 6, 15, 12, 0, 0).unwrap();
        let t = zip_time(dt).unwrap();
        let apart = t.duration_since(noon).or_else(|_| noon.duration_since(t));
        assert!(apart.unwrap() <= Duration::from_secs(14 * 3600));
    }

    #[test]
    fn filetimes_count_from_1601() {
        assert_eq!(from_filetime(0), None);
        assert_eq!(from_filetime(116_444_736_000_000_000), Some(UNIX_EPOCH));
        assert_eq!(
            from_filetime(116_444_736_000_000_001),
            Some(UNIX_EPOCH + Duration::from_nanos(100))
        );
        assert_eq!(
            from_filetime(116_444_735_990_000_000),
            UNIX_EPOCH.checked_sub(Duration::from_secs(1))
        );
    }

    /// A resume point keeps a time before 1970, as a .tar.gz stores it.
    #[test]
    fn times_before_1970_round_trip_through_seconds() {
        for secs in [-152_391_233, -1, 0, 1_700_000_000] {
            let t = from_epoch_secs(secs).unwrap();
            assert_eq!(epoch_secs(t), Some(secs));
        }
        let t = UNIX_EPOCH - Duration::from_millis(1500);
        assert_eq!(epoch_secs(t), Some(-2));
    }

    /// Every second an `i64` holds round trips wherever the system can hold
    /// the time, and one it can't is `None` rather than a panic. Unix holds
    /// both ends, Windows neither.
    #[test]
    fn the_ends_of_i64_round_trip_or_are_none() {
        let top = Duration::from_secs(i64::MAX as u64);
        let bottom = Duration::from_secs(i64::MIN.unsigned_abs());
        assert_eq!(
            from_epoch_secs(i64::MAX).is_some(),
            UNIX_EPOCH.checked_add(top).is_some()
        );
        assert_eq!(
            from_epoch_secs(i64::MIN).is_some(),
            UNIX_EPOCH.checked_sub(bottom).is_some()
        );
        for secs in [i64::MAX, i64::MAX - 1, i64::MIN, i64::MIN + 1] {
            if let Some(t) = from_epoch_secs(secs) {
                assert_eq!(epoch_secs(t), Some(secs), "{secs}");
            }
        }
        // A fraction of a second above the lowest whole second rounds down
        // to it, which is still an i64.
        if let Some(t) = UNIX_EPOCH.checked_sub(Duration::new(i64::MAX as u64, 500_000_000)) {
            assert_eq!(epoch_secs(t), Some(i64::MIN));
        }
        // Past either end there is no i64 to give.
        if let Some(t) = UNIX_EPOCH.checked_add(top + Duration::from_secs(1)) {
            assert_eq!(epoch_secs(t), None);
        }
        if let Some(t) = UNIX_EPOCH.checked_sub(bottom + Duration::from_nanos(1)) {
            assert_eq!(epoch_secs(t), None);
        }
    }

    #[test]
    fn existing_ancestor_is_the_nearest_folder_that_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(existing_ancestor(dir), dir);
        assert_eq!(existing_ancestor(&dir.join("a/b/c")), dir);
        fs::create_dir(dir.join("a")).unwrap();
        assert_eq!(existing_ancestor(&dir.join("a/b/c")), dir.join("a"));
        // A relative path is answered with an absolute one.
        let here = existing_ancestor(Path::new("no-such-folder-hatchzip/x"));
        assert!(here.is_absolute(), "{}", here.display());
        assert_eq!(here, std::env::current_dir().unwrap());
    }

    #[test]
    fn same_path_resolves_the_folder_and_keeps_the_last_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir(dir.join("real")).unwrap();
        fs::write(dir.join("real/game.zip"), b"zip").unwrap();
        fs::write(dir.join("real/other.zip"), b"zip").unwrap();
        let game = dir.join("real/game.zip");

        assert!(same_path(&game, &game));
        assert!(same_path(&game, &dir.join("real/./game.zip")));
        assert!(same_path(&game, &dir.join("real/../real/game.zip")));
        assert!(!same_path(&game, &dir.join("real/other.zip")));
        // Names not there yet are compared as written.
        assert!(same_path(&dir.join("new/a"), &dir.join("new/./a")));
        assert!(!same_path(&dir.join("new/a"), &dir.join("new/b")));

        if platform::link_folder(&dir.join("via"), &dir.join("real")).is_ok() {
            // A link in the folder is followed...
            assert!(same_path(&game, &dir.join("via/game.zip")));
            // ...one at the last name is not: it is a file of its own.
            assert!(!same_path(&dir.join("real"), &dir.join("via")));
        }
    }

    #[test]
    fn same_name_folds_case_only_where_the_folder_does() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let name = std::ffi::OsStr::new("game.z01");
        assert!(same_name(&dir.join("game.z01"), name));
        assert!(!same_name(&dir.join("game.z02"), name));
        assert_eq!(
            same_name(&dir.join("GAME.Z01"), name),
            platform::ignores_case(dir)
        );
        // A path with no name of its own is never taken for the file.
        assert!(!same_name(Path::new("/"), name));
        assert!(!same_name(&dir.join(".."), std::ffi::OsStr::new("..")));
    }

    /// A canonical folder on Windows starts with `\\?\`, and progress files
    /// sit next to an archive named that way, such as the one a pack wrote
    /// to its default name. A save that fails names them the way the user
    /// would write them.
    #[test]
    fn a_failed_save_is_named_without_the_verbatim_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        let path = dir.join("gone").join("game.zip.hatchzip");
        let err = write_atomic(&path, b"new").unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains(r"\\?\"), "{msg}");
        assert!(msg.contains(&platform::shown_path(&path)), "{msg}");
    }

    #[test]
    fn stage_dir_flushes_a_folder_and_names_one_it_cannot() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        fs::create_dir(out.join("sub")).unwrap();
        stage_dir(&out.join("sub"), out).unwrap();
        // Unix opens the folder to flush it, so a missing one fails and is
        // named. Windows flushes no folders (names are made durable by the
        // file and rename flushes), so there it has nothing to fail on.
        let gone = out.join("gone");
        match stage_dir(&gone, out) {
            Err(e) => assert!(
                format!("{e:#}").contains(&format!("syncing directory {}", gone.display())),
                "{e:#}"
            ),
            Ok(()) if cfg!(unix) => panic!("a missing folder was flushed"),
            Ok(()) => {}
        }
    }

    /// Each file has its own temporary file, so writing the journal leaves
    /// a file named like the old shared one alone, and one a crash left
    /// behind doesn't get in the way.
    #[test]
    fn writing_atomically_changes_only_the_file_written() {
        let dir = std::env::temp_dir().join(format!("hatchzip-atomic-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let journal = dir.join("game.zip.hatchzip");
        let other = dir.join("game.zip.tmp");
        fs::write(&other, b"someone else's").unwrap();
        let stale = dir.join("game.zip.hatchzip.tmp");
        fs::write(&stale, b"stale").unwrap();

        write_atomic(&journal, b"new").unwrap();
        assert_eq!(fs::read(&journal).unwrap(), b"new");
        assert_eq!(fs::read(&other).unwrap(), b"someone else's");
        assert!(!stale.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A write that fails, as on a full disk, leaves the old file as it was
    /// and no temporary file beside it, and says the old one is in force.
    #[test]
    fn a_failed_atomic_write_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("hatchzip-atomic-fail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let journal = dir.join("game.zip.hatchzip");
        fs::write(&journal, b"old").unwrap();
        for create in [true, false] {
            fail_next_replace_for_test(create);
            let e = write_atomic(&journal, b"new").unwrap_err();
            assert!(e.downcast_ref::<NotReplaced>().is_some(), "{e:#}");
            let full = e.chain().filter_map(|c| c.downcast_ref::<std::io::Error>());
            assert!(
                full.into_iter()
                    .any(|io| io.kind() == std::io::ErrorKind::StorageFull),
                "{e:#}"
            );
            assert_eq!(fs::read(&journal).unwrap(), b"old");
            assert!(!dir.join("game.zip.hatchzip.tmp").exists());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The probe's scratch name may already hold a file, and that file is
    /// not the probe's to remove.
    #[test]
    fn the_punch_probe_leaves_a_file_at_its_name_alone() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir
            .path()
            .join(format!(".hatchzip-probe-{}", std::process::id()));
        fs::write(&there, b"keep me").unwrap();
        assert!(!can_punch_at(&there));
        assert_eq!(fs::read(&there).unwrap(), b"keep me");
    }

    /// Where the probe says punching works, a punched range must read as
    /// zeros, give its space back, and leave the length and every other byte
    /// alone. Where it says it doesn't, the engine never punches.
    #[test]
    fn punched_ranges_free_space_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("hatchzip-punch-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data");
        let len = 8usize << 20;
        let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8 + 1).collect();
        fs::write(&path, &data).unwrap();
        // Windows refuses to flush through a read-only handle.
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .sync_all()
            .unwrap();

        let supported = can_punch(&dir);
        eprintln!("punching supported in {}: {supported}", dir.display());
        // CI runs on ext4, APFS and NTFS, which all free punched space, so
        // there a "not supported" would be a bug hiding as a skip.
        if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some() {
            assert!(supported, "this filesystem should free punched ranges");
        }
        if supported {
            let before = platform::allocated_bytes(&path).unwrap();
            let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
            // Deliberately unaligned, as the engine's ranges are.
            let (from, to) = (1_000_003u64, 5_000_011u64);
            assert!(platform::punch_hole(&f, from, to - from).unwrap());
            f.sync_all().unwrap();
            let after = platform::allocated_bytes(&path).unwrap();
            let margin = platform::punch_margin(&dir);
            eprintln!("allocated before {before}, after {after}");
            assert!(
                after + (to - from) - 2 * margin <= before,
                "allocation went from {before} to {after}"
            );
            let got = fs::read(&path).unwrap();
            assert_eq!(got.len(), len);
            assert_eq!(got[..from as usize], data[..from as usize]);
            assert_eq!(got[to as usize..], data[to as usize..]);
            // Platforms that align inwards leave the edges as they were.
            assert!(
                got[from as usize..to as usize]
                    .iter()
                    .zip(&data[from as usize..to as usize])
                    .all(|(g, d)| *g == 0 || g == d)
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_test_free_space_is_never_the_real_disk_while_it_is_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("free");
        fs::write(&file, "0").unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (file, done) = (file.clone(), done.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    fs::write(&file, (n % 2).to_string()).unwrap();
                    n += 1;
                }
            })
        };
        for _ in 0..20_000 {
            let free = free_file(&file).unwrap();
            assert!(free <= 1, "{free}");
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
    }

    /// A rewrite that stalls between its truncate and its write for longer
    /// than a second, as one did on a loaded CI runner, is waited out.
    #[test]
    fn a_rewrite_that_stalls_is_waited_out() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("free");
        fs::write(&file, "").unwrap();
        let writer = {
            let file = file.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(2));
                fs::write(&file, "7").unwrap();
            })
        };
        assert_eq!(free_file(&file).unwrap(), 7);
        writer.join().unwrap();
    }
}
